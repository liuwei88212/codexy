//! Olem MCP 的进程级权限边界。仅限制本次 Codey 启动的服务，不接管用户的 MCP。
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use crate::config::OlemConfig;
use crate::subagent::rules::ToolClass;

pub(crate) const ARGUMENT: &str = "--codey-olem-mcp";
pub(crate) const RUNTIME_TOOLS_ENV: &str = "CODEY_SUBAGENT_GATE_OLEM_TOOLS";
const EXPLORE: &str = "olem_explore";
const IMPACT: &str = "olem_impact";
const APPLY: &str = "olem_apply";
const VERIFY: &str = "olem_verify";

impl OlemConfig {
    pub(crate) fn tools(self) -> Vec<&'static str> {
        [
            (self.index_search, EXPLORE),
            (self.impact, IMPACT),
            (self.guarded_edits, APPLY),
            (self.auto_verify, VERIFY),
        ]
        .into_iter()
        .filter_map(|(enabled, name)| enabled.then_some(name))
        .collect()
    }
}

fn policy(tools: &[String]) -> Result<OlemConfig> {
    let has = |name| tools.iter().any(|tool| tool == name);
    let config = OlemConfig {
        enabled: true,
        index_search: has(EXPLORE),
        impact: has(IMPACT),
        guarded_edits: has(APPLY),
        auto_verify: has(VERIFY),
    };
    ensure!(
        !tools.is_empty() && config.tools() == tools,
        "无效的 Olem 工具权限"
    );
    Ok(config)
}

pub(crate) fn hook_access(name: &str, input: Option<&Value>) -> Option<(ToolClass, bool)> {
    let tool = name.strip_prefix("mcp__olem__")?;
    let args = std::env::var(RUNTIME_TOOLS_ENV).ok()?;
    managed_access(&args, tool, input)
}

fn managed_access(args: &str, tool: &str, input: Option<&Value>) -> Option<(ToolClass, bool)> {
    let args = args.parse::<toml_edit::Value>().ok()?;
    let mut values = args.as_array()?.iter();
    if values.next()?.as_str()? != ARGUMENT {
        return None;
    }
    let tools = values
        .map(|arg| arg.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    let config = policy(&tools).ok()?;
    if !config.tools().contains(&tool) {
        return None;
    }
    // 只有明确不运行检查的影响分析才可按只读放行。自动验证的编辑同时需要写入和命令权限。
    match tool {
        EXPLORE => Some((ToolClass::Read, false)),
        IMPACT
            if input
                .and_then(Value::as_object)
                .is_some_and(|args| args.get("run_checks").is_none_or(|value| value == false)) =>
        {
            Some((ToolClass::Read, false))
        }
        IMPACT | VERIFY => Some((ToolClass::Command, false)),
        APPLY => Some((ToolClass::Write, config.auto_verify)),
        _ => None,
    }
}

fn prepare_request(message: &mut Value, config: OlemConfig) -> Result<()> {
    ensure!(message.is_object(), "Olem 只接受单条 MCP 消息");
    if message["method"] != "tools/call" {
        return Ok(());
    }
    let params = &mut message["params"];
    let tool = params["name"].as_str().context("Olem 工具名缺失")?;
    ensure!(config.tools().contains(&tool), "此 Olem 工具未启用");
    match tool {
        IMPACT if !config.auto_verify => {
            let check = &params["arguments"]["run_checks"];
            ensure!(
                check.is_null() || check == false,
                "自动验证已关闭，请省略 run_checks"
            );
        }
        APPLY => {
            let args = params["arguments"]
                .as_object_mut()
                .context("缺少编辑参数")?;
            // Olem 还会把 edits[i].verify 提升为整个事务的验证参数。
            let verify = args.get("verify").is_some_and(|v| !v.is_null())
                || args
                    .get("edits")
                    .and_then(Value::as_array)
                    .is_some_and(|edits| edits.iter().any(|edit| !edit["verify"].is_null()));
            ensure!(
                config.auto_verify || !verify,
                "自动验证已关闭，请省略 verify"
            );
            if config.auto_verify && !verify {
                args.insert("verify".into(), json!("affected"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn filter_response(message: &mut Value, config: OlemConfig) {
    let Some(result) = message.get_mut("result") else {
        return;
    };
    let allowed = config.tools();
    if result["serverInfo"]["name"] == "olem" {
        result["instructions"] = json!(format!(
            "Olem: {}. Pass the absolute repository path as cwd. Use the latest read rev for edits. Only listed tools are available.",
            allowed.join(", ")
        ));
    }
    if let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain_mut(|tool| {
            let Some(name) = tool["name"].as_str() else {
                return false;
            };
            if !allowed.contains(&name) {
                return false;
            }
            let inline = match name {
                APPLY => "verify",
                IMPACT => "run_checks",
                _ => return true,
            };
            if !config.auto_verify
                && let Some(properties) = tool
                    .pointer_mut("/inputSchema/properties")
                    .and_then(Value::as_object_mut)
            {
                properties.remove(inline);
            }
            true
        });
    }
}

async fn read_message(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Option<Value>> {
    // 只缓冲一帧，异常进程不能靠缺少换行无限扩展缓冲区。
    const LIMIT: u64 = 64 * 1024 * 1024;
    let mut line = Vec::new();
    let n = reader.take(LIMIT + 1).read_until(b'\n', &mut line).await?;
    ensure!(n as u64 <= LIMIT, "Olem MCP 消息过大");
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&line)?))
}

async fn write_message(out: &mut (impl AsyncWriteExt + Unpin), message: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(message)?;
    bytes.push(b'\n');
    out.write_all(&bytes).await?;
    out.flush().await?;
    Ok(())
}

async fn relay(config: OlemConfig) -> Result<()> {
    let mut command = tokio::process::Command::new(crate::codex_config::olem_binary_path()?);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command
        .args([
            "mcp", "--global", "--direct", "--host", "codex", "--mode", "full",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("启动内置 Olem 失败")?;
    let mut input = child.stdin.take().context("无法写入 Olem")?;
    let mut output = BufReader::new(child.stdout.take().context("无法读取 Olem")?);
    let stdout = Mutex::new(tokio::io::stdout());
    let writer = &stdout;
    // 双向独立转发，长查询期间仍可取消；子进程退出后绝不重放写入。
    let requests = async move {
        let mut client = BufReader::new(tokio::io::stdin());
        while let Some(mut message) = read_message(&mut client).await? {
            if let Err(error) = prepare_request(&mut message, config) {
                if let Some(id) = message.get("id") {
                    let reply = json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32602, "message": error.to_string()}});
                    write_message(&mut *writer.lock().await, &reply).await?;
                }
                continue;
            }
            write_message(&mut input, &message).await?;
        }
        drop(input);
        Ok::<_, anyhow::Error>(())
    };
    let responses = async {
        while let Some(mut message) = read_message(&mut output).await? {
            filter_response(&mut message, config);
            write_message(&mut *stdout.lock().await, &message).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::pin!(responses);
    tokio::select! {
        result = requests => {
            result?;
            tokio::time::timeout(Duration::from_secs(5), responses).await??;
        }
        result = &mut responses => result?,
    }
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await??;
    ensure!(status.success(), "Olem 异常退出：{status}");
    Ok(())
}

pub(crate) fn run_if_requested() -> Result<bool> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(ARGUMENT)) {
        return Ok(false);
    }
    let tools: Vec<_> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
    let config = policy(&tools)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(relay(config));
    // 子进程先退出时，阻塞中的宿主标准输入没有 EOF。
    runtime.shutdown_background();
    result.map(|_| true)
}
