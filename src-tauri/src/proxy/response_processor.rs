//! 响应处理器模块
//!
//! 统一处理流式和非流式 API 响应

use super::{
    content_encoding::{
        decompress_body_with_limit, decompress_stream, get_content_encoding,
        is_supported_content_encoding, DecompressError,
    },
    forwarder::ActiveConnectionGuard,
    handler_config::{StreamUsageEventFilter, UsageParserConfig},
    handler_context::{RequestContext, StreamingTimeoutConfig},
    hyper_client::{ProxyResponse, MAX_RESPONSE_BODY_BYTES},
    providers::transform_codex_responses_modelhub,
    server::ProxyState,
    sse::{strip_sse_field, take_sse_block},
    usage::parser::TokenUsage,
    ProxyError,
};
use crate::database::PRICING_SOURCE_REQUEST;
use axum::http::{header::HeaderMap, HeaderName};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use serde_json::Value;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Mutex;

// ============================================================================
// 响应头处理
// ============================================================================

/// RFC 2616 / RFC 7230 中定义的不应被代理继续转发的响应头。
const HOP_BY_HOP_RESPONSE_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

/// 移除响应侧 hop-by-hop 头，以及 `Connection` 中点名的扩展头。
pub(crate) fn strip_hop_by_hop_response_headers(headers: &mut HeaderMap) {
    let connection_listed_headers: Vec<HeaderName> = headers
        .get_all(axum::http::header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .filter_map(|name| HeaderName::from_bytes(name.as_bytes()).ok())
        .collect();

    for name in HOP_BY_HOP_RESPONSE_HEADERS {
        headers.remove(*name);
    }

    for name in connection_listed_headers {
        headers.remove(name);
    }
}

/// 移除在重建响应体后会失真的实体头。
pub(crate) fn strip_entity_headers_for_rebuilt_body(headers: &mut HeaderMap) {
    headers.remove(axum::http::header::CONTENT_ENCODING);
    headers.remove(axum::http::header::CONTENT_LENGTH);
    headers.remove(axum::http::header::TRANSFER_ENCODING);
}

/// 读取响应体并在需要时解压，确保 headers 与返回 body 一致。
///
/// `body_timeout`: 整包超时。当非零时用 `tokio::time::timeout` 包住 `.bytes()` 调用，
/// 防止上游发完响应头后卡住 body 导致请求永远挂住。
/// 传入 `Duration::ZERO` 表示不启用超时（故障转移关闭时）。
pub(crate) async fn read_decoded_body(
    response: ProxyResponse,
    tag: &str,
    body_timeout: Duration,
) -> Result<(HeaderMap, http::StatusCode, Bytes), ProxyError> {
    let mut headers = response.headers().clone();
    let status = response.status();
    let bytes_future = response.bytes_with_limit(MAX_RESPONSE_BODY_BYTES);
    let raw_bytes = if body_timeout.is_zero() {
        bytes_future.await?
    } else {
        tokio::time::timeout(body_timeout, bytes_future)
            .await
            .map_err(|_| {
                ProxyError::Timeout(format!(
                    "响应体读取超时: {}s（上游发完响应头后 body 未到达）",
                    body_timeout.as_secs()
                ))
            })??
    };

    log::debug!(
        "[{tag}] 已接收上游响应体: status={}, bytes={}, headers={}",
        status.as_u16(),
        raw_bytes.len(),
        format_headers(&headers)
    );

    let mut body_bytes = raw_bytes.clone();
    let mut decoded = false;

    if let Some(encoding) = get_content_encoding(&headers) {
        log::debug!("[{tag}] 解压非流式响应: content-encoding={encoding}");
        match decompress_body_with_limit(&encoding, &raw_bytes, MAX_RESPONSE_BODY_BYTES) {
            Ok(Some(decompressed)) => {
                // 解码器在预算耗尽处即截停，此处必然 ≤ MAX_RESPONSE_BODY_BYTES
                body_bytes = Bytes::from(decompressed);
                decoded = true;
            }
            // 不支持的编码：原样透传且保留 content-encoding 头，
            // 让下游诊断/客户端知道这仍是压缩字节
            Ok(None) => {}
            Err(DecompressError::TooLarge { .. }) => {
                return Err(ProxyError::ResponseBodyTooLarge(MAX_RESPONSE_BODY_BYTES));
            }
            Err(DecompressError::Io(e)) => {
                log::warn!("[{tag}] 解压失败 ({encoding}): {e}，使用原始数据");
            }
        }
    }

    if decoded {
        strip_entity_headers_for_rebuilt_body(&mut headers);
    }

    Ok((headers, status, body_bytes))
}

// ============================================================================
// 公共接口
// ============================================================================

/// 检测响应是否为 SSE 流式响应
#[inline]
pub fn is_sse_response(response: &ProxyResponse) -> bool {
    response.is_sse()
}

type StreamBytes = Result<Bytes, std::io::Error>;
type ByteStream = std::pin::Pin<Box<dyn Stream<Item = StreamBytes> + Send>>;

fn prepare_streaming_response(
    response: ProxyResponse,
    normalize_modelhub_response: bool,
    tag: &'static str,
) -> (HeaderMap, ByteStream) {
    let mut response_headers = response.headers().clone();
    strip_hop_by_hop_response_headers(&mut response_headers);

    let mut stream: ByteStream = Box::pin(response.bytes_stream());
    let encoding = get_content_encoding(&response_headers);
    let supported_encoding = encoding
        .as_deref()
        .is_some_and(is_supported_content_encoding);
    if let Some(encoding) = encoding.as_deref() {
        if supported_encoding {
            log::debug!("[{tag}] 解压流式响应: content-encoding={encoding}");
            stream = decompress_stream(encoding, stream, MAX_RESPONSE_BODY_BYTES)
                .expect("supported content-encoding must produce a decoder");
        } else {
            log::warn!(
                "[{tag}] 流式响应含不支持的 content-encoding={encoding}，跳过 ModelHub 改写并原样透传"
            );
        }
    }

    let should_normalize_after_encoding =
        normalize_modelhub_response && (encoding.is_none() || supported_encoding);
    if should_normalize_after_encoding {
        stream = Box::pin(
            transform_codex_responses_modelhub::create_modelhub_responses_sse_stream(stream),
        );
    }
    if supported_encoding || (normalize_modelhub_response && encoding.is_none()) {
        strip_entity_headers_for_rebuilt_body(&mut response_headers);
    }

    (response_headers, stream)
}

/// 处理流式响应
pub async fn handle_streaming(
    response: ProxyResponse,
    ctx: &RequestContext,
    state: &ProxyState,
    parser_config: &UsageParserConfig,
    connection_guard: Option<ActiveConnectionGuard>,
) -> Response {
    let status = response.status();
    let normalize_modelhub_response =
        transform_codex_responses_modelhub::should_normalize_modelhub_response(ctx);
    log::debug!(
        "[{}] 已接收上游流式响应: status={}, headers={}",
        ctx.tag,
        status.as_u16(),
        format_headers(response.headers())
    );
    let (response_headers, stream) =
        prepare_streaming_response(response, normalize_modelhub_response, ctx.tag);

    let mut builder = axum::response::Response::builder().status(status);

    // 复制响应头
    for (key, value) in &response_headers {
        builder = builder.header(key, value);
    }

    // 创建使用量收集器；关闭 usage logging 时不要在流式热路径上解析每个 SSE event。
    let usage_collector = create_usage_collector(ctx, state, status.as_u16(), parser_config);
    let checkpoint_collector = create_modelhub_checkpoint_collector(ctx, state);

    // 获取流式超时配置
    let timeout_config = ctx.streaming_timeout_config();

    // 创建带日志和超时的透传流
    let logged_stream = create_logged_passthrough_stream(
        stream,
        ctx.tag,
        usage_collector,
        checkpoint_collector,
        timeout_config,
        connection_guard,
    );

    let body = axum::body::Body::from_stream(logged_stream);
    match builder.body(body) {
        Ok(resp) => resp,
        Err(e) => {
            log::error!("[{}] 构建流式响应失败: {e}", ctx.tag);
            ProxyError::Internal(format!("Failed to build streaming response: {e}")).into_response()
        }
    }
}

/// 处理非流式响应
pub async fn handle_non_streaming(
    response: ProxyResponse,
    ctx: &RequestContext,
    state: &ProxyState,
    parser_config: &UsageParserConfig,
    // guard 在函数 scope 内持有，整包响应读取完成后随函数返回一并 drop
    _connection_guard: Option<ActiveConnectionGuard>,
) -> Result<Response, ProxyError> {
    let normalize_modelhub_response =
        transform_codex_responses_modelhub::should_normalize_modelhub_response(ctx);
    // 整包超时：仅在故障转移开启且配置值非零时生效
    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            Duration::ZERO
        };
    let decoded = read_decoded_body(response, ctx.tag, body_timeout).await;
    let (mut response_headers, status, mut body_bytes) = match decoded {
        Ok(decoded) => decoded,
        Err(error) => {
            if let Some(pending) = ctx.modelhub_checkpoint.clone() {
                state.modelhub_context.release_without_update(pending).await;
            }
            return Err(error);
        }
    };
    strip_hop_by_hop_response_headers(&mut response_headers);

    if normalize_modelhub_response {
        if let Some(normalized) =
            transform_codex_responses_modelhub::normalize_modelhub_response_body(&body_bytes)
        {
            body_bytes = normalized;
            strip_entity_headers_for_rebuilt_body(&mut response_headers);
        }
    }

    log::debug!(
        "[{}] 上游响应体已接收: bytes={} (content omitted)",
        ctx.tag,
        body_bytes.len()
    );

    if let Some(pending) = ctx.modelhub_checkpoint.clone() {
        let parsed = serde_json::from_slice::<Value>(&body_bytes).ok();
        complete_modelhub_terminal_state(
            &state.modelhub_context,
            Some(pending),
            ctx.modelhub_compatibility_learning.clone(),
            parsed.as_ref(),
        )
        .await;
    } else if ctx.modelhub_compatibility_learning.is_some() {
        let parsed = serde_json::from_slice::<Value>(&body_bytes).ok();
        complete_modelhub_terminal_state(
            &state.modelhub_context,
            None,
            ctx.modelhub_compatibility_learning.clone(),
            parsed.as_ref(),
        )
        .await;
    }

    // 解析并记录使用量。关闭 usage logging 时直接跳过，避免非流式响应整包 JSON parse。
    if usage_logging_enabled(state) {
        if let Ok(json_value) = serde_json::from_slice::<Value>(&body_bytes) {
            // 解析使用量
            if let Some(usage) = (parser_config.response_parser)(&json_value) {
                // 归因优先级：usage 解析出的模型 → 响应 model 字段 → 映射后的出站
                // 模型（路由接管真值）→ 客户端请求模型。空字符串视为缺失。
                let model = usage
                    .model
                    .clone()
                    .filter(|m| !m.is_empty())
                    .or_else(|| {
                        json_value
                            .get("model")
                            .and_then(|m| m.as_str())
                            .filter(|m| !m.is_empty())
                            .map(str::to_string)
                    })
                    .or_else(|| ctx.outbound_model.clone())
                    .unwrap_or_else(|| ctx.request_model.clone());

                spawn_log_usage(
                    state,
                    ctx,
                    usage,
                    &model,
                    &ctx.request_model,
                    status.as_u16(),
                    false,
                );
            } else {
                let model = json_value
                    .get("model")
                    .and_then(|m| m.as_str())
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .or_else(|| ctx.outbound_model.clone())
                    .unwrap_or_else(|| ctx.request_model.clone());
                spawn_log_usage(
                    state,
                    ctx,
                    TokenUsage::default(),
                    &model,
                    &ctx.request_model,
                    status.as_u16(),
                    false,
                );
                log::debug!(
                    "[{}] 未能解析 usage 信息，跳过记录",
                    parser_config.app_type_str
                );
            }
        } else {
            log::debug!(
                "[{}] <<< 响应 (非 JSON): {} bytes",
                ctx.tag,
                body_bytes.len()
            );
            spawn_log_usage(
                state,
                ctx,
                TokenUsage::default(),
                ctx.outbound_model.as_deref().unwrap_or(&ctx.request_model),
                &ctx.request_model,
                status.as_u16(),
                false,
            );
        }
    } else {
        log::debug!("[{}] usage logging 已关闭，跳过非流式 usage 解析", ctx.tag);
    }

    // 构建响应
    let mut builder = axum::response::Response::builder().status(status);
    for (key, value) in response_headers.iter() {
        builder = builder.header(key, value);
    }

    let body = axum::body::Body::from(body_bytes);
    builder.body(body).map_err(|e| {
        log::error!("[{}] 构建响应失败: {e}", ctx.tag);
        ProxyError::Internal(format!("Failed to build response: {e}"))
    })
}

