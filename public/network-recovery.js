(() => {
  const version = "1";
  if (window.__codeyNetworkRecovery?.version === version) return;
  window.__codeyNetworkRecovery?.dispose?.();

  const pending = new Map();
  const requests = new Map();
  const continuing = new Set();
  const interval = 60_000;
  const continuationPrompt = "网络连接已恢复。请基于当前会话历史继续之前尚未完成的任务；先核对已有工具结果和实际状态，不要重复已经完成的操作。";
  let disposed = false;
  let notice;
  const current = (entry) => !disposed && pending.get(entry.threadId) === entry;
  const statusType = (status) => typeof status === "string" ? status : status?.type;
  const transient = (error) => {
    const text = JSON.stringify(error || "");
    // 只恢复传输故障，不把凭据、额度、上下文或业务错误变成无限重试。
    if (/unauthorized|forbidden|invalid_api_key|authentication|rate_limit|quota|usage_limit|context_length|invalid_request|bad_request|model_not_found|400|401|403|404|422|429/i.test(text)) return false;
    return /upstream_(?:timeout|unreachable)|responseStream(?:Disconnected|ConnectionFailed)|httpConnectionFailed|stream disconnected|connection (?:refused|reset|closed)|network (?:error|unavailable)|请求上游.*超时|无法连接上游|error sending request/i.test(text);
  };
  const render = () => {
    const waiting = [...pending.values()].filter((entry) => entry.waiting);
    notice?.remove();
    notice = null;
    if (!waiting.length || !document.body) return;
    notice = document.createElement("div");
    notice.id = "codey-network-recovery-notice";
    notice.setAttribute("role", "status");
    notice.style.cssText = "position:fixed;bottom:72px;right:20px;z-index:2147483647;padding:12px 16px;border:1px solid #888;border-radius:12px;background:Canvas;color:CanvasText;font:13px system-ui;box-shadow:0 4px 20px #0002";
    const text = document.createElement("span");
    text.textContent = `网络中断，${waiting.length} 个任务正在后台等待；每分钟检测线路，恢复后继续。`;
    const stop = document.createElement("button");
    stop.type = "button";
    stop.textContent = "停止等待";
    stop.style.cssText = "margin-left:12px;cursor:pointer";
    stop.addEventListener("click", () => waiting.forEach((entry) => cancel(entry.threadId)));
    notice.append(text, stop);
    document.body.append(notice);
  };
  const cancel = (threadId) => {
    const entry = pending.get(threadId);
    if (!entry) return;
    window.clearTimeout(entry.timer);
    pending.delete(threadId);
    for (const [id, request] of requests) if (request === entry) requests.delete(id);
    render();
  };
  const schedule = (entry, delay) => {
    if (!current(entry)) return;
    window.clearTimeout(entry.timer);
    entry.timer = window.setTimeout(() => void tick(entry), delay);
  };
  const send = async (entry, method, params) => {
    if (entry.rpc) {
      const result = entry.rpc.sendRequest(method, params);
      try { return await result; } finally { try { result?.[Symbol.dispose]?.(); } catch {} }
    }
    const client = window.__codeyAppServerRequestClients?.get?.("local");
    if (!client || typeof client.enqueueRequest !== "function") throw new Error("会话接口尚未连接");
    return client.enqueueRequest(method, params);
  };
  const readLastTurn = async (entry) => {
    const result = await send(entry, "thread/read", { threadId: entry.threadId, includeTurns: true });
    return result?.thread?.turns?.at(-1);
  };
  const wait = (entry, turn) => {
    if (!current(entry) || turn?.id !== entry.turnId) return;
    if (turn.status !== "failed" || !transient(turn.error)) return cancel(entry.threadId);
    entry.waiting = true;
    render();
    schedule(entry, interval);
  };
  const recover = async (entry) => {
    if (!current(entry)) return;
    const bridge = window.__codexSessionDeleteBridge;
    if (typeof bridge !== "function") return;
    const probe = await bridge("/session/network-probe", { threadId: entry.threadId }, { timeoutMs: 15_000 });
    if (!current(entry) || probe?.status !== "ok" || probe.reachable !== true) return;
    let manager = entry.rpc;
    if (!manager) {
      await window.__codeyLoadSessionTools?.();
      manager = (await window.__codeyLoadCodexSessionController?.({ feature: "usage" }))?.manager;
    }
    if (!current(entry) || typeof manager?.sendFollowUpMessage !== "function") return;
    // 检测期间用户可能已发送新消息、停止或在另一个窗口继续，发送前再核对轮次。
    const last = await readLastTurn(entry);
    if (!current(entry)) return;
    if (last?.id !== entry.turnId || last.status !== "failed" || !transient(last.error)) return cancel(entry.threadId);
    entry.waiting = false;
    render();
    // 不重放旧 HTTP 请求或原始用户输入；由 Codex 沿现有工具结果和历史继续。
    continuing.add(entry.threadId);
    try {
      // 走原生 follow-up，恢复订阅、流所有权和权限设置，不能只调用裸 turn/start。
      const result = manager.sendFollowUpMessage(entry.threadId, { prompt: continuationPrompt, useUserMessageAdmission: true });
      let accepted;
      try { accepted = await result; } finally { try { result?.[Symbol.dispose]?.(); } catch {} }
      if (!current(entry)) return;
      entry.turnId = accepted?.turn?.id || (entry.turnId !== last.id ? entry.turnId : null);
    } catch (error) {
      if (!current(entry)) return;
      if (!transient(error?.message || error)) return cancel(entry.threadId);
      entry.waiting = true;
      render();
    } finally {
      continuing.delete(entry.threadId);
    }
  };
  const tick = async (entry) => {
    if (!current(entry) || entry.busy) return;
    entry.busy = true;
    try {
      if (entry.waiting) {
        // 同源窗口共用 Web Lock，避免两个窗口同时续接一个失败轮次。
        if (window.navigator?.locks?.request) {
          await window.navigator.locks.request(`codey-network-recovery:${entry.threadId}`, { ifAvailable: true }, (lock) => lock && recover(entry));
        } else {
          await recover(entry);
        }
      } else {
        const result = await send(entry, "thread/read", { threadId: entry.threadId, includeTurns: false });
        if (!current(entry)) return;
        if (statusType(result?.thread?.status) !== "active") {
          const last = await readLastTurn(entry);
          if (!current(entry)) return;
          if (!entry.turnId) entry.turnId = last?.id;
          if (last?.id !== entry.turnId) return cancel(entry.threadId);
          if (last.status !== "inProgress") wait(entry, last);
        }
      }
    } catch {
      // 本地桥接或线路仍未恢复时继续低频等待，不以检测失败终止原任务。
      if (current(entry) && entry.waiting) render();
    } finally {
      entry.busy = false;
      if (current(entry)) schedule(entry, entry.waiting ? interval : 15_000);
    }
  };
  const track = (threadId, rpc = null) => {
    if (typeof threadId !== "string" || !threadId || disposed) return null;
    cancel(threadId);
    const entry = { threadId, rpc, turnId: null, waiting: false, busy: false, timer: 0 };
    pending.set(threadId, entry);
    schedule(entry, 15_000);
    return entry;
  };
  const observeRequest = (detail) => {
    if (detail?.hostId && detail.hostId !== "local") return;
    const request = detail?.request;
    const threadId = request?.params?.threadId;
    if (!threadId) return;
    if (["turn/interrupt", "thread/archive"].includes(request.method)) return cancel(threadId);
    if (continuing.has(threadId) && request.params?.input?.length === 1
      && request.params.input[0]?.text === continuationPrompt) return;
    if (request.method !== "turn/start" || request.id == null) return;
    const id = String(request.id);
    if (requests.has(id)) return;
    const entry = track(threadId);
    if (entry) requests.set(id, entry);
  };
  const onMessage = (event) => {
    const data = event?.data;
    if (data?.hostId && data.hostId !== "local") return;
    if (data?.type === "mcp-response") {
      const message = data.message || data.response;
      const id = String(message?.id);
      const entry = requests.get(id);
      if (!entry) return;
      requests.delete(id);
      if (current(entry)) {
        if (message.error) cancel(entry.threadId);
        else entry.turnId = message.result?.turn?.id || entry.turnId;
      }
    } else if (data?.type === "mcp-notification") {
      const entry = pending.get(data.params?.threadId);
      if (!entry) return;
      const turn = data.params?.turn;
      if (data.method === "turn/started" && turn?.id) entry.turnId = turn.id;
      if (data.method === "turn/completed") wait(entry, turn);
    }
  };
  window.addEventListener("message", onMessage);
  window.__codeyNetworkRecovery = {
    version,
    observeRequest,
    async hostedTurnCall(rpc, method, threadId, options, ...rest) {
      const entry = track(threadId, rpc);
      try {
        const result = await rpc[method](threadId, options, ...rest);
        if (entry && current(entry)) entry.turnId = result?.turn?.id || entry.turnId;
        return result;
      } catch (error) {
        cancel(threadId);
        throw error;
      }
    },
    cancel,
    snapshot: () => [...pending.values()].map(({ threadId, turnId, waiting }) => ({ threadId, turnId, waiting })),
    dispose() {
      for (const threadId of [...pending.keys()]) cancel(threadId);
      disposed = true;
      requests.clear();
      continuing.clear();
      window.removeEventListener("message", onMessage);
    },
  };
})();
