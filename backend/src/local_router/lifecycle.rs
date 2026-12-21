use super::responses::format_upstream_headers;
use super::*;
use crate::codey_plugins::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleOutcome, LifecycleRequest, LifecycleResponse,
    LifecycleStage, has_plugins,
};
use crate::route_request_log::UploadProgress;
use http_body::{Body as HttpBody, Frame};
use std::pin::Pin;
use std::task::{Context, Poll};

tokio::task_local! {
    pub(super) static CURRENT_LIFECYCLE_FAILURE: std::cell::RefCell<Option<(u16, String)>>;
}

pub(super) fn observe_lifecycle_response_failure(event: &Value) {
    if !responses_event_is_failure(event) {
        return;
    }
    let error = event
        .pointer("/response/error")
        .or_else(|| event.get("error"))
        .unwrap_or(event);
    let status = error
        .pointer("/codey/httpStatus")
        .or_else(|| error.get("status"))
        .or_else(|| event.get("status"))
        .and_then(Value::as_u64)
        .filter(|status| (400..600).contains(status))
        .unwrap_or(502) as u16;
    let code = first_string_at(
        error,
        &[
            "/codey/errorCode",
            "/codey/upstreamCode",
            "/codey/originalCode",
            "/code",
        ],
    )
    .unwrap_or("upstream_response_failed");
    let _ = CURRENT_LIFECYCLE_FAILURE.try_with(|failure| {
        failure
            .borrow_mut()
            .get_or_insert_with(|| (status, code.to_owned()));
    });
}

/// hyper 1.11 HTTP/1 的默认写缓冲上限（`DEFAULT_MAX_BUFFER_SIZE`）。
/// 缓冲还放得下时，连接会先把正文取完并丢掉，再去刷套接字；响应头期限因此
/// 会把仍堵在用户态缓冲里的历史上传算进去。最后一块必须至少这么大，连接
/// 才会先写完它，再结束正文。
const HYPER_H1_WRITE_BUFFER_BYTES: usize = 8192 + 4096 * 100;

pub(super) fn apply_codey_plugin_header_patches(
    headers: &mut HeaderMap,
    patches: Vec<crate::codey_plugins::HeaderPatch>,
) -> Result<(), LifecycleError> {
    let parsed = patches
        .into_iter()
        .map(|patch| {
            if !crate::codey_plugins::allowed_header_name(&patch.name) {
                return None;
            }
            let name = HeaderName::from_bytes(patch.name.as_bytes()).ok()?;
            let value = match patch.value {
                Some(value) => Some(HeaderValue::from_str(&value).ok()?),
                None => None,
            };
            Some((name, value))
        })
        .collect::<Option<Vec<_>>>();
    // 任一补丁无法成为合法 HTTP 头时保持原请求不变。静默跳过会把其他插件
    // 已经校验过的修改一起丢掉，调用方应终止这次生命周期。
    let Some(parsed) = parsed else {
        return Err(LifecycleError {
            status: 502,
            code: "plugin_invalid_headers".into(),
            message: "插件请求生命周期处理失败".into(),
        });
    };
    for (name, value) in parsed {
        if let Some(value) = value {
            headers.insert(name, value);
        } else {
            headers.remove(name);
        }
    }
    Ok(())
}

pub(super) fn lifecycle_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.to_string(), value.to_owned()))
        })
        .collect()
}

pub(super) fn request_lifecycle(
    headers: &HeaderMap,
    resolved: &RouteSelection,
    bridge: ProtocolBridge,
    request_kind: ResponsesRequestKind,
    stream: bool,
    subagent: bool,
) -> LifecycleRequest {
    if !has_plugins() {
        return LifecycleRequest::inert();
    }
    let upstream_account_id = headers
        .get(CHATGPT_ACCOUNT_ID_HEADER)
        .and_then(|v| v.to_str().ok());
    let access_token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim());
    // 已解析令牌中的套餐声明只作为可选元数据，不推测缺失的账号身份。
    let account_type = resolved
        .route
        .official_account
        .then(|| {
            access_token
                .and_then(crate::official_accounts::jwt_claims)
                .and_then(|claims| {
                    claims
                        .get("https://api.openai.com/auth")?
                        .get("chatgpt_plan_type")?
                        .as_str()
                        .map(str::to_owned)
                })
        })
        .flatten();
    let metadata = json!({
        "requestId": current_router_request_id().unwrap_or_else(|| Uuid::new_v4().to_string()),
        "routeId": resolved.provider_id,
        "officialAccountId": resolved.route.official_auth.as_ref().map(|auth| auth.account_id.as_str()),
        "officialAccountEmail": official_account_email(&resolved.route),
        "upstreamAccountId": upstream_account_id,
        "accountType": account_type,
        "requestedModel": resolved.requested_model,
        "model": resolved.upstream_model,
        "protocol": bridge.upstream_protocol().label(),
        "stream": stream,
        "requestKind": request_kind.label(),
        "subagent": subagent,
    });
    let credentials = resolved
        .route
        .official_account
        .then(|| {
            access_token.map(|token| {
                json!({
                    "accessToken": token,
                    "upstreamAccountId": upstream_account_id,
                })
            })
        })
        .flatten();
    let mut lifecycle = LifecycleRequest::new(metadata, credentials);
    lifecycle.set_transport_context(
        resolved.route.official_account,
        bridge == ProtocolBridge::NativeResponses && resolved.route.plugin_transport.is_none(),
    );
    lifecycle
}