/// 通用响应处理入口
///
/// 根据响应类型自动选择流式或非流式处理
pub async fn process_response(
    response: ProxyResponse,
    ctx: &RequestContext,
    state: &ProxyState,
    parser_config: &UsageParserConfig,
    connection_guard: Option<ActiveConnectionGuard>,
) -> Result<Response, ProxyError> {
    if is_sse_response(&response) {
        Ok(handle_streaming(response, ctx, state, parser_config, connection_guard).await)
    } else {
        handle_non_streaming(response, ctx, state, parser_config, connection_guard).await
    }
}

// ============================================================================
// SSE 使用量收集器
// ============================================================================

type UsageCallbackWithTiming = Arc<dyn Fn(Vec<Value>, Option<u64>) + Send + Sync + 'static>;

fn create_modelhub_checkpoint_collector(
    ctx: &RequestContext,
    state: &ProxyState,
) -> Option<SseUsageCollector> {
    create_modelhub_terminal_collector(
        ctx.start_time,
        state.modelhub_context.clone(),
        ctx.modelhub_checkpoint.clone(),
        ctx.modelhub_compatibility_learning.clone(),
    )
}

async fn complete_modelhub_terminal_state(
    store: &Arc<super::modelhub_context::ModelhubContextStore>,
    pending_checkpoint: Option<super::modelhub_context::PendingCheckpoint>,
    pending_learning: Option<super::forwarder::PendingModelhubCompatibilityLearning>,
    terminal: Option<&Value>,
) {
    if let Some(pending) = pending_checkpoint {
        store.complete(pending, terminal).await;
    }
    if let Some(pending) = pending_learning {
        pending.complete(terminal).await;
    }
}

fn create_modelhub_terminal_collector(
    start_time: std::time::Instant,
    store: Arc<super::modelhub_context::ModelhubContextStore>,
    pending_checkpoint: Option<super::modelhub_context::PendingCheckpoint>,
    pending_learning: Option<super::forwarder::PendingModelhubCompatibilityLearning>,
) -> Option<SseUsageCollector> {
    if pending_checkpoint.is_none() && pending_learning.is_none() {
        return None;
    }
    Some(SseUsageCollector::new(
        start_time,
        Some(|data| {
            [
                "\"response.completed\"",
                "\"response.failed\"",
                "\"response.cancelled\"",
                "\"response.incomplete\"",
            ]
            .iter()
            .any(|terminal| data.contains(terminal))
        }),
        move |events, _| {
            let terminal = events
                .iter()
                .rev()
                .find(|event| {
                    matches!(
                        event.get("type").and_then(Value::as_str),
                        Some(
                            "response.completed"
                                | "response.failed"
                                | "response.cancelled"
                                | "response.incomplete"
                        )
                    )
                })
                .cloned();
            let store = store.clone();
            let pending_checkpoint = pending_checkpoint.clone();
            let pending_learning = pending_learning.clone();
            tokio::spawn(async move {
                complete_modelhub_terminal_state(
                    &store,
                    pending_checkpoint,
                    pending_learning,
                    terminal.as_ref(),
                )
                .await;
            });
        },
    ))
}

