import { useEffect, useRef, useState } from "react";
import { IconFolder, IconLoader2 } from "@tabler/icons-react";

import { invoke } from "./api";
import { errorText } from "./appUtils";
import { Button } from "./components/ui";
import { formatBytes } from "./formatters";

type StorageReport = {
  rows: { id: string; label: string; bytes: number; files: number; path: string; skipped: number }[];
  skipped: number;
};

function cancelScan(scanId: string) {
  void invoke("storage_overview", { action: "cancel", scanId }).catch(() => {});
}

export function StorageOverview() {
  const active = useRef<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [report, setReport] = useState<StorageReport | null>(null);
  const [error, setError] = useState("");
  const [expanded, setExpanded] = useState(false);

  useEffect(() => () => {
    if (active.current) cancelScan(active.current);
    active.current = null;
  }, []);

  async function scan() {
    if (active.current) {
      cancelScan(active.current);
      active.current = null;
      setBusy(false);
      return;
    }
    const scanId = crypto.randomUUID();
    active.current = scanId;
    setBusy(true);
    setError("");
    try {
      const next = await invoke<StorageReport>("storage_overview", { action: "scan", scanId });
      // 关闭或取消后，迟到的旧结果不能覆盖下一次扫描。
      if (active.current === scanId) {
        setReport(next);
        setExpanded(true);
      }
    } catch (cause) {
      if (active.current === scanId) setError(errorText(cause));
    } finally {
      if (active.current === scanId) {
        active.current = null;
        setBusy(false);
      }
    }
  }

  async function reveal(id: string) {
    setError("");
    try {
      await invoke("storage_overview", { action: "open", id });
    } catch (cause) {
      setError(errorText(cause));
    }
  }

  return (
    <section className="flex min-w-0 flex-col gap-2 rounded-xl border border-[var(--codey-border-subtle)] bg-[var(--codey-surface-muted)] p-3 text-xs">
      <div className="flex items-center gap-2">
        <div className="min-w-0 flex-1">
          <div className="font-semibold text-[var(--codey-text)]">存储空间</div>
          <div role="status" className="mt-1 text-[var(--codey-muted)]">
            {busy ? "正在统计本地文件大小…" : report
              ? `已统计 ${report.rows.length} 项，共 ${formatBytes(report.rows.reduce((sum, row) => sum + row.bytes, 0))}`
              : "按类别查看 Codey 和 Codex 的本地占用，不删除文件。"}
          </div>
        </div>
        {report && (
          <Button size="sm" variant="ghost" aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
            {expanded ? "收起" : "明细"}
          </Button>
        )}
        <Button size="sm" variant="outline" className="shrink-0" onClick={() => void scan()}>
          {busy && <IconLoader2 className="animate-spin" size={14} aria-hidden="true" />}
          {busy ? "取消扫描" : report ? "重新扫描" : "扫描占用"}
        </Button>
      </div>
      {error && <p role="alert" className="break-words text-danger">{error}</p>}
      {expanded && report && (
        <>
          <div className="text-[var(--codey-muted)]">
            按已知目录的文件大小统计，不等同于磁盘实际占用。
            {report.skipped > 0 && `已跳过 ${report.skipped} 个链接或不可访问的项目。`}
          </div>
          <ul aria-label="存储占用明细" className="max-h-56 divide-y divide-[var(--codey-border-subtle)] overflow-y-auto">
            {report.rows.map((row) => (
              <li key={row.id} className="flex items-center gap-2 py-2">
                <div className="min-w-0 flex-1">
                  <div className="flex flex-wrap justify-between gap-1 font-medium text-[var(--codey-text)]">
                    <span>{row.label}</span>
                    <span className="tabular-nums">{formatBytes(row.bytes)}</span>
                  </div>
                  <div className="mt-1 flex gap-1 text-[11px] text-[var(--codey-muted)]">
                    <span className="shrink-0">{row.files} 个文件{row.skipped > 0 ? "（不完整）" : ""}</span>
                    <code className="truncate select-all" title={row.path}>{row.path}</code>
                  </div>
                </div>
                <Button size="sm" variant="ghost" aria-label={`打开${row.label}目录`} title={row.path} onClick={() => void reveal(row.id)}>
                  <IconFolder size={15} aria-hidden="true" />
                </Button>
              </li>
            ))}
          </ul>
        </>
      )}
    </section>
  );
}