fn official_account_email(route: &RouteTarget) -> Option<&str> {
    if !route.official_account {
        return None;
    }
    route.official_auth.as_ref()?.email.as_deref()
}

struct SignaledRequestBody {
    progress: Arc<UploadProgress>,
    bytes: Bytes,
    cursor: usize,
    /// 已交出结束帧；按 Content-Length 结束的实现可能跳过该帧，由 Drop 补发完成信号。
    ended: bool,
    uploaded: Option<tokio::sync::oneshot::Sender<()>>,
}

impl SignaledRequestBody {
    /// 下一块的结束位置。剩余部分比写缓冲更小时并入当前块，避免最后一块
    /// 还能留在缓冲里，连接却已经认为正文结束。
    fn next_chunk_end(&self) -> usize {
        let remaining = self.bytes.len() - self.cursor;
        if remaining <= HYPER_H1_WRITE_BUFFER_BYTES {
            return self.bytes.len();
        }
        let end = self.cursor + HYPER_H1_WRITE_BUFFER_BYTES;
        let tail = self.bytes.len() - end;
        if tail < HYPER_H1_WRITE_BUFFER_BYTES {
            self.bytes.len()
        } else {
            end
        }
    }
}

impl Drop for SignaledRequestBody {
    fn drop(&mut self) {
        // Content-Length 已满足时 Hyper 可以直接丢弃正文，不再轮询结束帧。
        if self.cursor == self.bytes.len()
            && let Some(uploaded) = self.uploaded.take()
        {
            let _ = uploaded.send(());
        }
    }
}

impl HttpBody for SignaledRequestBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let body = self.get_mut();
        if body.cursor >= body.bytes.len() {
            // 大请求的最后一块已经占满写缓冲。is_end_stream 在此之前仍为假，
            // 连接会先把这块刷进套接字，再来取结束帧。这里才通知上传结束。
            body.ended = true;
            if let Some(uploaded) = body.uploaded.take() {
                let _ = uploaded.send(());
            }
            return Poll::Ready(None);
        }
        let end = body.next_chunk_end();
        let chunk = body.bytes.slice(body.cursor..end);
        body.progress.submitted(chunk.len());
        body.cursor = end;
        Poll::Ready(Some(Ok(Frame::data(chunk))))
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.bytes.len().saturating_sub(self.cursor) as u64)
    }

    fn is_end_stream(&self) -> bool {
        self.ended
    }
}

/// 响应头等待。`after_upload` 只覆盖网关收齐正文之后的首字或生成时间；
/// 切模型重放的历史可能还在 HTTP/2 或内核发送缓冲里，按正文大小补上这段传输。
pub(crate) fn response_header_timeout(body_len: usize, after_upload: Duration) -> Duration {
    let transit_secs = (body_len as u64) / BUFFERED_UPLOAD_BYTES_PER_SEC;
    after_upload
        .saturating_add(Duration::from_secs(transit_secs))
        .min(UPSTREAM_RESPONSE_TIMEOUT)
}

fn signaled_request_body(
    bytes: Bytes,
    progress: Arc<UploadProgress>,
) -> (reqwest::Body, tokio::sync::oneshot::Receiver<()>) {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    if bytes.is_empty() {
        let _ = sender.send(());
        return (reqwest::Body::from(bytes), receiver);
    }
    (
        reqwest::Body::wrap(SignaledRequestBody {
            progress,
            bytes,
            cursor: 0,
            ended: false,
            uploaded: Some(sender),
        }),
        receiver,
    )
}

/// 等待上游响应头。大请求体（切模型后的整段历史）先上传，上传完成后再应用
/// 响应头期限；上传本身只受响应总期限约束，避免还在传正文时被记成 504。
/// 协议栈取走正文不等于网关已经收齐，期限里包含这段缓冲传输。
pub(super) async fn send_for_response_headers(
    builder: reqwest::RequestBuilder,
    body: Bytes,
    header_timeout: Duration,
    progress: Arc<UploadProgress>,
    mut on_uploaded: impl FnMut() + Send,
) -> std::result::Result<
    std::result::Result<reqwest::Response, reqwest::Error>,
    tokio::time::error::Elapsed,
