import { useState } from "react";
import { IconChartBar, IconRefresh } from "@tabler/icons-react";
import type { OlemConfig, OlemStatus } from "./App.types";
import { invoke } from "./api";
import { errorText } from "./appUtils";
import {
  Badge, Button, Dialog, DialogContent, DialogDescription,
  DialogHeader, DialogTitle, Switch,
} from "./components/ui";
import {
  bytesPerToken, estimateOlemGain, type OlemGain, usdPerMillionTokens,
} from "./olemGain";

const options = [
  ["indexSearch", "索引检索", "按符号和文件检索代码，生成会话概览。关闭后其他功能仍可建立索引。"],
  ["impact", "修改影响分析", "查看调用关系和可能受影响的测试。"],
  ["guardedEdits", "代码修改保护", "提供带语法检查的 Olem 编辑，不接管其他写入工具。"],
  ["autoVerify", "自动验证", "Olem 编辑后执行项目检查，可能运行完整测试。"],
] as const;
const counts = new Intl.NumberFormat("zh-CN");

function OlemUsage({ container }: { container: HTMLElement | null }) {
  const [open, setOpen] = useState(false);
  const [loading, setLoading] = useState(false);
  const [gain, setGain] = useState<OlemGain | null>(null);
  const [error, setError] = useState("");

  async function load() {
    if (loading) return;
    setLoading(true);
    setError("");
    try {
      setGain(await invoke<OlemGain>("query_olem_gain"));
    } catch (reason) {
      setGain(null);
      setError(errorText(reason));
    } finally {
      setLoading(false);
    }
  }

  const estimate = gain && estimateOlemGain(gain);
  return (
    <>
      <Button
        className="feature-action-btn"
        size="xs"
        aria-haspopup="dialog"
        onClick={() => { setOpen(true); void load(); }}
      >
        <IconChartBar size={14} aria-hidden="true" />使用统计
      </Button>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent container={container} className="olem-usage max-w-[460px]">
          <DialogHeader>
            <DialogTitle>Olem 使用统计</DialogTitle>
            <DialogDescription>仅汇总 Codex 已信任项目的本地 Olem 记录。</DialogDescription>
          </DialogHeader>
          <div aria-live="polite" aria-busy={loading}>
            {error ? (
              <p role="alert">{error}</p>
            ) : gain && estimate && gain.eventCount > 0 ? (
              <>
                <dl>
                  <div><dt>避免重复读取</dt><dd>{counts.format(estimate.reads)} Token</dd></div>
                  <div><dt>编译与测试日志压缩</dt><dd>{counts.format(estimate.logs)} Token</dd></div>
                  <div><dt>预计节省费用</dt><dd>{estimate.cost}</dd></div>
                </dl>
                <small>
                  按每 {bytesPerToken} 字节约 1 Token、每百万输入 Token {usdPerMillionTokens} 美元估算，不代表实际账单。
                </small>
              </>
            ) : (
              <p>{loading ? "正在读取本地记录…" : gain?.incomplete ? "无法读取本地统计，请重试。" : "暂无节省记录。"}</p>
            )}
            {gain?.incomplete && gain.eventCount > 0 && <p>部分记录无法读取，未计入统计。</p>}
          </div>
          <div className="olem-usage-footer">
            <small>{gain && `${counts.format(gain.projectCount)} 个项目 · ${counts.format(gain.eventCount)} 条记录`}</small>
            <Button size="xs" loading={loading} onClick={load}>
              <IconRefresh size={14} aria-hidden="true" />{error ? "重试" : "刷新"}
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}

type OlemToolsCardProps = {
  config: OlemConfig;
  status: OlemStatus;
  isBusy: boolean;
  isWindowsClient: boolean;
  popupContainer: HTMLElement | null;
  onChange: (config: OlemConfig) => void;
};

export function OlemToolsCard({
  config, status, isBusy, isWindowsClient, popupContainer, onChange,
}: OlemToolsCardProps) {
  const source = status.projectName ? `项目“${status.projectName}”` : "Codex";
  const blocked = status.detectionFailed
    ? `无法确认 ${source} 的 Olem 配置，暂不加载内置工具。`
    : status.userConfigured
      ? `${source} 已配置 Olem 或占用同名服务${status.serverId ? `（${status.serverId}）` : ""}，不会重复加载。`
      : !status.available
        ? "当前安装未包含可用的 Olem 程序。"
        : "";
  const enabled = config.enabled && !blocked;
  const selected = options.filter(([key]) => config[key]).length;
  return (
    <div className={`feature-card ${enabled ? "active" : ""}`}>
      <div className="feature-card-header">
        <div className="feature-card-title">
          <strong>Olem 代码智能工具</strong>
          {status.version && <Badge variant="secondary" className="font-mono">v{status.version}</Badge>}
        </div>
        <div className="feature-card-actions">
          <OlemUsage container={popupContainer} />
          <Switch
            checked={enabled}
            disabled={isBusy || Boolean(blocked)}
            onCheckedChange={(checked) => onChange({ ...config, enabled: checked })}
            aria-label="启用 Olem 代码智能工具"
          />
        </div>
      </div>
      <div className="feature-card-body">
        <small>
          {blocked || (enabled
            ? "以下设置仅限制内置 Olem，至少保留一项功能。"
            : "按需检索符号、分析改动并保护代码编辑，可与 FastCtx 同时使用。")}
        </small>
        {blocked && config.enabled && (
          <Button size="xs" disabled={isBusy} onClick={() => onChange({ ...config, enabled: false })}>
            取消下次启用
          </Button>
        )}
      </div>
      {enabled && (
        <div className="olem-options" role="group" aria-label="Olem 功能">
          {options.map(([key, label, description]) => (
            <div className="olem-option" key={key}>
              <div>
                <span>{label}</span>
                <small id={`olem-${key}-note`}>
                  {description}
                  {key === "autoVerify" && (isWindowsClient
                    ? " Windows 无完整写入隔离，仅在信任项目命令时开启。"
                    : " 仅在信任项目命令时开启。")}
                </small>
              </div>
              <Switch
                checked={config[key]}
                disabled={isBusy || (selected === 1 && config[key])}
                onCheckedChange={(checked) => onChange({ ...config, [key]: checked })}
                aria-label={`Olem ${label}`}
                aria-describedby={`olem-${key}-note`}
              />
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