/// SSE 使用量收集器
#[derive(Clone)]
pub struct SseUsageCollector {
    inner: Arc<SseUsageCollectorInner>,
}

struct SseUsageCollectorInner {
    events: Mutex<Vec<Value>>,
    first_event_time: Mutex<Option<std::time::Instant>>,
    first_event_set: AtomicBool,
    start_time: std::time::Instant,
    on_complete: UsageCallbackWithTiming,
    should_collect: Option<StreamUsageEventFilter>,
    finished: AtomicBool,
}

impl SseUsageCollector {
    /// 创建使用量收集器；`should_collect` 用来在 hot path 跳过与 usage 无关的事件。
    pub fn new(
        start_time: std::time::Instant,
        should_collect: Option<StreamUsageEventFilter>,
        callback: impl Fn(Vec<Value>, Option<u64>) + Send + Sync + 'static,
    ) -> Self {
        let on_complete: UsageCallbackWithTiming = Arc::new(callback);
        Self {
            inner: Arc::new(SseUsageCollectorInner {
                events: Mutex::new(Vec::new()),
                first_event_time: Mutex::new(None),
                first_event_set: AtomicBool::new(false),
                start_time,
                on_complete,
                should_collect,
                finished: AtomicBool::new(false),
            }),
        }
    }

    pub fn should_collect(&self, data: &str) -> bool {
        self.inner
            .should_collect
            .map(|filter| filter(data))
            .unwrap_or(true)
    }

    /// 标记首个被收集的 SSE 事件时间，沿用 `first_token_ms` 的既有近似语义。
    async fn mark_first_collected_event_time(&self) {
        if self.inner.first_event_set.load(Ordering::Acquire) {
            return;
        }
        let mut first_time = self.inner.first_event_time.lock().await;
        if first_time.is_none() {
            *first_time = Some(std::time::Instant::now());
            self.inner.first_event_set.store(true, Ordering::Release);
        }
    }

    /// 推送 SSE 事件
    pub async fn push(&self, event: Value) {
        self.mark_first_collected_event_time().await;
        let mut events = self.inner.events.lock().await;
        events.push(event);
    }

    /// 完成收集并触发回调
    pub async fn finish(&self) {
        if self.inner.finished.swap(true, Ordering::SeqCst) {
            return;
        }

        let events = {
            let mut guard = self.inner.events.lock().await;
            std::mem::take(&mut *guard)
        };

        let first_token_ms = {
            let first_time = self.inner.first_event_time.lock().await;
            first_time.map(|t| (t - self.inner.start_time).as_millis() as u64)
        };

        (self.inner.on_complete)(events, first_token_ms);
    }

    /// Stop collecting without invoking the completion callback. Terminal
    /// state must not be committed when the upstream stream errors, times out,
    /// or the downstream consumer drops it before a normal end.
    pub async fn cancel(&self) {
        if self.inner.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.events.lock().await.clear();
    }
}

struct SseUsageFinishGuard {
    collector: Option<SseUsageCollector>,
}

impl SseUsageFinishGuard {
    fn new(collector: SseUsageCollector) -> Self {
        Self {
            collector: Some(collector),
        }
    }

    fn disarm(&mut self) {
        self.collector = None;
    }
}

impl Drop for SseUsageFinishGuard {
    fn drop(&mut self) {
        if let Some(collector) = self.collector.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    collector.finish().await;
                });
            } else {
                log::warn!("SSE 用量收尾保护触发时 Tokio runtime 不可用，跳过异步 finish");
            }
        }
    }
}

struct SseTerminalFinishGuard {
    collector: Option<SseUsageCollector>,
}

impl SseTerminalFinishGuard {
    fn new(collector: SseUsageCollector) -> Self {
        Self {
            collector: Some(collector),
        }
    }

    fn disarm(&mut self) {
        self.collector = None;
    }
}

impl Drop for SseTerminalFinishGuard {
    fn drop(&mut self) {
        if let Some(collector) = self.collector.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    collector.cancel().await;
                });
            } else {
                log::warn!("SSE 终态收尾保护触发时 Tokio runtime 不可用，跳过异步 cancel");
            }
        }
    }
}

// ============================================================================
// 内部辅助函数
// ============================================================================

/// 创建使用量收集器
pub(crate) fn create_usage_collector(
    ctx: &RequestContext,
    state: &ProxyState,
    status_code: u16,
    parser_config: &UsageParserConfig,
) -> Option<SseUsageCollector> {
    let logging_enabled = state
        .config
        .try_read()
        .map(|c| c.enable_logging)
        .unwrap_or(true);
    if !logging_enabled {
        return None;
    }

    let state = state.clone();
    let provider_id = ctx.provider.id.clone();
    let request_model = ctx.request_model.clone();
    // 流式事件缺失模型名时的归因兜底：映射后的出站模型（路由接管真值）优先，
    // 其次才是客户端请求别名
    let fallback_model = ctx
        .outbound_model
        .clone()
        .unwrap_or_else(|| ctx.request_model.clone());
    // 用 ctx 的 app_type 而不是 parser_config 的：Claude Desktop 流式透传复用
    // CLAUDE_PARSER_CONFIG（app_type_str="claude"），按 parser_config 记账会把
    // claude-desktop 的行错记到 claude 名下，导致供应商计价覆盖解析不到。
    let app_type_str = ctx.app_type_str;
    let tag = ctx.tag;
    let start_time = ctx.start_time;
    let stream_parser = parser_config.stream_parser;
    let model_extractor = parser_config.model_extractor;
    let session_id = ctx.session_id.clone();

    Some(SseUsageCollector::new(
        start_time,
        parser_config.stream_event_filter,
        move |events, first_token_ms| {
            if let Some(usage) = stream_parser(&events) {
                let model = model_extractor(&events, &fallback_model);
                let latency_ms = start_time.elapsed().as_millis() as u64;

                let state = state.clone();
                let provider_id = provider_id.clone();
                let session_id = session_id.clone();
                let request_model = request_model.clone();
                let outbound_model = fallback_model.clone();

                tokio::spawn(async move {
                    log_usage_internal(
                        &state,
                        &provider_id,
                        app_type_str,
                        &model,
                        &request_model,
                        &outbound_model,
                        usage,
                        latency_ms,
                        first_token_ms,
                        true, // is_streaming
                        status_code,
                        Some(session_id),
                    )
                    .await;
                });
            } else {
                let model = model_extractor(&events, &fallback_model);
                let latency_ms = start_time.elapsed().as_millis() as u64;
                let state = state.clone();
                let provider_id = provider_id.clone();
                let session_id = session_id.clone();
                let request_model = request_model.clone();
                let outbound_model = fallback_model.clone();

                tokio::spawn(async move {
                    log_usage_internal(
                        &state,
                        &provider_id,
                        app_type_str,
                        &model,
                        &request_model,
                        &outbound_model,
                        TokenUsage::default(),
                        latency_ms,
                        first_token_ms,
                        true, // is_streaming
                        status_code,
                        Some(session_id),
                    )
                    .await;
                });
                log::debug!("[{tag}] 流式响应缺少 usage 统计，跳过消费记录");
            }
        },
    ))
}