> {
    let header_timeout = response_header_timeout(body.len(), header_timeout);
    let deadline = tokio::time::Instant::now() + UPSTREAM_RESPONSE_TIMEOUT;
    let mut retained_body = Some(body);
    let mut released = false;
    let result = tokio::time::timeout_at(deadline, async {
        let mut builder = builder;
        for retry in 0..=3 {
            let next_builder = builder.try_clone();
            if retry > 0 {
                progress.retried();
            }
            let (payload, mut uploaded) = signaled_request_body(
                retained_body.as_ref().expect("not uploaded").clone(),
                Arc::clone(&progress),
            );
            let send = builder.body(payload).send();
            tokio::pin!(send);
            let result = tokio::select! {
                biased;
                result = &mut send => result,
                uploaded = &mut uploaded => {
                    if uploaded.is_ok() {
                        // 上传后立即释放副本及内存名额；此后绝不透明重放。
                        retained_body.take();
                        released = true;
                        on_uploaded();
                        return tokio::time::timeout(header_timeout, send).await;
                    }
                    // 建连失败也会关闭上传信号，必须读取实际错误才能决定是否重连。
                    send.await
                }
            };
            let retryable = result.as_ref().err().is_some_and(transient_connect_error);
            // 即使底层把错误归为建连失败，只要已交出部分正文，结果就不再确定。
            if retry == 3 || !retryable || next_builder.is_none() || progress.bytes() != 0 {
                return Ok(result);
            }
            // 仅重连尚未发送 HTTP 请求的瞬时故障；1/2/4 秒退避共用同一期限。
            tokio::time::sleep(Duration::from_secs(1 << retry)).await;
            builder = next_builder.expect("retryable request builder");
        }
        unreachable!("bounded connection attempts")
    })
    .await;
    retained_body.take();
    if !released {
        on_uploaded();
    }
    result.and_then(|result| result)
}

fn transient_connect_error(error: &reqwest::Error) -> bool {
    if !error.is_connect() {
        return false;
    }
    let mut source = std::error::Error::source(error);
    while let Some(error) = source {
        if let Some(error) = error.downcast_ref::<std::io::Error>() {
            return matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::TimedOut
            );
        }
        source = error.source();
    }
    false
}

/// 生命周期只允许在尚未向下游写出响应时重发。与 reasoning 回退共享两次发送预算。
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_lifecycle_http<D, F>(
    downstream: &mut D,
    lifecycle: &mut LifecycleRequest,
    client: &reqwest::Client,
    url: &str,
    headers: &mut HeaderMap,
    body: Bytes,
    on_uploaded: &mut F,
    attempts: &mut AttemptBudget,
    timeout: Duration,
    plugin: Option<&plugin_transport::Target>,
) -> Result<
    std::result::Result<
        std::result::Result<reqwest::Response, reqwest::Error>,
        tokio::time::error::Elapsed,
    >,
