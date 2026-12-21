import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../public/network-recovery.js", import.meta.url), "utf8");
const failed = (id = "turn-1", error = { message: "stream disconnected before completion: Codey 线路请求上游 chatgpt.com 超时" }) => ({ id, status: "failed", error });

function harness({ reachable = false, error, locks } = {}) {
  const timers = new Map();
  const listeners = new Map();
  const calls = [];
  let nextTimer = 0;
  let last = failed("turn-1", error);
  let bridge = async () => ({ status: "ok", reachable });
  let onStart = () => {};
  const element = () => ({ style: {}, setAttribute() {}, append() {}, addEventListener() {}, remove() {} });
  const rpc = {
    startTurn: async () => ({ turn: { id: "turn-1" } }),
    async sendFollowUpMessage(threadId, { prompt }) {
      calls.push(["follow-up", { threadId, prompt }]);
      return this.sendRequest("turn/start", { threadId, input: [{ type: "text", text: prompt }] });
    },
    async sendRequest(method, params) {
      calls.push([method, params]);
      if (method === "thread/read") return { thread: { status: last.status === "inProgress" ? { type: "active" } : "idle", turns: [last] } };
      if (method === "turn/start") {
        onStart(params);
        last = { id: "turn-2", status: "inProgress" };
        return { turn: { id: last.id } };
      }
    },
  };
  const window = {
    navigator: { locks },
    setTimeout: (fn, delay) => { const id = ++nextTimer; timers.set(id, { fn, delay }); return id; },
    clearTimeout: (id) => timers.delete(id),
    addEventListener: (name, fn) => listeners.set(name, fn),
    removeEventListener: (name) => listeners.delete(name),
    __codexSessionDeleteBridge: (...args) => { calls.push(["probe", ...args]); return bridge(...args); },
    __codeyAppServerRequestClients: new Map([["local", { enqueueRequest: rpc.sendRequest }]]),
    __codeyLoadCodexSessionController: async () => ({ manager: rpc }),
  };
  const context = vm.createContext({ window, document: { body: { append() {} }, createElement: element } });
  vm.runInContext(source, context);
  const api = window.__codeyNetworkRecovery;
  return {
    api, window, calls, timers, rpc,
    reload: () => vm.runInContext(source, context),
    start: () => api.hostedTurnCall(rpc, "startTurn", "thread-1", {}),
    setLast: (value) => { last = value; },
    setBridge: (value) => { bridge = value; },
    setOnStart: (value) => { onStart = value; },
    message: (data) => listeners.get("message")?.({ data }),
    notify: (turn = last, method = "turn/completed", hostId = "local") => listeners.get("message")?.({ data: { type: "mcp-notification", hostId, method, params: { threadId: "thread-1", turn } } }),
    async run(delay) {
      const entry = [...timers].find(([, timer]) => timer.delay === delay);
      assert.ok(entry, `missing ${delay} ms timer`);
      timers.delete(entry[0]);
      entry[1].fn();
      for (let index = 0; index < 30; index++) await Promise.resolve();
    },
  };
}

test("native retries finish first; offline tasks probe each minute without replaying input", async () => {
  const runtime = harness();
  await runtime.start();
  for (let index = 0; index < 5; index++) runtime.message({ data: null, type: "mcp-notification", method: "error", params: { threadId: "thread-1", willRetry: true } });
  assert.equal(runtime.api.snapshot()[0].waiting, false);
  runtime.notify();
  assert.equal(runtime.api.snapshot()[0].waiting, true);
  assert.equal(runtime.calls.length, 0);
  for (let index = 0; index < 6; index++) await runtime.run(60_000);
  assert.equal(runtime.calls.filter(([method]) => method === "probe").length, 6);
  assert.equal(runtime.calls.filter(([method]) => method === "turn/start").length, 0);
  runtime.setBridge(async () => ({ status: "ok", reachable: true }));
  await runtime.run(60_000);
  const starts = runtime.calls.filter(([method]) => method === "turn/start");
  assert.equal(starts.length, 1);
  assert.match(starts[0][1].input[0].text, /不要重复已经完成的操作/);
  assert.equal(runtime.api.snapshot()[0].turnId, "turn-2");
  assert.equal(runtime.api.snapshot()[0].waiting, false);
});

test("hidden/background tasks recover through polling when terminal notifications are missed", async () => {
  const runtime = harness({ reachable: true });
  await runtime.start();
  await runtime.run(15_000);
  assert.equal(runtime.api.snapshot()[0].waiting, true);
  await runtime.run(60_000);
  assert.equal(runtime.calls.filter(([method]) => method === "turn/start").length, 1);
  runtime.setLast({ id: "turn-2", status: "completed" });
  await runtime.run(15_000);
  assert.equal(runtime.api.snapshot().length, 0);
  assert.equal(runtime.timers.size, 0);
});