/// 异步记录使用量
fn spawn_log_usage(
    state: &ProxyState,
    ctx: &RequestContext,
    usage: TokenUsage,
    model: &str,
    request_model: &str,
    status_code: u16,
    is_streaming: bool,
) {
    // Check enable_logging before spawning the log task
    if let Ok(config) = state.config.try_read() {
        if !config.enable_logging {
            return;
        }
    }

    let state = state.clone();
    let provider_id = ctx.provider.id.clone();
    let app_type_str = ctx.app_type_str.to_string();
    let model = model.to_string();
    let request_model = request_model.to_string();
    // 「按请求计价」模式的锚点：映射后的出站模型，无映射时等于 request_model
    let outbound_model = ctx
        .outbound_model
        .clone()
        .unwrap_or_else(|| ctx.request_model.clone());
    let latency_ms = ctx.latency_ms();
    let session_id = ctx.session_id.clone();

    tokio::spawn(async move {
        log_usage_internal(
            &state,
            &provider_id,
            &app_type_str,
            &model,
            &request_model,
            &outbound_model,
            usage,
            latency_ms,
            None,
            is_streaming,
            status_code,
            Some(session_id),
        )
        .await;
    });
}

pub(crate) fn usage_logging_enabled(state: &ProxyState) -> bool {
    state
        .config
        .try_read()
        .map(|config| config.enable_logging)
        .unwrap_or(true)
}

/// 内部使用量记录函数
///
/// `outbound_model` 是「按请求计价」模式的锚点：实际发往上游的模型
/// （路由接管映射后的真值，无映射时等于 request_model）。该模式的语义是
/// 「按代理发出的请求计价、不信任上游回显」，接管场景下发出的请求模型是
/// 映射后的 Y 而非客户端别名 X，按 X 计价会用错定价表行。
#[allow(clippy::too_many_arguments)]
async fn log_usage_internal(
    state: &ProxyState,
    provider_id: &str,
    app_type: &str,
    model: &str,
    request_model: &str,
    outbound_model: &str,
    usage: TokenUsage,
    latency_ms: u64,
    first_token_ms: Option<u64>,
    is_streaming: bool,
    status_code: u16,
    session_id: Option<String>,
) {
    use super::usage::logger::UsageLogger;

    let logger = UsageLogger::new(&state.db);
    let (multiplier, pricing_model_source) =
        logger.resolve_pricing_config(provider_id, app_type).await;
    let pricing_model = if pricing_model_source == PRICING_SOURCE_REQUEST {
        outbound_model
    } else {
        model
    };

    let dedup_scope = super::usage::parser::dedup_scope_for_app(app_type, provider_id);
    let request_id = usage.dedup_request_id(dedup_scope);

    log::debug!(
        "[{app_type}] 记录请求日志: id={request_id}, provider={provider_id}, model={model}, streaming={is_streaming}, status={status_code}, latency_ms={latency_ms}, first_token_ms={first_token_ms:?}, session={}, input={}, output={}, cache_read={}, cache_creation={}",
        session_id.as_deref().unwrap_or("none"),
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_tokens,
        usage.cache_creation_tokens
    );

    if let Err(e) = logger.log_with_calculation(
        request_id,
        provider_id.to_string(),
        app_type.to_string(),
        model.to_string(),
        request_model.to_string(),
        pricing_model.to_string(),
        usage,
        multiplier,
        latency_ms,
        first_token_ms,
        status_code,
        session_id,
        None, // provider_type
        is_streaming,
    ) {
        log::warn!("[USG-001] 记录使用量失败: {e}");
    }
}

/// 创建带日志记录和超时控制的透传流
pub fn create_logged_passthrough_stream(
    stream: impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    tag: &'static str,
    usage_collector: Option<SseUsageCollector>,
    checkpoint_collector: Option<SseUsageCollector>,
    timeout_config: StreamingTimeoutConfig,
    connection_guard: Option<ActiveConnectionGuard>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    async_stream::stream! {
        let _conn_guard = connection_guard;
        let mut buffer = String::new();
        let mut utf8_remainder: Vec<u8> = Vec::new();
        let mut collector = usage_collector;
        let mut checkpoint_collector = checkpoint_collector;
        let mut finish_guard = collector.clone().map(SseUsageFinishGuard::new);
        let mut checkpoint_finish_guard = checkpoint_collector
            .clone()
            .map(SseTerminalFinishGuard::new);
        let mut stream_completed_normally = false;
        let inspect_sse_events =
            collector.is_some()
                || checkpoint_collector.is_some()
                || timeout_config.progress_timeout > 0
                || log::log_enabled!(log::Level::Debug);
        let mut is_first_chunk = true;
        let started_at = tokio::time::Instant::now();
        let mut last_progress_at = started_at;

        // 超时配置
        let first_byte_timeout = if timeout_config.first_byte_timeout > 0 {
            Some(Duration::from_secs(timeout_config.first_byte_timeout))
        } else {
            None
        };
        let idle_timeout = if timeout_config.idle_timeout > 0 {
            Some(Duration::from_secs(timeout_config.idle_timeout))
        } else {
            None
        };
        let total_timeout = if timeout_config.total_timeout > 0 {
            Some(Duration::from_secs(timeout_config.total_timeout))
        } else {
            None
        };
        let progress_timeout = if timeout_config.progress_timeout > 0 {
            Some(Duration::from_secs(timeout_config.progress_timeout))
        } else {
            None
        };

        tokio::pin!(stream);

        loop {
            // 选择超时时间：首字节超时或静默期超时
            let byte_timeout = if is_first_chunk {
                first_byte_timeout
            } else {
                idle_timeout
            };

            let now = tokio::time::Instant::now();
            let mut deadlines = Vec::with_capacity(3);
            if let Some(duration) = byte_timeout {
                deadlines.push((
                    duration,
                    if is_first_chunk { "首字节" } else { "静默期" },
                    duration,
                ));
            }
            if let Some(duration) = total_timeout {
                deadlines.push((
                    duration.saturating_sub(now.duration_since(started_at)),
                    "总时长",
                    duration,
                ));
            }
            if let Some(duration) = progress_timeout {
                deadlines.push((
                    duration.saturating_sub(now.duration_since(last_progress_at)),
                    "有效进展",
                    duration,
                ));
            }
            let selected_timeout = deadlines
                .into_iter()
                .min_by_key(|(remaining, _, _)| *remaining);

            let chunk_result = match selected_timeout {
                Some((remaining, timeout_type, configured)) if remaining.is_zero() => {
                    log::error!("[{tag}] 流式响应{timeout_type}超时 ({}秒)", configured.as_secs());
                    yield Err(std::io::Error::other(format!(
                        "流式响应{timeout_type}超时 ({}秒)",
                        configured.as_secs()
                    )));
                    break;
                }
                Some((remaining, timeout_type, configured)) => {
                    match tokio::time::timeout(remaining, stream.next()).await {
                        Ok(Some(chunk)) => Some(chunk),
                        Ok(None) => None, // 流结束
                        Err(_) => {
                            log::error!("[{tag}] 流式响应{}超时 ({}秒)", timeout_type, configured.as_secs());
                            yield Err(std::io::Error::other(format!(
                                "流式响应{timeout_type}超时 ({}秒)",
                                configured.as_secs()
                            )));
                            break;
                        }
                    }
                }
                None => stream.next().await, // 无超时限制
            };

            match chunk_result {
                Some(Ok(bytes)) => {
                    if is_first_chunk {
                        log::debug!(
                            "[{tag}] 已接收上游流式首包: bytes={}",
                            bytes.len()
                        );
                    }
                    is_first_chunk = false;
                    if inspect_sse_events {
                        crate::proxy::sse::append_utf8_safe(&mut buffer, &mut utf8_remainder, &bytes);

                        // 尝试解析并记录完整的 SSE 事件
                        while let Some(event_text) = take_sse_block(&mut buffer) {
                            if !event_text.trim().is_empty() {
                                if progress_timeout.is_some() && is_useful_sse_progress(&event_text) {
                                    last_progress_at = tokio::time::Instant::now();
                                }
                                // 提取 data 部分；只有 usage collector 存在时才解析 JSON。
                                for line in event_text.lines() {
                                    if let Some(data) = strip_sse_field(line, "data") {
                                        if data.trim() != "[DONE]" {
                                            let collected = match &collector {
                                                Some(c) if c.should_collect(data) => {
                                                    match serde_json::from_str::<Value>(data) {
                                                        Ok(json_value) => {
                                                            c.push(json_value).await;
                                                            true
                                                        }
                                                        Err(_) => false,
                                                    }
                                                }
                                                _ => false,
                                            };
                                            if let Some(c) = &checkpoint_collector {
                                                if c.should_collect(data) {
                                                    if let Ok(value) = serde_json::from_str::<Value>(data) {
                                                        c.push(value).await;
                                                    }
                                                }
                                            }
                                            log::trace!(
                                                "[{tag}] <<< SSE data: bytes={}, usage_collected={collected} (content omitted)",
                                                data.len()
                                            );
                                        } else {
                                            log::debug!("[{tag}] <<< SSE: [DONE]");
                                        }
                                    }
                                }
                            }
                        }
                    }

                    yield Ok(bytes);
                }
                Some(Err(e)) => {
                    log::error!("[{tag}] 流错误: {e}");
                    yield Err(std::io::Error::other(e.to_string()));
                    break;
                }
                None => {
                    // 流正常结束
                    stream_completed_normally = true;
                    break;
                }
            }
        }

        if let Some(c) = collector.take() {
            c.finish().await;
        }
        if let Some(guard) = &mut finish_guard {
            guard.disarm();
        }
        if let Some(c) = checkpoint_collector.take() {
            if stream_completed_normally {
                c.finish().await;
            } else {
                c.cancel().await;
            }
        }
        if let Some(guard) = &mut checkpoint_finish_guard {
            guard.disarm();
        }
    }
}