>
where
    D: ResponsesDownstream + ?Sized,
    F: FnMut() + Send,
{
    let url = reqwest::Url::parse(url)?;
    lifecycle.set_upstream_target(&url)?;
    let mut retained_body = Some(body);
    loop {
        let decision = await_upstream(
            downstream,
            lifecycle.dispatch(
                LifecycleStage::BeforeSend,
                attempts.attempt_index(),
                lifecycle_headers(headers),
                None,
            ),
        )
        .await??;
        match decision {
            LifecycleDecision::Continue(patches) => {
                apply_codey_plugin_header_patches(headers, patches)?
            }
            LifecycleDecision::Retry(_) => {
                return Err(LifecycleError {
                    status: 409,
                    code: "plugin_retry_invalid_stage".into(),
                    message: "请求发送前不能要求重发".into(),
                }
                .into());
            }
        }
        lifecycle.apply_api_key(headers)?;
        await_upstream(downstream, lifecycle.mint_turn_state(client)).await??;
        lifecycle.apply_turn_state(headers)?;
        let payload = retained_body
            .as_ref()
            .expect("plugin retry keeps the uploaded body")
            .clone();
        // 线路和修复逻辑仍持有明文正文及原始头，避免重试时把明文误标为 zstd。
        let original_bytes = payload.len();
        let mut wire_headers = headers.clone();
        let payload = if plugin.is_none() {
            if payload.len() >= REQUEST_JSON_OFFLOAD_BYTES
                && supports_http_request_compression(url.as_str(), &wire_headers)
            {
                // 大会话的压缩不能阻塞流式事件、心跳和其它请求。异常时仍用原文。
                let input = payload.clone();
                let encoded = tokio::task::spawn_blocking(move || compress_http_body(&input));
                match await_upstream(downstream, encoded).await? {
                    Ok(Some(bytes)) => mark_zstd_body(&mut wire_headers, bytes),
                    _ => payload,
                }
            } else {
                encode_http_request_body(url.as_str(), &mut wire_headers, payload)
            }
        } else {
            payload
        };
        if let Some(probe) = downstream.request_log_probe() {
            probe.set_upstream_request_headers(&format_upstream_headers(&wire_headers));
        }
        // 以这条请求启动时的插件快照为准。上传过程中全局插件被关掉时，
        // 快照仍可能在响应头之后要求重发，正文必须还在。
        let keep_uploaded_body = lifecycle.is_active();
        attempts.begin_send()?;
        let send_probe = downstream.request_log_probe().cloned();
        let transport = attempts.transport;
        let trigger = match attempts.retry_reason() {
            Some(RetryReason::Plugin) => crate::route_request_log::AttemptTrigger::PluginRetry,
            Some(RetryReason::ReasoningText | RetryReason::EncryptedReasoning) => {
                crate::route_request_log::AttemptTrigger::ReasoningRepair
            }
            None => crate::route_request_log::AttemptTrigger::Initial,
        };
        let result = await_upstream(downstream, async {
            // 下游取消可能让 wait_for_upstream 在首次 poll 之前结束，
            // 此时不能把未启动的发送记作一次上游尝试。
            let progress = Arc::new(UploadProgress::default());
            if let Some(probe) = &send_probe {
                probe.begin_upstream_attempt(transport, trigger);
                if plugin.is_none() {
                    probe.track_upload(
                        original_bytes,
                        payload.len(),
                        payload.len() < original_bytes,
                        Arc::clone(&progress),
                    );
                }
            }
            send_route_response_headers(
                plugin,
                codey_plugin_sdk::transport::Operation::Responses,
                client,
                url.as_str(),
                &wire_headers,
                payload,
                timeout,
                progress,
                &mut || {
                    if !keep_uploaded_body {
                        retained_body.take();
                    }
                    on_uploaded();
                },
            )
            .await
        })
        .await;
        if let Some(probe) = downstream.request_log_probe() {
            use crate::route_request_log::{AttemptOutcome, AttemptPhase};
            match &result {
                Ok(Ok(Ok(response))) => probe.record_attempt_headers(response.status().as_u16()),
                Ok(Ok(Err(error))) => probe.finish_upstream_attempt(
                    if error.is_timeout() {
                        AttemptOutcome::TimedOut
                    } else {
                        AttemptOutcome::Failed
                    },
                    AttemptPhase::ResponseHeaders,
                ),
                Ok(Err(_)) => probe.finish_upstream_attempt(
                    AttemptOutcome::TimedOut,
                    AttemptPhase::ResponseHeaders,
                ),
                Err(error) => probe.finish_upstream_attempt(
                    if error.is::<DownstreamClosed>() || error.is::<DownstreamResponseInterrupt>() {
                        AttemptOutcome::Cancelled
                    } else {
                        AttemptOutcome::Failed
                    },
                    AttemptPhase::Send,
                ),
            }
        }
        let result = result?;
        attempts.finish_send(matches!(&result, Ok(Ok(_))));
        let Ok(Ok(response)) = &result else {
            return Ok(result);
        };
        let decision = await_upstream(
            downstream,
            lifecycle.dispatch(
                LifecycleStage::AfterHeaders,
                attempts.attempt_index(),
                lifecycle_headers(headers),
                Some(LifecycleResponse {
                    status: response.status().as_u16(),
                    headers: lifecycle_headers(response.headers()),
                }),
            ),
        )
        .await??;
        match decision {
            LifecycleDecision::Continue(_) => return Ok(result),
            LifecycleDecision::Retry(patches) => {
                if !attempts.reserve_retry(RetryReason::Plugin, downstream.event_stream_started()) {
                    return Err(LifecycleError {
                        status: 409,
                        code: "plugin_retry_limit".into(),
                        message: "请求已达到重发上限或响应已经开始".into(),
                    }
                    .into());
                }
                if let Some(probe) = downstream.request_log_probe() {
                    probe.finish_upstream_attempt(
                        crate::route_request_log::AttemptOutcome::Superseded,
                        crate::route_request_log::AttemptPhase::ResponseHeaders,
                    );
                }
                drop(result);
                apply_codey_plugin_header_patches(headers, patches)?;
                if let Some(probe) = downstream.request_log_probe() {
                    probe.mark_fallback(attempts.retry_reason().expect("reserved retry").label());
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_route_response_headers(
    plugin: Option<&plugin_transport::Target>,
    operation: codey_plugin_sdk::transport::Operation,
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    body: Bytes,
    limit: Duration,
    progress: Arc<UploadProgress>,
    mut on_uploaded: impl FnMut() + Send,
) -> std::result::Result<
    std::result::Result<reqwest::Response, reqwest::Error>,
    tokio::time::error::Elapsed,
> {
    if let Some(target) = plugin {
        let result = tokio::time::timeout(
            response_header_timeout(body.len(), limit),
            plugin_transport::send(target, operation, headers, body),
        )
        .await;
        on_uploaded();
        result.map(Ok)
    } else {
        send_for_response_headers(
            client.post(url).headers(headers.clone()),
            body,
            limit,
            progress,
            on_uploaded,
        )
        .await
    }
}

fn supports_http_request_compression(url: &str, headers: &HeaderMap) -> bool {
    // 只对已知支持 zstd 的官方 Codex 接口压缩，第三方和插件传输保持原契约。
    !headers.contains_key(CONTENT_ENCODING)
        && url
            .strip_suffix("/responses/compact")
            .or_else(|| url.strip_suffix("/responses"))
            .is_some_and(crate::codex_provider::is_official_base_url)
}

fn compress_http_body(body: &Bytes) -> Option<Bytes> {
    // 失败或不省空间时仍发送原 JSON，不额外重试模型请求。
    zstd::stream::encode_all(Cursor::new(body.as_ref()), 1)
        .ok()
        .filter(|encoded| encoded.len() < body.len())
        .map(Bytes::from)
}

fn mark_zstd_body(headers: &mut HeaderMap, encoded: Bytes) -> Bytes {
    headers.remove(reqwest::header::CONTENT_LENGTH);
    headers.insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
    encoded
}

fn encode_http_request_body(url: &str, headers: &mut HeaderMap, body: Bytes) -> Bytes {
    if body.len() >= 1024
        && supports_http_request_compression(url, headers)
        && let Some(encoded) = compress_http_body(&body)
    {
        return mark_zstd_body(headers, encoded);
    }
    body
}

/// 汇总写回的错误与传输结果，避免 HTTP 错误成功写回时被误报为请求完成。
pub(super) struct LifecycleDownstream<'a, D: ResponsesDownstream + ?Sized> {
    pub inner: &'a mut D,
    pub status: Option<u16>,
    pub error: Option<String>,
}

impl<D: ResponsesDownstream + ?Sized> LifecycleDownstream<'_, D> {
    pub fn finish(&self, lifecycle: &mut LifecycleRequest, result: &Result<()>) {
        let cancelled = result.as_ref().err().is_some_and(|error| {
            error.is::<DownstreamClosed>()
                || error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::NotConnected
                    )
                })
        });
        let outcome = if cancelled {
            LifecycleOutcome::Cancelled
        } else if result.is_err() || self.error.is_some() || self.status.is_some_and(|s| s >= 400) {
            LifecycleOutcome::Failed
        } else {
            LifecycleOutcome::Completed
        };
        let code = self.error.as_deref().or_else(|| {
            result.as_ref().err().map(|_| {
                if cancelled {
                    "downstream_closed"
                } else {
                    "upstream_response_failed"
                }
            })
        });
        lifecycle.finish(outcome, self.status, code);
    }
}