test("authentication, rate limit, context and business failures are not auto-continued", async () => {
  for (const message of ["401 unauthorized", "rate_limit_exceeded", "context_length_exceeded", "invalid request"]) {
    const runtime = harness({ error: { message } });
    await runtime.start();
    runtime.notify();
    assert.equal(runtime.api.snapshot().length, 0, message);
    assert.equal(runtime.timers.size, 0);
  }
});

test("stop during a pending probe prevents continuation even after connectivity returns", async () => {
  const runtime = harness();
  let resolve;
  runtime.setBridge(() => new Promise((done) => { resolve = done; }));
  await runtime.start();
  runtime.notify();
  await runtime.run(60_000);
  runtime.api.observeRequest({ request: { method: "turn/interrupt", params: { threadId: "thread-1" } } });
  resolve({ status: "ok", reachable: true });
  for (let index = 0; index < 30; index++) await Promise.resolve();
  assert.equal(runtime.api.snapshot().length, 0);
  assert.equal(runtime.calls.filter(([method]) => method === "turn/start").length, 0);
  assert.equal(runtime.timers.size, 0);
});

test("a new user turn or completion in another window invalidates recovery", async () => {
  for (const last of [{ id: "turn-other", status: "inProgress" }, { id: "turn-1", status: "interrupted" }]) {
    const runtime = harness({ reachable: true });
    await runtime.start();
    runtime.notify();
    runtime.setLast(last);
    await runtime.run(60_000);
    assert.equal(runtime.calls.filter(([method]) => method === "turn/start").length, 0);
    assert.equal(runtime.api.snapshot().length, 0);
  }
});

test("bridge failure remains pending and reinjection does not duplicate timers", async () => {
  const runtime = harness();
  await runtime.start();
  runtime.notify();
  runtime.setBridge(async () => { throw new Error("bridge temporarily disconnected"); });
  await runtime.run(60_000);
  runtime.reload();
  assert.equal(runtime.window.__codeyNetworkRecovery, runtime.api);
  assert.equal(runtime.api.snapshot()[0].waiting, true);
  assert.equal(runtime.timers.size, 1);
  runtime.api.dispose();
  assert.equal(runtime.timers.size, 0);
});

test("native request/response tracking and remote-host isolation", async () => {
  const runtime = harness();
  runtime.api.observeRequest({ hostId: "remote", request: { id: 1, method: "turn/start", params: { threadId: "remote" } } });
  assert.equal(runtime.api.snapshot().length, 0);
  runtime.api.observeRequest({ hostId: "local", request: { id: 2, method: "turn/start", params: { threadId: "thread-1" } } });
  runtime.notify({ id: "turn-1", status: "inProgress" }, "turn/started");
  runtime.notify(undefined, "turn/completed", "remote");
  assert.equal(runtime.api.snapshot()[0].waiting, false);
  runtime.notify();
  assert.equal(runtime.api.snapshot()[0].waiting, true);
});

test("native continuation traverses the request source gate without replacing its recovery entry", async () => {
  const runtime = harness({ reachable: true });
  runtime.api.observeRequest({ request: { id: 1, method: "turn/start", params: { threadId: "thread-1" } } });
  runtime.message({ type: "mcp-response", hostId: "local", message: { id: 1, result: { turn: { id: "turn-1" } } } });
  runtime.notify();
  runtime.setOnStart((params) => runtime.api.observeRequest({ request: { id: 2, method: "turn/start", params } }));
  await runtime.run(60_000);
  assert.equal(runtime.api.snapshot().length, 1);
  assert.equal(runtime.api.snapshot()[0].turnId, "turn-2");
  runtime.setLast(failed("turn-2"));
  runtime.notify();
  assert.equal(runtime.api.snapshot()[0].waiting, true);
});

test("two windows use a shared lock and recheck the native turn before continuing", async () => {
  let held = false;
  const locks = { async request(_key, _options, fn) {
    if (held) return fn(null);
    held = true;
    try { return await fn({}); } finally { held = false; }
  } };
  const first = harness({ reachable: true, locks });
  const second = harness({ reachable: true, locks });
  await first.start();
  await second.start();
  first.notify();
  second.notify();
  await Promise.all([first.run(60_000), second.run(60_000)]);
  assert.equal([...first.calls, ...second.calls].filter(([method]) => method === "turn/start").length, 1);
  second.setLast({ id: "turn-2", status: "inProgress" });
  await second.run(60_000);
  assert.equal(second.api.snapshot().length, 0);
});

test("new outgoing messages cancel an old wait and startup errors release tracking", async () => {
  const runtime = harness({ reachable: true });
  await runtime.start();
  runtime.notify();
  runtime.api.observeRequest({ request: { id: 3, method: "turn/start", params: { threadId: "thread-1" } } });
  assert.equal(runtime.api.snapshot()[0].waiting, false);
  assert.ok(![...runtime.timers.values()].some(({ delay }) => delay === 60_000));
  runtime.message({ type: "mcp-response", message: { id: 3, error: { message: "invalid request" } } });
  assert.equal(runtime.api.snapshot().length, 0);
});