fn is_useful_sse_progress(event_text: &str) -> bool {
    let mut event_name = None::<String>;
    for line in event_text.lines() {
        if let Some(value) = strip_sse_field(line, "event") {
            event_name = Some(value.trim().to_string());
        }
        let Some(data) = strip_sse_field(line, "data") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            return true;
        }
        if let Ok(value) = serde_json::from_str::<Value>(data) {
            if let Some(kind) = value.get("type").and_then(Value::as_str) {
                event_name = Some(kind.to_string());
            }
        }
    }

    let Some(event_name) = event_name else {
        return false;
    };
    if matches!(
        event_name.as_str(),
        "response.created" | "response.in_progress" | "response.queued" | "ping" | "heartbeat"
    ) {
        return false;
    }
    event_name == "error"
        || event_name.contains("output")
        || event_name.contains("reasoning")
        || event_name.contains("function_call")
        || event_name.contains("custom_tool")
        || event_name.contains("tool_call")
        || matches!(
            event_name.as_str(),
            "response.completed" | "response.failed" | "response.incomplete" | "response.cancelled"
        )
}

fn is_safe_diagnostic_header(name: &str) -> bool {
    matches!(
        name,
        "content-type"
            | "content-encoding"
            | "content-length"
            | "retry-after"
            | "cf-ray"
            | "x-request-id"
            | "request-id"
            | "x-correlation-id"
    ) || name.starts_with("x-ratelimit-")
        || name.starts_with("ratelimit-")
}

fn bounded_header_value(value: &axum::http::HeaderValue) -> Option<String> {
    let value = value.to_str().ok()?;
    let mut bounded = value.chars().take(160).collect::<String>();
    if value.chars().count() > 160 {
        bounded.push('…');
    }
    Some(bounded)
}