#[async_trait]
impl<D: ResponsesDownstream + ?Sized> ResponsesDownstream for LifecycleDownstream<'_, D> {
    async fn wait_for_admission<T, F>(&mut self, future: F) -> Result<T>
    where
        T: Send,
        F: std::future::Future<Output = T> + Send,
    {
        self.inner.wait_for_admission(future).await
    }
    async fn write_admission_error(
        &mut self,
        status: u16,
        code: &str,
        message: String,
        route: Option<&RouteTarget>,
    ) -> Result<()> {
        self.inner
            .write_admission_error(status, code, message, route)
            .await
    }
    async fn wait_for_upstream<T, F>(&mut self, future: F) -> Result<T>
    where
        T: Send,
        F: std::future::Future<Output = T> + Send,
    {
        self.inner.wait_for_upstream(future).await
    }
    fn is_websocket(&self) -> bool {
        self.inner.is_websocket()
    }
    fn event_stream_started(&self) -> bool {
        self.inner.event_stream_started()
    }
    fn set_streaming_errors(&mut self, enabled: bool) {
        self.inner.set_streaming_errors(enabled);
    }
    fn set_compaction_disconnect_monitor(&mut self, enabled: bool) {
        self.inner.set_compaction_disconnect_monitor(enabled);
    }
    fn compaction_disconnect_monitor(&self) -> bool {
        self.inner.compaction_disconnect_monitor()
    }
    fn request_log_probe(&self) -> Option<&RouteRequestLogProbe> {
        self.inner.request_log_probe()
    }
    fn select_route(&mut self, route: &RouteTarget) {
        self.inner.select_route(route);
    }
    fn prepare_native_http_fallback(
        &mut self,
        route: &RouteTarget,
        headers: &HeaderMap,
        body: &mut Value,
    ) -> Result<bool> {
        self.inner
            .prepare_native_http_fallback(route, headers, body)
    }
    fn adapted_history(&mut self) -> Option<&mut AdaptedResponsesHistory> {
        self.inner.adapted_history()
    }
    async fn write_error(
        &mut self,
        status: u16,
        code: &str,
        message: String,
        route: Option<&RouteTarget>,
    ) -> Result<()> {
        self.status = Some(status);
        self.error = Some(code.into());
        self.inner.write_error(status, code, message, route).await
    }
    async fn write_text_error(&mut self, status: u16, code: &str, message: String) -> Result<()> {
        self.status = Some(status);
        self.error = Some(code.into());
        self.inner.write_text_error(status, code, message).await
    }
    async fn write_response_failure(&mut self, failure: &ResponsesFailure) -> Result<()> {
        self.status = Some(failure.status);
        self.error = Some(failure.code.clone());
        self.inner.write_response_failure(failure).await
    }
    async fn write_json_response_failure(&mut self, failure: &ResponsesFailure) -> Result<()> {
        self.status = Some(failure.status);
        self.error = Some(failure.code.clone());
        self.inner.write_json_response_failure(failure).await
    }
    async fn write_json(&mut self, status: u16, value: &Value) -> Result<()> {
        self.status = Some(status);
        self.inner.write_json(status, value).await
    }
    async fn start_event_stream(&mut self) -> Result<()> {
        self.status = Some(200);
        self.inner.start_event_stream().await
    }
    async fn write_event(&mut self, event: &Value) -> Result<()> {
        observe_lifecycle_response_failure(event);
        self.inner.write_event(event).await
    }
    async fn write_borrowed_delta(
        &mut self,
        event_type: &'static str,
        response_id: &str,
        item_id: &str,
        output_index: usize,
        content_index: Option<usize>,
        delta: &str,
    ) -> Result<()> {
        self.inner
            .write_borrowed_delta(
                event_type,
                response_id,
                item_id,
                output_index,
                content_index,
                delta,
            )
            .await
    }
    async fn finish_event_stream(&mut self) -> Result<()> {
        self.inner.finish_event_stream().await
    }
    async fn finish_delivered_compaction_stream(&mut self) {
        self.inner.finish_delivered_compaction_stream().await;
    }
    async fn proxy_response_with_probe(
        &mut self,
        response: reqwest::Response,
        probe: Option<&RouteRequestLogProbe>,
    ) -> Result<()> {
        self.status = Some(response.status().as_u16());
        self.inner.proxy_response_with_probe(response, probe).await
    }
    async fn try_proxy_upstream_websocket_with_probe(
        &mut self,
        route: &RouteTarget,
        headers: &HeaderMap,
        body: &mut Value,
        discard: bool,
        probe: Option<&RouteRequestLogProbe>,
    ) -> Result<UpstreamWebSocketAttempt> {
        self.inner
            .try_proxy_upstream_websocket_with_probe(route, headers, body, discard, probe)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_compression_is_limited_to_supported_official_endpoints() {
        let original = Bytes::from(format!("{{\"input\":\"{}\"}}", "history ".repeat(4096)));
        for path in ["responses", "responses/compact"] {
            let mut headers = HeaderMap::new();
            headers.insert(
                reqwest::header::CONTENT_LENGTH,
                HeaderValue::from_str(&original.len().to_string()).unwrap(),
            );
            let encoded = encode_http_request_body(
                &format!("https://chatgpt.com/backend-api/codex/{path}"),
                &mut headers,
                original.clone(),
            );
            assert_eq!(headers[CONTENT_ENCODING], "zstd");
            assert!(!headers.contains_key(reqwest::header::CONTENT_LENGTH));
            assert!(encoded.len() < original.len() / 10);
            assert_eq!(
                zstd::stream::decode_all(Cursor::new(encoded)).unwrap(),
                original
            );
        }
        for url in [
            "https://relay.example/v1/responses",
            "https://api.openai.com/v1/responses",
            "https://chatgpt.com.example/backend-api/codex/responses",
            "http://chatgpt.com/backend-api/codex/responses",
            "https://chatgpt.com/backend-api/codex/images/generations",
        ] {
            let mut headers = HeaderMap::new();
            assert_eq!(
                encode_http_request_body(url, &mut headers, original.clone()),
                original
            );
            assert!(!headers.contains_key(CONTENT_ENCODING));
        }
        let url = "https://chatgpt.com/backend-api/codex/responses";
        let mut headers = HeaderMap::new();
        let small = Bytes::from_static(b"{}");
        assert_eq!(
            encode_http_request_body(url, &mut headers, small.clone()),
            small
        );
        assert!(!headers.contains_key(CONTENT_ENCODING));
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        assert_eq!(
            encode_http_request_body(url, &mut headers, original.clone()),
            original
        );
        assert_eq!(headers[CONTENT_ENCODING], "gzip");

        headers.clear();
        let mut seed = 1_u32;
        let random = Bytes::from((0..4096).map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        }).collect::<Vec<_>>());
        assert_eq!(encode_http_request_body(url, &mut headers, random.clone()), random);
        assert!(!headers.contains_key(CONTENT_ENCODING));
    }

    #[tokio::test]
    async fn compressed_request_upload_keeps_content_and_releases_admission() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let original = Bytes::from(format!("{{\"input\":\"{}\"}}", "history ".repeat(4096)));
        let expected = original.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await.unwrap();
            assert_eq!(incoming_header(&request, "content-encoding"), Some("zstd"));
            assert!(request.body.len() < expected.len() / 10);
            assert_eq!(zstd::stream::decode_all(Cursor::new(request.body)).unwrap(), expected);
            write_json_response(&mut socket, 200, &json!({"ok":true})).await.unwrap();
        });
        let mut headers = HeaderMap::new();
        let encoded = encode_http_request_body(
            "https://chatgpt.com/backend-api/codex/responses", &mut headers, original,
        );
        let mut uploaded = 0;
        let response = send_for_response_headers(
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(format!("http://{address}/responses"))
                .headers(headers),
            encoded,
            Duration::from_secs(5),
            Arc::default(),
            || uploaded += 1,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(uploaded, 1);
        server.await.unwrap();
    }

    #[test]
    fn lifecycle_email_comes_only_from_official_route_metadata() {
        let (config, _, model) =
            super::super::tests::router_config("https://example.com/v1".into());
        let snapshot = RouterSnapshot::from_config(&config);
        let mut route = snapshot
            .target_for_model(&model)
            .unwrap()
            .route
            .as_ref()
            .clone();
        route.official_auth = Some(OfficialRouteAuth {
            account_id: "local-account".into(),
            email: Some("member@example.com".into()),
            path: PathBuf::from("/unused/auth.json"),
            record_path: PathBuf::from("/unused/local-account.json"),
            siwc_path: None,
            accepts_incoming_authorization: false,
        });
        // 非官方线路即使意外携带账号元数据，也不能将邮箱交给插件。
        assert!(official_account_email(&route).is_none());
        route.official_account = true;
        assert_eq!(official_account_email(&route), Some("member@example.com"));
        route.official_auth.as_mut().unwrap().email = None;
        assert_eq!(json!(official_account_email(&route)), Value::Null);
        route.official_auth = None;
        assert_eq!(json!(official_account_email(&route)), Value::Null);
    }

    #[tokio::test]
    async fn upload_signal_arrives_only_after_the_body_is_consumed() {
        let payload = vec![7_u8; 40_000];
        let (mut body, mut uploaded) =
            signaled_request_body(Bytes::from(payload.clone()), Arc::default());
        assert_eq!(
            HttpBody::size_hint(&body).exact(),
            Some(payload.len() as u64)
        );
        let waker = futures_util::task::noop_waker();
        let mut context = std::task::Context::from_waker(&waker);
        let mut seen = 0_usize;
        loop {
            match Pin::new(&mut body).poll_frame(&mut context) {
                Poll::Ready(Some(Ok(frame))) => {
                    seen += frame.into_data().unwrap().len();
                    assert!(
                        uploaded.try_recv().is_err(),
                        "upload signal must wait until every chunk is taken"
                    );
                }
                Poll::Ready(Some(Err(error))) => panic!("{error}"),
                Poll::Ready(None) => break,
                Poll::Pending => panic!("in-memory body should be ready"),
            }
        }
        assert_eq!(seen, payload.len());
        uploaded.try_recv().unwrap();

        let (_empty, mut empty_uploaded) = signaled_request_body(Bytes::new(), Arc::default());
        empty_uploaded.try_recv().unwrap();

        // 大于写缓冲的正文要拆成至少一块满缓冲的帧，最后一块也不得小于缓冲，
        // 否则连接会在尾部尚未写出时结束正文。
        let large = vec![9_u8; HYPER_H1_WRITE_BUFFER_BYTES * 2 + 10];
        let (mut body, mut uploaded) = signaled_request_body(Bytes::from(large), Arc::default());
        let waker = futures_util::task::noop_waker();
        let mut context = std::task::Context::from_waker(&waker);
        let Poll::Ready(Some(Ok(frame))) = Pin::new(&mut body).poll_frame(&mut context) else {
            panic!("expected the first full-buffer chunk");
        };
        assert_eq!(
            frame.into_data().unwrap().len(),
            HYPER_H1_WRITE_BUFFER_BYTES
        );
        assert!(uploaded.try_recv().is_err());
        let Poll::Ready(Some(Ok(frame))) = Pin::new(&mut body).poll_frame(&mut context) else {
            panic!("expected the trailing chunk to stay above the write buffer");
        };
        assert_eq!(
            frame.into_data().unwrap().len(),
            HYPER_H1_WRITE_BUFFER_BYTES + 10
        );
        assert!(!HttpBody::is_end_stream(&body));
        assert!(uploaded.try_recv().is_err());
        assert!(matches!(
            Pin::new(&mut body).poll_frame(&mut context),
            Poll::Ready(None)
        ));
        assert!(HttpBody::is_end_stream(&body));
        uploaded.try_recv().unwrap();
    }

    #[tokio::test]
    async fn exact_length_body_drop_signals_only_a_fully_consumed_upload() {
        for consume in [false, true] {
            let (mut body, mut uploaded) =
                signaled_request_body(Bytes::from_static(b"hello"), Arc::default());
            if consume {
                let waker = futures_util::task::noop_waker();
                let mut context = std::task::Context::from_waker(&waker);
                assert!(matches!(
                    Pin::new(&mut body).poll_frame(&mut context),
                    Poll::Ready(Some(Ok(_)))
                ));
                assert!(uploaded.try_recv().is_err());
            }
            drop(body);
            assert_eq!(uploaded.await.is_ok(), consume);
        }
        let (mut body, uploaded) = signaled_request_body(
            Bytes::from(vec![0; HYPER_H1_WRITE_BUFFER_BYTES * 2 + 10]),
            Arc::default(),
        );
        let waker = futures_util::task::noop_waker();
        let mut context = std::task::Context::from_waker(&waker);
        assert!(matches!(
            Pin::new(&mut body).poll_frame(&mut context),
            Poll::Ready(Some(Ok(_)))
        ));
        drop(body);
        assert!(
            uploaded.await.is_err(),
            "partial uploads must not signal success"
        );
    }

    #[test]
    fn replayed_history_keeps_a_first_token_budget_after_the_buffered_upload() {
        let small = response_header_timeout(32 * 1024, UPSTREAM_RESPONSE_HEADER_TIMEOUT);
        assert_eq!(small, UPSTREAM_RESPONSE_HEADER_TIMEOUT);

        let replayed = 8 * 1024 * 1024;
        let extended = response_header_timeout(replayed, UPSTREAM_RESPONSE_HEADER_TIMEOUT);
        assert_eq!(
            extended,
            UPSTREAM_RESPONSE_HEADER_TIMEOUT
                + Duration::from_secs((replayed as u64) / BUFFERED_UPLOAD_BYTES_PER_SEC)
        );
        assert!(extended < UPSTREAM_NON_STREAM_RESPONSE_HEADER_TIMEOUT);

        let huge = response_header_timeout(usize::MAX, UPSTREAM_RESPONSE_HEADER_TIMEOUT);
        assert_eq!(huge, UPSTREAM_RESPONSE_TIMEOUT);
    }

    #[tokio::test]
    async fn connect_retry_preserves_body_until_upstream_recovers() {
        let reserved = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let budget = Arc::new(Semaphore::new(1));
        let server_budget = Arc::clone(&budget);
        let mut permit = Some(budget.clone().try_acquire_owned().unwrap());
        let server = tokio::spawn(async move {
            // 首次连接必然失败，重连之前的等待仍持有请求内存名额。
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert_eq!(server_budget.available_permits(), 0);
            let listener = TcpListener::bind(address).await.unwrap();
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await.unwrap();
            assert_eq!(request.body, b"{\"input\":\"preserved\"}");
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(200), listener.accept())
                    .await
                    .is_err()
            );
        });
        let response = send_for_response_headers(
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(format!("http://{address}/")),
            Bytes::from_static(b"{\"input\":\"preserved\"}"),
            Duration::from_secs(5),
            Arc::default(),
            || {
                permit.take();
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        assert_eq!(budget.available_permits(), 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_retry_never_replays_http_errors_or_partial_responses() {
        for status in [401, 502, 200] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await.unwrap();
                assert_eq!(request.body, b"hello");
                socket.write_all(format!("HTTP/1.1 {status} Test\r\ncontent-length: 100\r\nconnection: close\r\n\r\npartial").as_bytes()).await.unwrap();
                drop(socket);
                assert!(
                    tokio::time::timeout(Duration::from_millis(200), listener.accept())
                        .await
                        .is_err()
                );
            });
            let response = send_for_response_headers(
                reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .unwrap()
                    .post(format!("http://{address}/")),
                Bytes::from_static(b"hello"),
                Duration::from_secs(5),
                Arc::default(),
                || {},
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(response.status().as_u16(), status);
            assert!(response.bytes().await.is_err());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn upload_releases_admission_before_response_headers() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (body_read, body_read_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await.unwrap();
            body_read.send(request.body.len()).unwrap();
            release_rx.await.unwrap();
            let body = b"ok";
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(body).await.unwrap();
        });
        let budget = Arc::new(Semaphore::new(1));
        let permit = budget.clone().try_acquire_owned().unwrap();
        let mut permit = Some(permit);
        let client = reqwest::Client::new();
        let send = send_for_response_headers(
            client.post(format!("http://{address}/")),
            Bytes::from_static(b"{\"input\":\"hello\"}"),
            Duration::from_secs(5),
            Arc::default(),
            || retain_compact_request_budget(&mut permit, 0),
        );
        tokio::pin!(send);
        let uploaded = tokio::time::timeout(Duration::from_secs(2), async {
            body_read_rx.await.unwrap();
            loop {
                if budget.available_permits() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        tokio::select! {
            result = &mut send => panic!("headers arrived before the body was released: {result:?}"),
            result = uploaded => result.expect("admission should be free while headers are still pending"),
        }
        release.send(()).unwrap();
        let response = tokio::time::timeout(Duration::from_secs(2), send)
            .await
            .expect("response headers")
            .expect("transport")
            .expect("upstream");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        server.await.unwrap();
    }
}
