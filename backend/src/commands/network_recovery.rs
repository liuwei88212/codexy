use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::AppState;
use crate::local_router;
use crate::system_proxy_client::SystemProxyClient;

static CLIENT: OnceLock<SystemProxyClient> = OnceLock::new();

pub(super) async fn probe(state: &Arc<AppState>, payload: &Value) -> Result<Value> {
    let thread_id = super::bridge_string(payload, "threadId");
    let id = thread_id.clone();
    let saved = tokio::task::spawn_blocking(move || {
        crate::session_model::read(crate::codex_config::codex_home(), &id)
    })
    .await??;
    let model = saved
        .get("model")
        .and_then(Value::as_str)
        .context("会话没有已确认的模型")?;
    let runtime = state
        .runtime
        .lock()
        .await
        .clone()
        .context("Codex 尚未启动")?;
    let route = runtime.network_recovery_route(&thread_id, model)?;
    // 只检测已生效线路，不接受页面传入任意 URL，也不发送生成请求或账号凭据。
    let url = route
        .upstream_url
        .as_deref()
        .map_err(|_| anyhow::anyhow!("线路地址无效"))?;
    let client = if let Some(proxy) = route.upstream_proxy.as_deref() {
        local_router::upstream_http_client_builder()
            .proxy(reqwest::Proxy::all(proxy)?)
            .build()?
    } else {
        if CLIENT.get().is_none() {
            let client = SystemProxyClient::new(local_router::upstream_http_client_builder).await?;
            let _ = CLIENT.set(client);
        }
        CLIENT
            .get()
            .expect("initialized network probe client")
            .current(url)
            .await
    };
    let reachable = probe_url(&client, url).await;
    Ok(json!({"status":"ok", "reachable":reachable}))
}

async fn probe_url(client: &reqwest::Client, url: &str) -> bool {
    // HEAD 常被模型端点拒绝；401/403/405 仍证明传输已恢复，鉴权由原生续接处理。
    // 网关超时、限流、服务端故障和代理认证失败则继续等待，不沿重定向访问其他站点。
    client
        .head(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .is_ok_and(|response| {
            let status = response.status();
            !status.is_server_error()
                && !status.is_redirection()
                && status.as_u16() != 407
                && status.as_u16() != 429
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn probes_only_headers_and_keeps_waiting_for_gateway_failures() {
        for (status, expected) in [
            (200, true),
            (401, true),
            (405, true),
            (302, false),
            (407, false),
            (429, false),
            (503, false),
            (504, false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/responses", listener.local_addr().unwrap());
            let task = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 4096];
                let count = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..count]);
                assert!(request.starts_with("HEAD /responses HTTP/1.1"));
                assert!(!request.to_ascii_lowercase().contains("authorization:"));
                socket.write_all(format!("HTTP/1.1 {status} Probe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            });
            let client = local_router::upstream_http_client_builder()
                .no_proxy()
                .build()
                .unwrap();
            assert_eq!(probe_url(&client, &url).await, expected, "status {status}");
            task.await.unwrap();
        }
    }
}