fn format_headers(headers: &HeaderMap) -> String {
    let mut entries = headers
        .keys()
        .map(|key| {
            let name = key.as_str();
            if !is_safe_diagnostic_header(name) {
                return name.to_string();
            }

            let values = headers
                .get_all(key)
                .iter()
                .filter_map(bounded_header_value)
                .collect::<Vec<_>>();
            if values.is_empty() {
                name.to_string()
            } else {
                format!("{name}={}", values.join("|"))
            }
        })
        .collect::<Vec<_>>();
    entries.sort();
    format!("[{}]", entries.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::error::AppError;
    use crate::provider::ProviderMeta;
    use crate::proxy::failover_switch::FailoverSwitchManager;
    use crate::proxy::provider_router::ProviderRouter;
    use crate::proxy::providers::codex_responses_sse::sse_event;
    use crate::proxy::providers::{
        codex_chat_history::CodexChatHistoryStore, gemini_shadow::GeminiShadowStore,
    };
    use crate::proxy::types::{ProxyConfig, ProxyStatus};
    use rust_decimal::Decimal;
    use serde_json::json;
    use std::collections::HashMap;
    use std::str::FromStr;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    async fn wait_for_session_learning(
        sessions: &Arc<RwLock<std::collections::HashSet<String>>>,
        expected: bool,
    ) {
        if !expected {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            assert!(!sessions.read().await.contains("provider\0session"));
            return;
        }
        for _ in 0..20 {
            if sessions.read().await.contains("provider\0session") {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert!(sessions.read().await.contains("provider\0session"));
    }

    #[tokio::test]
    async fn modelhub_non_streaming_failed_response_does_not_learn_session() {
        let sessions = Arc::new(RwLock::new(std::collections::HashSet::new()));
        let pending = crate::proxy::forwarder::PendingModelhubCompatibilityLearning::new(
            sessions.clone(),
            "provider\0session".into(),
        );
        let store = Arc::new(crate::proxy::modelhub_context::ModelhubContextStore::default());
        let failed = json!({"id": "resp_failed", "status": "failed"});

        complete_modelhub_terminal_state(&store, None, Some(pending), Some(&failed)).await;

        assert!(sessions.read().await.is_empty());
    }

    #[tokio::test]
    async fn modelhub_streaming_failed_terminal_does_not_learn_after_output() {
        let sessions = Arc::new(RwLock::new(std::collections::HashSet::new()));
        let pending = crate::proxy::forwarder::PendingModelhubCompatibilityLearning::new(
            sessions.clone(),
            "provider\0session".into(),
        );
        let store = Arc::new(crate::proxy::modelhub_context::ModelhubContextStore::default());
        let collector = create_modelhub_terminal_collector(
            std::time::Instant::now(),
            store,
            None,
            Some(pending),
        )
        .expect("terminal collector");
        let stream = futures::stream::iter([Ok(Bytes::from_static(
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\nevent: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_failed\",\"status\":\"failed\"}}\n\n",
        ))]);
        let config = StreamingTimeoutConfig {
            first_byte_timeout: 0,
            idle_timeout: 0,
            total_timeout: 0,
            progress_timeout: 0,
        };

        create_logged_passthrough_stream(
            stream,
            "ModelHub/Test",
            None,
            Some(collector),
            config,
            None,
        )
        .collect::<Vec<_>>()
        .await;
        wait_for_session_learning(&sessions, false).await;
    }

    #[tokio::test]
    async fn modelhub_streaming_completed_terminal_learns_session() {
        let sessions = Arc::new(RwLock::new(std::collections::HashSet::new()));
        let pending = crate::proxy::forwarder::PendingModelhubCompatibilityLearning::new(
            sessions.clone(),
            "provider\0session".into(),
        );
        let store = Arc::new(crate::proxy::modelhub_context::ModelhubContextStore::default());
        let collector = create_modelhub_terminal_collector(
            std::time::Instant::now(),
            store,
            None,
            Some(pending),
        )
        .expect("terminal collector");
        let stream = futures::stream::iter([Ok(Bytes::from_static(
            b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"output\":[]}}\n\n",
        ))]);
        let config = StreamingTimeoutConfig {
            first_byte_timeout: 0,
            idle_timeout: 0,
            total_timeout: 0,
            progress_timeout: 0,
        };

        create_logged_passthrough_stream(
            stream,
            "ModelHub/Test",
            None,
            Some(collector),
            config,
            None,
        )
        .collect::<Vec<_>>()
        .await;
        wait_for_session_learning(&sessions, true).await;
    }

    #[tokio::test]
    async fn modelhub_streaming_interruption_after_completed_does_not_learn_session() {
        let sessions = Arc::new(RwLock::new(std::collections::HashSet::new()));
        let pending = crate::proxy::forwarder::PendingModelhubCompatibilityLearning::new(
            sessions.clone(),
            "provider\0session".into(),
        );
        let store = Arc::new(crate::proxy::modelhub_context::ModelhubContextStore::default());
        let collector = create_modelhub_terminal_collector(
            std::time::Instant::now(),
            store,
            None,
            Some(pending),
        )
        .expect("terminal collector");
        let stream = futures::stream::iter([
            Ok(Bytes::from_static(
                b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"output\":[]}}\n\n",
            )),
            Err(std::io::Error::other("connection reset")),
        ]);
        let config = StreamingTimeoutConfig {
            first_byte_timeout: 0,
            idle_timeout: 0,
            total_timeout: 0,
            progress_timeout: 0,
        };

        let results = create_logged_passthrough_stream(
            stream,
            "ModelHub/Test",
            None,
            Some(collector),
            config,
            None,
        )
        .collect::<Vec<_>>()
        .await;

        assert!(results.last().expect("stream error").is_err());
        wait_for_session_learning(&sessions, false).await;
    }

    #[tokio::test]
    async fn modelhub_downstream_drop_after_completed_does_not_learn_session() {
        let sessions = Arc::new(RwLock::new(std::collections::HashSet::new()));
        let pending = crate::proxy::forwarder::PendingModelhubCompatibilityLearning::new(
            sessions.clone(),
            "provider\0session".into(),
        );
        let store = Arc::new(crate::proxy::modelhub_context::ModelhubContextStore::default());
        let collector = create_modelhub_terminal_collector(
            std::time::Instant::now(),
            store,
            None,
            Some(pending),
        )
        .expect("terminal collector");
        let upstream = futures::stream::iter([Ok(Bytes::from_static(
            b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"output\":[]}}\n\n",
        ))]);
        let config = StreamingTimeoutConfig {
            first_byte_timeout: 0,
            idle_timeout: 0,
            total_timeout: 0,
            progress_timeout: 0,
        };

        let mut downstream = Box::pin(create_logged_passthrough_stream(
            upstream,
            "ModelHub/Test",
            None,
            Some(collector),
            config,
            None,
        ));
        assert!(downstream.next().await.expect("first frame").is_ok());
        drop(downstream);
        wait_for_session_learning(&sessions, false).await;
    }

    #[test]
    fn modelhub_stream_progress_ignores_heartbeats_and_metadata() {
        for event in [
            ": keepalive",
            "event: response.created\ndata: {\"type\":\"response.created\"}",
            "event: response.in_progress\ndata: {\"type\":\"response.in_progress\"}",
            "data: {}",
        ] {
            assert!(!is_useful_sse_progress(event), "{event}");
        }
    }

    #[test]
    fn modelhub_stream_progress_accepts_output_reasoning_tools_and_terminals() {
        for event in [
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"x\"}",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{}\"}",
            "event: response.completed\ndata: {\"type\":\"response.completed\"}",
            "data: [DONE]",
        ] {
            assert!(is_useful_sse_progress(event), "{event}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn modelhub_stream_total_timeout_is_not_reset_by_heartbeats() {
        let heartbeat_stream = futures::stream::unfold(0_u8, |count| async move {
            if count >= 20 {
                return None;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            Some((Ok(Bytes::from_static(b": keepalive\n\n")), count + 1))
        });
        let config = StreamingTimeoutConfig {
            first_byte_timeout: 0,
            idle_timeout: 0,
            total_timeout: 5,
            progress_timeout: 0,
        };
        let results = create_logged_passthrough_stream(
            heartbeat_stream,
            "ModelHub/Test",
            None,
            None,
            config,
            None,
        )
        .collect::<Vec<_>>()
        .await;

        assert!(results
            .last()
            .unwrap()
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("总时长超时 (5秒)"));
    }

    #[tokio::test(start_paused = true)]
    async fn modelhub_stream_progress_timeout_ignores_heartbeats() {
        let heartbeat_stream = futures::stream::unfold(0_u8, |count| async move {
            if count >= 20 {
                return None;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            Some((Ok(Bytes::from_static(b": keepalive\n\n")), count + 1))
        });
        let config = StreamingTimeoutConfig {
            first_byte_timeout: 0,
            idle_timeout: 0,
            total_timeout: 30,
            progress_timeout: 3,
        };
        let results = create_logged_passthrough_stream(
            heartbeat_stream,
            "ModelHub/Test",
            None,
            None,
            config,
            None,
        )
        .collect::<Vec<_>>()
        .await;

        assert!(results
            .last()
            .unwrap()
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("有效进展超时 (3秒)"));
    }

    #[tokio::test(start_paused = true)]
    async fn modelhub_stream_useful_progress_resets_only_progress_deadline() {
        let events = vec![
            (1, Bytes::from_static(b": keepalive\n\n")),
            (
                1,
                Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n",
                ),
            ),
            (1, Bytes::from_static(b": keepalive\n\n")),
            (1, Bytes::from_static(b": keepalive\n\n")),
            (2, Bytes::from_static(b": keepalive\n\n")),
        ];
        let stream = futures::stream::unfold(events.into_iter(), |mut events| async move {
            let (delay, bytes) = events.next()?;
            tokio::time::sleep(Duration::from_secs(delay)).await;
            Some((Ok(bytes), events))
        });
        let config = StreamingTimeoutConfig {
            first_byte_timeout: 0,
            idle_timeout: 0,
            total_timeout: 30,
            progress_timeout: 3,
        };
        let results =
            create_logged_passthrough_stream(stream, "ModelHub/Test", None, None, config, None)
                .collect::<Vec<_>>()
                .await;

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 4);
        assert!(results
            .last()
            .unwrap()
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("有效进展超时 (3秒)"));
    }

    #[test]
    fn format_headers_keeps_only_allowlisted_diagnostic_values() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer super-secret".parse().unwrap());
        headers.insert("set-cookie", "session=cookie-secret".parse().unwrap());
        headers.insert("retry-after", "30".parse().unwrap());
        headers.insert("x-ratelimit-remaining", "2".parse().unwrap());
        headers.insert("cf-ray", "abc123-SJC".parse().unwrap());

        let formatted = format_headers(&headers);
        assert!(formatted.contains("authorization"), "{formatted}");
        assert!(formatted.contains("set-cookie"), "{formatted}");
        assert!(formatted.contains("retry-after=30"), "{formatted}");
        assert!(formatted.contains("x-ratelimit-remaining=2"), "{formatted}");
        assert!(formatted.contains("cf-ray=abc123-SJC"), "{formatted}");
        assert!(!formatted.contains("super-secret"), "{formatted}");
        assert!(!formatted.contains("cookie-secret"), "{formatted}");
    }

    #[tokio::test]
    async fn read_decoded_body_rejects_compressed_bomb_without_full_expansion() {
        // 128 MiB+1 全零 payload 的 gzip 只有 ~130 KiB：原始读取上限拦不住它，
        // 只有解压侧的有界解码能拒绝。若解码退化为"先完整展开再比较"，
        // 展开后长度 > MAX_RESPONSE_BODY_BYTES 的 payload 会成功返回（测试失败）。
        let payload = vec![0u8; MAX_RESPONSE_BODY_BYTES + 1];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &payload).unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < MAX_RESPONSE_BODY_BYTES);

        let mut headers = HeaderMap::new();
        headers.insert("content-encoding", "gzip".parse().unwrap());
        let response =
            ProxyResponse::buffered(http::StatusCode::OK, headers, Bytes::from(compressed));

        let result = read_decoded_body(response, "test", Duration::ZERO).await;
        assert!(
            matches!(result, Err(ProxyError::ResponseBodyTooLarge(_))),
            "压缩炸弹应被拒绝而不是完整展开: {:?}",
            result.map(|(_, _, body)| body.len())
        );
    }

    #[tokio::test]
    async fn streaming_gzip_sse_is_decoded_before_modelhub_rewrite_without_stale_headers() {
        let marker = "::browser-complete{title=\"Checked both tasks\"}";
        let added = json!({
            "id": "msg_upstream",
            "type": "message",
            "role": "assistant",
            "status": "in_progress",
            "content": []
        });
        let done = json!({
            "id": "msg_upstream",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": marker }]
        });
        let events = [
            sse_event(
                "response.output_item.added",
                json!({"type": "response.output_item.added", "output_index": 0, "item": added}),
            ),
            sse_event(
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "item_id": "msg_upstream", "output_index": 0, "content_index": 0, "delta": marker}),
            ),
            sse_event(
                "response.completed",
                json!({"type": "response.completed", "response": {"id": "resp_upstream", "status": "completed", "output": [done]}}),
            ),
        ];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        for event in events {
            std::io::Write::write_all(&mut encoder, &event).unwrap();
        }
        let compressed = encoder.finish().unwrap();
        let compressed_len = compressed.len();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            axum::http::header::CONTENT_ENCODING,
            axum::http::HeaderValue::from_static("gzip"),
        );
        headers.insert(
            axum::http::header::CONTENT_LENGTH,
            axum::http::HeaderValue::from_str(&compressed_len.to_string()).unwrap(),
        );
        let response =
            ProxyResponse::buffered(http::StatusCode::OK, headers, Bytes::from(compressed));
        let (headers, stream) = prepare_streaming_response(response, true, "test");
        assert!(!headers.contains_key(axum::http::header::CONTENT_ENCODING));
        assert!(!headers.contains_key(axum::http::header::CONTENT_LENGTH));
        let output = stream
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| chunk.expect("decoded stream"))
            .collect::<Vec<_>>();
        let events = parse_sse(&output);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["end_turn"], false);
        assert_eq!(completed["response"]["output"][0]["phase"], "commentary");
    }

    #[tokio::test]
    async fn streaming_decompression_rejects_oversized_output() {
        let compressed = {
            let payload = vec![b'a'; 1024];
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            std::io::Write::write_all(&mut encoder, &payload).unwrap();
            encoder.finish().unwrap()
        };
        let stream = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from(compressed))]);
        let output = decompress_stream("gzip", stream, 100)
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(output.iter().any(|chunk| chunk.is_err()));
    }

    fn parse_sse(chunks: &[Bytes]) -> Vec<Value> {
        let text = String::from_utf8(
            chunks
                .iter()
                .flat_map(|chunk| chunk.iter().copied())
                .collect(),
        )
        .expect("UTF-8 SSE");
        text.split("\n\n")
            .filter_map(|block| {
                block.lines().find_map(|line| {
                    strip_sse_field(line, "data")
                        .filter(|data| *data != "[DONE]")
                        .and_then(|data| serde_json::from_str(data).ok())
                })
            })
            .collect()
    }

    #[test]
    fn test_strip_sse_field_accepts_optional_space() {
        assert_eq!(
            super::strip_sse_field("data: {\"ok\":true}", "data"),
            Some("{\"ok\":true}")
        );
        assert_eq!(
            super::strip_sse_field("data:{\"ok\":true}", "data"),
            Some("{\"ok\":true}")
        );
        assert_eq!(
            super::strip_sse_field("event: message_start", "event"),
            Some("message_start")
        );
        assert_eq!(
            super::strip_sse_field("event:message_start", "event"),
            Some("message_start")
        );
        assert_eq!(super::strip_sse_field("id:1", "data"), None);
    }

    #[test]
    fn test_strip_hop_by_hop_response_headers_removes_standard_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONNECTION,
            axum::http::HeaderValue::from_static("keep-alive"),
        );
        headers.insert(
            axum::http::header::HeaderName::from_static("keep-alive"),
            axum::http::HeaderValue::from_static("timeout=5"),
        );
        headers.insert(
            axum::http::header::TRANSFER_ENCODING,
            axum::http::HeaderValue::from_static("chunked"),
        );
        headers.insert(
            axum::http::header::HeaderName::from_static("proxy-connection"),
            axum::http::HeaderValue::from_static("keep-alive"),
        );
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            axum::http::header::CONTENT_LENGTH,
            axum::http::HeaderValue::from_static("12"),
        );

        strip_hop_by_hop_response_headers(&mut headers);

        assert!(!headers.contains_key(axum::http::header::CONNECTION));
        assert!(!headers.contains_key("keep-alive"));
        assert!(!headers.contains_key(axum::http::header::TRANSFER_ENCODING));
        assert!(!headers.contains_key("proxy-connection"));
        assert_eq!(
            headers.get(axum::http::header::CONTENT_TYPE),
            Some(&axum::http::HeaderValue::from_static("application/json"))
        );
        assert_eq!(
            headers.get(axum::http::header::CONTENT_LENGTH),
            Some(&axum::http::HeaderValue::from_static("12"))
        );
    }

    #[test]
    fn test_strip_hop_by_hop_response_headers_removes_connection_listed_extensions() {
        let mut headers = HeaderMap::new();
        headers.append(
            axum::http::header::CONNECTION,
            axum::http::HeaderValue::from_static("x-trace-hop, x-debug-hop"),
        );
        headers.append(
            axum::http::header::CONNECTION,
            axum::http::HeaderValue::from_static("upgrade"),
        );
        headers.insert(
            axum::http::header::HeaderName::from_static("x-trace-hop"),
            axum::http::HeaderValue::from_static("trace"),
        );
        headers.insert(
            axum::http::header::HeaderName::from_static("x-debug-hop"),
            axum::http::HeaderValue::from_static("debug"),
        );
        headers.insert(
            axum::http::header::UPGRADE,
            axum::http::HeaderValue::from_static("websocket"),
        );
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/event-stream"),
        );

        strip_hop_by_hop_response_headers(&mut headers);

        assert!(!headers.contains_key(axum::http::header::CONNECTION));
        assert!(!headers.contains_key("x-trace-hop"));
        assert!(!headers.contains_key("x-debug-hop"));
        assert!(!headers.contains_key(axum::http::header::UPGRADE));
        assert_eq!(
            headers.get(axum::http::header::CONTENT_TYPE),
            Some(&axum::http::HeaderValue::from_static("text/event-stream"))
        );
    }

    fn build_state(db: Arc<Database>) -> ProxyState {
        ProxyState {
            db: db.clone(),
            config: Arc::new(RwLock::new(ProxyConfig::default())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(HashMap::new())),
            provider_router: Arc::new(ProviderRouter::new(db.clone())),
            gemini_shadow: Arc::new(GeminiShadowStore::default()),
            codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
            modelhub_invalid_encrypted_reasoning_sessions: Arc::new(RwLock::new(
                std::collections::HashSet::new(),
            )),
            modelhub_activity_summary_dedup: Arc::new(RwLock::new(HashMap::new())),
            modelhub_unclassified_luna_fingerprints: Arc::new(RwLock::new(
                std::collections::HashSet::new(),
            )),
            modelhub_429_cooldown: Arc::new(crate::proxy::retry_429::Provider429Cooldown::default()),
            modelhub_context: Arc::new(
                crate::proxy::modelhub_context::ModelhubContextStore::default(),
            ),
            modelhub_admission: Arc::new(
                crate::proxy::modelhub_context::ModelhubAdmissionController::default(),
            ),
            app_handle: None,
            failover_manager: Arc::new(FailoverSwitchManager::new(db)),
        }
    }

    fn seed_pricing(db: &Database) -> Result<(), AppError> {
        let conn = crate::database::lock_conn!(db.conn);
        conn.execute(
            "INSERT OR REPLACE INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params!["resp-model", "Resp Model", "1.0", "0"],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        conn.execute(
            "INSERT OR REPLACE INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params!["req-model", "Req Model", "2.0", "0"],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    fn insert_provider(
        db: &Database,
        id: &str,
        app_type: &str,
        meta: ProviderMeta,
    ) -> Result<(), AppError> {
        let meta_json =
            serde_json::to_string(&meta).map_err(|e| AppError::Database(e.to_string()))?;
        let conn = crate::database::lock_conn!(db.conn);
        conn.execute(
            "INSERT INTO providers (id, app_type, name, settings_config, meta)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![id, app_type, "Test Provider", "{}", meta_json],
        )
        .map_err(|e| AppError::Database(e.to_string()))?;
        Ok(())
    }

    #[tokio::test]
    async fn test_log_usage_uses_provider_override_config() -> Result<(), AppError> {
        let db = Arc::new(Database::memory()?);
        let app_type = "claude";

        db.set_default_cost_multiplier(app_type, "1.5").await?;
        db.set_pricing_model_source(app_type, "response").await?;
        seed_pricing(&db)?;

        let meta = ProviderMeta {
            cost_multiplier: Some("2".to_string()),
            pricing_model_source: Some("request".to_string()),
            ..ProviderMeta::default()
        };
        insert_provider(&db, "provider-1", app_type, meta)?;

        let state = build_state(db.clone());
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            model: None,
            message_id: None,
        };

        log_usage_internal(
            &state,
            "provider-1",
            app_type,
            "resp-model",
            "req-model",
            "req-model",
            usage,
            10,
            None,
            false,
            200,
            None,
        )
        .await;

        let conn = crate::database::lock_conn!(db.conn);
        let (model, request_model, total_cost, cost_multiplier): (String, String, String, String) =
            conn.query_row(
                "SELECT model, request_model, total_cost_usd, cost_multiplier
                 FROM proxy_request_logs WHERE provider_id = ?1",
                ["provider-1"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;

        assert_eq!(model, "resp-model");
        assert_eq!(request_model, "req-model");
        assert_eq!(
            Decimal::from_str(&cost_multiplier).unwrap(),
            Decimal::from_str("2").unwrap()
        );
        assert_eq!(
            Decimal::from_str(&total_cost).unwrap(),
            Decimal::from_str("4").unwrap()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_request_pricing_mode_anchors_to_outbound_model() -> Result<(), AppError> {
        let db = Arc::new(Database::memory()?);
        let app_type = "claude";

        db.set_pricing_model_source(app_type, "request").await?;
        seed_pricing(&db)?;
        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute(
                "INSERT OR REPLACE INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million)
                 VALUES ('outbound-model', 'Outbound Model', '4.0', '0')",
                [],
            )
            .map_err(|e| AppError::Database(e.to_string()))?;
        }

        insert_provider(&db, "provider-3", app_type, ProviderMeta::default())?;

        let state = build_state(db.clone());
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            model: None,
            message_id: None,
        };

        // 路由接管场景：客户端请求 req-model（$2/M），代理实际发出 outbound-model
        // （$4/M），上游回显 resp-model。「按请求计价」必须锚定实际发出的模型。
        log_usage_internal(
            &state,
            "provider-3",
            app_type,
            "resp-model",
            "req-model",
            "outbound-model",
            usage,
            10,
            None,
            false,
            200,
            None,
        )
        .await;

        let conn = crate::database::lock_conn!(db.conn);
        let (model, request_model, total_cost): (String, String, String) = conn
            .query_row(
                "SELECT model, request_model, total_cost_usd
                 FROM proxy_request_logs WHERE provider_id = ?1",
                ["provider-3"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;

        // model / request_model 列不受计价锚点影响
        assert_eq!(model, "resp-model");
        assert_eq!(request_model, "req-model");
        // 按 outbound-model（$4/M）计价，而不是 req-model（$2/M）或 resp-model（$1/M）
        assert_eq!(
            Decimal::from_str(&total_cost).unwrap(),
            Decimal::from_str("4").unwrap()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_claude_desktop_inherits_claude_global_defaults() -> Result<(), AppError> {
        use crate::proxy::usage::logger::UsageLogger;

        let db = Arc::new(Database::memory()?);

        // 全局计费配置只有 claude/codex/gemini 三行；claude-desktop 的
        // 全局默认必须继承 claude，而不是静默落回工厂默认（1 / response）
        db.set_default_cost_multiplier("claude", "1.5").await?;
        db.set_pricing_model_source("claude", "request").await?;

        let logger = UsageLogger::new(&db);
        let (multiplier, source) = logger
            .resolve_pricing_config("nonexistent-provider", "claude-desktop")
            .await;

        assert_eq!(multiplier, Decimal::from_str("1.5").unwrap());
        assert_eq!(source, "request");
        Ok(())
    }

    #[tokio::test]
    async fn test_log_usage_falls_back_to_global_defaults() -> Result<(), AppError> {
        let db = Arc::new(Database::memory()?);
        let app_type = "claude";

        db.set_default_cost_multiplier(app_type, "1.5").await?;
        db.set_pricing_model_source(app_type, "response").await?;
        seed_pricing(&db)?;

        let meta = ProviderMeta::default();
        insert_provider(&db, "provider-2", app_type, meta)?;

        let state = build_state(db.clone());
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            model: None,
            message_id: None,
        };

        log_usage_internal(
            &state,
            "provider-2",
            app_type,
            "resp-model",
            "req-model",
            "req-model",
            usage,
            10,
            None,
            false,
            200,
            None,
        )
        .await;

        let conn = crate::database::lock_conn!(db.conn);
        let (total_cost, cost_multiplier): (String, String) = conn
            .query_row(
                "SELECT total_cost_usd, cost_multiplier
                 FROM proxy_request_logs WHERE provider_id = ?1",
                ["provider-2"],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| AppError::Database(e.to_string()))?;

        assert_eq!(
            Decimal::from_str(&cost_multiplier).unwrap(),
            Decimal::from_str("1.5").unwrap()
        );
        assert_eq!(
            Decimal::from_str(&total_cost).unwrap(),
            Decimal::from_str("1.5").unwrap()
        );
        Ok(())
    }
}
