use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use an0_config::ModelGroup;
use an0_llm::{
    ChatTurn, ContentPart, LlmBackend, LlmRequestOptions, LlmRequestType, sanitize_model_output,
};
use an0_protocol::{
    ChannelCapabilities, DeliveryErrorKind, ForwardNode, MessageSegment, OutboundMessage,
};
use an0_storage::{An0Db, DeliveryStateRow, StateStore};
use chrono::Utc;
use dashmap::DashMap;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::compat::{normalize_reply_quote, sanitize_qq_official_urls};
use crate::plugin::{ChannelError, ChannelPlugin, ChannelSendResult};

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

pub const DEFAULT_REPLY_MAX_CHARS: usize = 3500;
pub const DEFAULT_REPLY_MAX_BYTES: usize = 3500;
pub const FALLBACK_PLAIN_MAX_CHARS: usize = 1800;
const DELIVERY_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const DELIVERY_PERSIST_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const DELIVERY_CACHE_MAX_ENTRIES: usize = 1024;

static CONTENT_REJECTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)违禁词|敏感词|内容(?:违规|不合规)|消息(?:违规|被拦截)|(?:本地发送)?拦截|风控|risk control|content blocked|content rejected|message is risky")
});
static TRANSPORT_FAILURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)网络连接异常|网络错误|连接(?:异常|失败|断开)|请求超时|timeout|timed out|ECONN(?:RESET|REFUSED|ABORTED)|socket hang up|network error|disconnected")
});
static INVALID_REQUEST_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)参数(?:错误|无效)|请求参数|invalid (?:param(?:eter)?|request)|bad request|unsupported|not supported|不支持|消息格式|消息类型|内容(?:过长|太长)|too long|forward.*(?:unavailable|unsupported)|method.*(?:unavailable|unsupported)")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStatus {
    Sent,
    Pending,
    ContentRejected,
    Transport,
    InvalidRequest,
    Unsupported,
    Ambiguous,
}

impl DeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Pending => "pending",
            Self::ContentRejected => "content_rejected",
            Self::Transport => "transport",
            Self::InvalidRequest => "invalid_request",
            Self::Unsupported => "unsupported",
            Self::Ambiguous => "ambiguous",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sent" => Self::Sent,
            "pending" => Self::Pending,
            "content_rejected" => Self::ContentRejected,
            "transport" => Self::Transport,
            "invalid_request" => Self::InvalidRequest,
            "unsupported" => Self::Unsupported,
            _ => Self::Ambiguous,
        }
    }

    pub fn from_error_kind(kind: DeliveryErrorKind) -> Self {
        match kind {
            DeliveryErrorKind::ContentRejected => Self::ContentRejected,
            DeliveryErrorKind::Transport => Self::Transport,
            DeliveryErrorKind::InvalidRequest => Self::InvalidRequest,
            DeliveryErrorKind::Unsupported => Self::Unsupported,
            DeliveryErrorKind::Ambiguous => Self::Ambiguous,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeliveryOutcome {
    pub status: DeliveryStatus,
    pub message_id: Option<String>,
    pub raw_result: Value,
    pub error: String,
    pub cached: bool,
    pub persisted: bool,
    pub method: String,
    pub chunks_sent: usize,
    pub should_save_history: bool,
    pub delivered_text: String,
}

#[derive(Debug, Clone, Default)]
pub struct DeliveryKeyParams<'a> {
    pub scope: &'a str,
    pub request_id: &'a str,
    pub task_id: &'a str,
    pub step_id: &'a str,
    pub target_id: &'a str,
    pub method: &'a str,
    pub tool_call_id: &'a str,
    pub segment_index: usize,
    pub message: &'a str,
}

pub fn build_delivery_key(p: &DeliveryKeyParams<'_>) -> String {
    let mut h = Sha256::new();
    h.update(p.message.as_bytes());
    let msg_hash = hex::encode(h.finalize());
    let norm = |s: &str| -> String { s.trim().chars().take(1000).collect() };
    format!(
        "ai-delivery-v1:{}:{}:{}:{}:{}:{}:{}:{}:{msg_hash}",
        norm(p.scope),
        norm(p.request_id),
        norm(p.task_id),
        norm(p.step_id),
        norm(p.target_id),
        norm(p.method),
        norm(p.tool_call_id),
        p.segment_index,
    )
}

/// Checks whether a JSON value represents a meaningful error (NOT empty `[]`, `{}`, `0`, `false`, `""`).
/// Crucially handles OneBot/adapter quirk `{ "message_id": 123, "error": [] }` as SUCCESS!
pub fn has_meaningful_error_value(v: &Value, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f.is_finite() && f != 0.0),
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(arr) => arr.iter().any(|item| has_meaningful_error_value(item, depth + 1)),
        Value::Object(map) => {
            if map.is_empty() {
                return false;
            }
            for key in ["message", "msg", "wording", "error", "errors", "cause"] {
                if let Some(sub) = map.get(key)
                    && has_meaningful_error_value(sub, depth + 1)
                {
                    return true;
                }
            }
            map.values().any(|sub| has_meaningful_error_value(sub, depth + 1))
        }
    }
}

pub fn extract_message_send_error(result: &Value) -> String {
    if *result == Value::Bool(false) {
        return "发送接口返回 false，可能被本地发送拦截器拒绝".into();
    }
    let Some(obj) = result.as_object() else {
        return String::new();
    };
    let failed_status = obj
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "failed" | "error" | "fail"));
    let failed_retcode = obj.get("retcode").is_some_and(|rc| match rc {
        Value::Number(n) => !matches!(n.as_i64(), Some(0 | 1)),
        Value::String(s) if !s.trim().is_empty() => !matches!(s.trim(), "0" | "1"),
        _ => false,
    });
    let has_err = obj.get("error").is_some_and(|e| has_meaningful_error_value(e, 0))
        || obj.get("errors").is_some_and(|e| has_meaningful_error_value(e, 0));
    if !failed_status && !failed_retcode && !has_err {
        return String::new();
    }

    let mut parts: Vec<String> = Vec::new();
    fn collect(v: &Value, depth: usize, out: &mut Vec<String>) {
        if depth > 4 {
            return;
        }
        match v {
            Value::Null => {}
            Value::String(s) => {
                let t = s.trim();
                if !t.is_empty() && !out.iter().any(|x| x == t) {
                    out.push(t.to_string());
                }
            }
            Value::Number(n) => {
                let s = n.to_string();
                if !out.contains(&s) {
                    out.push(s);
                }
            }
            Value::Bool(b) => {
                let s = b.to_string();
                if !out.contains(&s) {
                    out.push(s);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    collect(item, depth + 1, out);
                }
            }
            Value::Object(map) => {
                for key in ["message", "msg", "wording", "error", "errors", "cause", "retcode", "status"] {
                    if let Some(sub) = map.get(key) {
                        collect(sub, depth + 1, out);
                    }
                }
            }
        }
    }
    collect(result, 0, &mut parts);
    let joined = parts.join(" | ");
    if joined.is_empty() {
        "消息发送失败（适配器未返回详细原因）".into()
    } else {
        joined.chars().take(1000).collect()
    }
}

pub fn classify_send_failure(err_msg: &str, raw_result: Option<&Value>) -> (Option<DeliveryErrorKind>, String) {
    let extracted = raw_result.map(extract_message_send_error).unwrap_or_default();
    let msg = if !err_msg.trim().is_empty() {
        err_msg.trim().to_string()
    } else {
        extracted
    };
    if msg.is_empty() {
        return (None, String::new());
    }
    if CONTENT_REJECTION_RE.is_match(&msg) {
        return (Some(DeliveryErrorKind::ContentRejected), msg);
    }
    if TRANSPORT_FAILURE_RE.is_match(&msg) {
        return (Some(DeliveryErrorKind::Transport), msg);
    }
    if INVALID_REQUEST_RE.is_match(&msg) {
        let kind = if msg.to_ascii_lowercase().contains("unsupported") || msg.contains("不支持") {
            DeliveryErrorKind::Unsupported
        } else {
            DeliveryErrorKind::InvalidRequest
        };
        return (Some(kind), msg);
    }
    (Some(DeliveryErrorKind::Ambiguous), msg)
}

pub fn fits_single_reply(text: &str, max_chars: usize, max_bytes: usize) -> bool {
    let cap_chars = max_chars.max(1);
    let cap_bytes = max_bytes.max(1);
    text.chars().count() <= cap_chars && text.len() <= cap_bytes
}

pub fn should_use_forward_reply(
    response_text: &str,
    footer_info: &str,
    max_chars: usize,
    max_bytes: usize,
) -> bool {
    let combined = if footer_info.is_empty() {
        response_text.to_string()
    } else {
        format!("{response_text}\n\n{footer_info}")
    };
    !fits_single_reply(&combined, max_chars, max_bytes)
}

/// Splits UTF-8 text into safe chunks bounded by BOTH `max_chars` and `max_bytes` (default 3500),
/// snapping to a newline when one occurs past 80% of the candidate chunk.
pub fn split_reply_text(text: &str, max_chars: usize, max_bytes: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let cap_chars = max_chars.max(1);
    let cap_bytes = max_bytes.max(1);
    let mut chunks = Vec::new();
    let mut offset = 0usize;

    while offset < chars.len() {
        let remaining = chars.len() - offset;
        let mut len = remaining.min(cap_chars);
        let mut byte_sum: usize = chars[offset..offset + len].iter().map(|c| c.len_utf8()).sum();
        while len > 1 && byte_sum > cap_bytes {
            len -= 1;
            byte_sum -= chars[offset + len].len_utf8();
        }
        if offset + len < chars.len() {
            let threshold = (len * 8) / 10;
            if let Some(rel_nl) = chars[offset..offset + len]
                .iter()
                .rposition(|&c| c == '\n')
                && rel_nl > threshold
            {
                len = rel_nl + 1;
            }
        }
        chunks.push(chars[offset..offset + len].iter().collect());
        offset += len;
    }
    chunks
}

pub async fn rewrite_rejected_reply(
    llm: &dyn LlmBackend,
    text: &str,
    model_group: ModelGroup,
    cancel: CancellationToken,
) -> Option<String> {
    let source: String = text.trim().chars().take(16_000).collect();
    if source.is_empty() {
        return None;
    }
    let prompt = format!(
        "下面是一段原本要发送给用户、但被消息发送过滤器拒绝的答复。请保持核心事实和结论不变，改写成中性、简洁、自然且适合公开群聊发送的中文；删除可能触发过滤的粗俗、攻击性、露骨或高风险措辞，不要规避平台规则，不要解释改写过程，只输出改写后的答复。\n\n待改写答复：\n{source}"
    );
    let turns = vec![ChatTurn {
        role: "user".into(),
        parts: vec![ContentPart::Text(prompt)],
        reasoning_content: None
    }];
    let opts = LlmRequestOptions {
        request_type: LlmRequestType::Chat,
        model_group,
        max_tokens: 4096,
        stage: "channel_rejected_reply_rewrite".into(),
        cancel,
        ..Default::default()
    };
    let resp = llm.make_request(&turns, &opts).await.ok()?;
    let cleaned = sanitize_model_output(&resp.data, false).trim().to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

#[derive(Clone)]
struct CachedDelivery {
    status: DeliveryStatus,
    message_id: Option<String>,
    raw_result: Value,
    error: String,
    created_at: Instant,
}

/// Unified idempotent channel delivery middleware (Redline #14):
/// - L1 in-memory 30m cache + L2 SQLite `outbound_delivery_states` (24h)
/// - Process-crash recovered `pending` -> `ambiguous` (NEVER auto-resends!)
/// - `NO_URLS_IN_TEXT` auto-sanitization & `QUOTE_IN_GROUP` suppression
/// - 3500-byte chunking & merged forward fallback (ONLY on `invalid_request` / `content_rejected` / `unsupported`)
/// - 1x neutral rewrite on `content_rejected`, never saving failed rejection notices to history
pub struct ChannelDeliveryService {
    db: Arc<An0Db>,
    state: Arc<StateStore>,
    cache: DashMap<String, CachedDelivery>,
    key_locks: DashMap<String, Arc<Mutex<()>>>,
}

#[derive(Debug, Clone)]
pub struct SendReplyRequest {
    pub request_id: String,
    pub task_id: String,
    pub group_id: Option<String>,
    pub user_id: Option<String>,
    pub quote_message_id: Option<String>,
    pub reply_context_token: Option<String>,
    pub ai_name: String,
    pub response_text: String,
    pub footer_info: String,
    pub max_chars: usize,
    pub max_bytes: usize,
    pub allow_forward: bool,
    pub allow_rewrite_on_reject: bool,
}

impl ChannelDeliveryService {
    pub fn new(db: Arc<An0Db>, state: Arc<StateStore>) -> Self {
        Self {
            db,
            state,
            cache: DashMap::new(),
            key_locks: DashMap::new(),
        }
    }

    fn prune_cache(&self) {
        if self.cache.len() <= DELIVERY_CACHE_MAX_ENTRIES {
            return;
        }
        let now = Instant::now();
        self.cache.retain(|_, v| {
            v.status == DeliveryStatus::Pending || now.duration_since(v.created_at) < DELIVERY_CACHE_TTL
        });
    }

    fn lock_for_key(&self, key: &str) -> Arc<Mutex<()>> {
        self.key_locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub async fn execute_idempotent<F, Fut>(
        &self,
        delivery_key: &str,
        send_fn: F,
    ) -> (DeliveryStatus, Option<String>, Value, String, bool, bool)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<ChannelSendResult, ChannelError>>,
    {
        self.prune_cache();
        let lock = self.lock_for_key(delivery_key);
        let _guard = lock.lock().await;

        // 1. L1 memory cache hit
        if let Some(existing) = self.cache.get(delivery_key)
            && existing.created_at.elapsed() < DELIVERY_CACHE_TTL
        {
            debug!(delivery_key, status = existing.status.as_str(), "delivery L1 cache hit");
            return (
                existing.status,
                existing.message_id.clone(),
                existing.raw_result.clone(),
                existing.error.clone(),
                true,
                false,
            );
        }

        // 2. L2 SQLite persistence recovery (Redline #14: crash-left `pending` -> `ambiguous`, NEVER resend!)
        let now_ms = Utc::now().timestamp_millis();
        if let Ok(Some(persisted)) = self.db.get_delivery_state(delivery_key).await
            && persisted.expires_at > now_ms
        {
            let prev_status = DeliveryStatus::parse(&persisted.status);
            let (recovered_status, recovered_err) = if prev_status == DeliveryStatus::Pending {
                (
                    DeliveryStatus::Ambiguous,
                    "上一次进程在投递过程中退出，消息是否已送达无法确认；为避免重复发送，本次不自动重发"
                        .to_string(),
                )
            } else {
                (prev_status, persisted.error.clone())
            };
            let raw_val: Value =
                serde_json::from_str(&persisted.result_json).unwrap_or(Value::Null);
            let mid = ChannelSendResult::from_raw(raw_val.clone()).message_id;
            if recovered_status != prev_status {
                let _ = self
                    .db
                    .upsert_delivery_state(DeliveryStateRow {
                        delivery_key: delivery_key.to_string(),
                        status: recovered_status.as_str().to_string(),
                        result_json: persisted.result_json.clone(),
                        error: recovered_err.clone(),
                        created_at: persisted.created_at,
                        updated_at: now_ms,
                        expires_at: persisted.expires_at,
                    })
                    .await;
            }
            self.cache.insert(
                delivery_key.to_string(),
                CachedDelivery {
                    status: recovered_status,
                    message_id: mid.clone(),
                    raw_result: raw_val.clone(),
                    error: recovered_err.clone(),
                    created_at: Instant::now(),
                },
            );
            warn!(
                delivery_key,
                status = recovered_status.as_str(),
                "recovered persisted outbound delivery state; skipping resend"
            );
            return (recovered_status, mid, raw_val, recovered_err, true, true);
        }

        // 3. Persist `pending` BEFORE invoking channel adapter
        let created_at_ms = now_ms;
        let expires_at_ms = created_at_ms + DELIVERY_PERSIST_TTL_MS;
        let _ = self
            .db
            .upsert_delivery_state(DeliveryStateRow {
                delivery_key: delivery_key.to_string(),
                status: DeliveryStatus::Pending.as_str().to_string(),
                result_json: String::new(),
                error: String::new(),
                created_at: created_at_ms,
                updated_at: created_at_ms,
                expires_at: expires_at_ms,
            })
            .await;

        let (status, message_id, raw_result, error) = match send_fn().await {
            Ok(res) => {
                let (kind, msg) = classify_send_failure("", Some(&res.raw));
                let st = kind.map(DeliveryStatus::from_error_kind).unwrap_or(DeliveryStatus::Sent);
                (st, res.message_id, res.raw, msg)
            }
            Err(err) => {
                let err_str = err.to_string();
                let (kind, msg) = match err {
                    ChannelError::Unsupported(_) => (Some(DeliveryErrorKind::Unsupported), err_str),
                    ChannelError::InvalidRequest(_) => {
                        (Some(DeliveryErrorKind::InvalidRequest), err_str)
                    }
                    ChannelError::Disconnected(_) | ChannelError::Transport(_) => {
                        (Some(DeliveryErrorKind::Transport), err_str)
                    }
                    ChannelError::Other(_) => classify_send_failure(&err_str, None),
                };
                let st = kind
                    .map(DeliveryStatus::from_error_kind)
                    .unwrap_or(DeliveryStatus::Ambiguous);
                (st, None, Value::Null, msg)
            }
        };

        let result_json = serde_json::to_string(&raw_result).unwrap_or_default();
        let _ = self
            .db
            .upsert_delivery_state(DeliveryStateRow {
                delivery_key: delivery_key.to_string(),
                status: status.as_str().to_string(),
                result_json,
                error: error.clone(),
                created_at: created_at_ms,
                updated_at: Utc::now().timestamp_millis(),
                expires_at: expires_at_ms,
            })
            .await;

        self.cache.insert(
            delivery_key.to_string(),
            CachedDelivery {
                status,
                message_id: message_id.clone(),
                raw_result: raw_result.clone(),
                error: error.clone(),
                created_at: Instant::now(),
            },
        );
        (status, message_id, raw_result, error, false, false)
    }

    pub async fn send_text_reply(
        &self,
        plugin: &dyn ChannelPlugin,
        llm: Option<&dyn LlmBackend>,
        req: SendReplyRequest,
        cancel: CancellationToken,
    ) -> DeliveryOutcome {
        let caps = plugin.capabilities();
        let is_group = req.group_id.as_deref().is_some_and(|g| !g.is_empty());
        let target_id = req
            .group_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(req.user_id.as_deref())
            .unwrap_or("unknown");

        // Automatically sanitize URLs when `NO_URLS_IN_TEXT` capability is active
        let sanitized_body = if caps.contains(ChannelCapabilities::NO_URLS_IN_TEXT) {
            sanitize_qq_official_urls(&req.response_text)
        } else {
            req.response_text.clone()
        };
        let sanitized_footer = if caps.contains(ChannelCapabilities::NO_URLS_IN_TEXT) {
            sanitize_qq_official_urls(&req.footer_info)
        } else {
            req.footer_info.clone()
        };

        let max_chars = if req.max_chars == 0 {
            DEFAULT_REPLY_MAX_CHARS
        } else {
            req.max_chars
        };
        let max_bytes = if req.max_bytes == 0 {
            DEFAULT_REPLY_MAX_BYTES
        } else {
            req.max_bytes
        };
        let can_forward =
            req.allow_forward && caps.contains(ChannelCapabilities::FORWARD_MSG_SEND);
        let use_forward =
            can_forward && should_use_forward_reply(&sanitized_body, &sanitized_footer, max_chars, max_bytes);

        let full_text = if sanitized_footer.is_empty() {
            sanitized_body.clone()
        } else {
            format!("{sanitized_body}\n\n{sanitized_footer}")
        };

        let mut outcome = if use_forward {
            self.send_via_forward_with_fallback(
                plugin,
                &req,
                target_id,
                is_group,
                &sanitized_body,
                &sanitized_footer,
                max_chars,
                max_bytes,
            )
            .await
        } else {
            self.send_plain_chunks(
                plugin,
                &req,
                target_id,
                is_group,
                &full_text,
                max_chars,
                max_bytes,
                "plain",
            )
            .await
        };

        // 1x neutral rewrite on content rejection (`ContentRejected`)
        if outcome.status == DeliveryStatus::ContentRejected
            && req.allow_rewrite_on_reject
            && let Some(client) = llm
        {
            info!(request_id = %req.request_id, "reply rejected by platform content filter; attempting 1x neutral rewrite");
            if let Some(rewritten) =
                rewrite_rejected_reply(client, &sanitized_body, ModelGroup::Flash, cancel.clone())
                    .await
            {
                let rewritten_clean = if caps.contains(ChannelCapabilities::NO_URLS_IN_TEXT) {
                    sanitize_qq_official_urls(&rewritten)
                } else {
                    rewritten
                };
                let retry_outcome = self
                    .send_plain_chunks(
                        plugin,
                        &req,
                        target_id,
                        is_group,
                        &rewritten_clean,
                        max_chars,
                        max_bytes,
                        "plain-rewrite",
                    )
                    .await;
                if retry_outcome.status == DeliveryStatus::Sent {
                    return DeliveryOutcome {
                        delivered_text: rewritten_clean,
                        should_save_history: true,
                        ..retry_outcome
                    };
                }
                outcome = retry_outcome;
            }
            // Still rejected -> send neutral fallback notice and DO NOT save rejection notice to history!
            let fallback_notice = "抱歉，刚才生成的回复触发了平台发送风控，未能成功发出。你可以换个表述再试一次。";
            let _ = self
                .send_plain_chunks(
                    plugin,
                    &req,
                    target_id,
                    is_group,
                    fallback_notice,
                    max_chars,
                    max_bytes,
                    "plain-reject-notice",
                )
                .await;
            outcome.should_save_history = false;
            return outcome;
        }

        // Capture sent message in group/direct logs if sent
        if outcome.status == DeliveryStatus::Sent {
            outcome.delivered_text = sanitized_body;
            outcome.should_save_history = true;
            self.capture_sent_text(plugin, &req, outcome.message_id.as_deref(), &full_text)
                .await;
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_via_forward_with_fallback(
        &self,
        plugin: &dyn ChannelPlugin,
        req: &SendReplyRequest,
        target_id: &str,
        is_group: bool,
        body: &str,
        footer: &str,
        max_chars: usize,
        max_bytes: usize,
    ) -> DeliveryOutcome {
        let content = if footer.is_empty() {
            format!("最终回复\n\n{body}")
        } else {
            format!("最终回复\n\n{body}\n\n{footer}")
        };
        let chunks = split_reply_text(&content, max_chars, max_bytes);
        let bot_id = plugin.bot_id();
        let nodes: Vec<ForwardNode> = chunks
            .iter()
            .enumerate()
            .map(|(i, chunk)| ForwardNode {
                sender_id: bot_id.clone(),
                sender_name: if i == 0 {
                    format!("{} 最终回复", req.ai_name)
                } else {
                    format!("{} 最终回复 {}", req.ai_name, i + 1)
                },
                timestamp: Some(Utc::now().timestamp()),
                segments: vec![MessageSegment::Text {
                    text: chunk.clone(),
                }],
            })
            .collect();

        let nodes_json = serde_json::to_string(&nodes).unwrap_or_default();
        let fwd_key = build_delivery_key(&DeliveryKeyParams {
            scope: "forward",
            request_id: &req.request_id,
            task_id: &req.task_id,
            target_id,
            method: "forward",
            segment_index: 0,
            message: &nodes_json,
            ..Default::default()
        });

        let (status, mid, raw, err, cached, persisted) = self
            .execute_idempotent(&fwd_key, || {
                plugin.send_forward(req.group_id.as_deref(), req.user_id.as_deref(), nodes.clone())
            })
            .await;

        if status == DeliveryStatus::Sent {
            // Capture outbound forward message for later quote hydration!
            if let (Some(gid), Some(msg_id)) = (req.group_id.as_deref(), mid.as_deref()) {
                let cache_key = format!("{gid}:{msg_id}");
                self.state
                    .put_outbound_forward(cache_key, nodes_json.clone())
                    .await;
                let _ = self
                    .db
                    .save_outbound_forward_message(gid, msg_id, &nodes_json, body, &json!([]))
                    .await;
            }
            return DeliveryOutcome {
                status,
                message_id: mid,
                raw_result: raw,
                error: String::new(),
                cached,
                persisted,
                method: "forward".into(),
                chunks_sent: nodes.len(),
                should_save_history: true,
                delivered_text: body.to_string(),
            };
        }

        // Redline #14: NEVER downgrade to plain chunks on `Transport` or `Ambiguous`!
        if matches!(status, DeliveryStatus::Transport | DeliveryStatus::Ambiguous) {
            warn!(
                request_id = %req.request_id,
                status = status.as_str(),
                error = %err,
                "forward delivery status is transport/ambiguous; refusing plain fallback to prevent duplicates"
            );
            return DeliveryOutcome {
                status,
                message_id: mid,
                raw_result: raw,
                error: err,
                cached,
                persisted,
                method: "failed".into(),
                chunks_sent: 0,
                should_save_history: false,
                delivered_text: String::new(),
            };
        }

        // Only `InvalidRequest`, `Unsupported`, or `ContentRejected` may fall back to plain chunks
        warn!(
            request_id = %req.request_id,
            status = status.as_str(),
            "forward delivery failed with safe-fallback status; downgrading to plain chunks"
        );
        let fallback_text = chunks.join("\n\n");
        let mut fb = self
            .send_plain_chunks(
                plugin,
                req,
                target_id,
                is_group,
                &fallback_text,
                FALLBACK_PLAIN_MAX_CHARS,
                max_bytes,
                "plain-fallback",
            )
            .await;
        if fb.status == DeliveryStatus::Sent {
            fb.method = "plain-fallback".into();
        }
        fb
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_plain_chunks(
        &self,
        plugin: &dyn ChannelPlugin,
        req: &SendReplyRequest,
        target_id: &str,
        is_group: bool,
        text: &str,
        max_chars: usize,
        max_bytes: usize,
        method: &str,
    ) -> DeliveryOutcome {
        let chunks = split_reply_text(text, max_chars, max_bytes);
        if chunks.is_empty() {
            return DeliveryOutcome {
                status: DeliveryStatus::Sent,
                message_id: None,
                raw_result: Value::Null,
                error: String::new(),
                cached: false,
                persisted: false,
                method: "empty".into(),
                chunks_sent: 0,
                should_save_history: false,
                delivered_text: String::new(),
            };
        }

        let caps = plugin.capabilities();
        let allow_quote_first = normalize_reply_quote(caps, is_group, req.quote_message_id.is_some());
        let mut last_mid = None;
        let mut last_raw = Value::Null;
        let mut any_cached = false;
        let mut any_persisted = false;

        for (idx, chunk) in chunks.iter().enumerate() {
            let chunk_key = build_delivery_key(&DeliveryKeyParams {
                scope: method,
                request_id: &req.request_id,
                task_id: &req.task_id,
                target_id,
                method,
                segment_index: idx,
                message: chunk,
                ..Default::default()
            });
            let quote = if allow_quote_first && idx == 0 {
                req.quote_message_id.clone()
            } else {
                None
            };
            let outbound = OutboundMessage {
                target_group_id: req.group_id.clone(),
                target_user_id: req.user_id.clone(),
                quote_message_id: quote,
                reply_context_token: req.reply_context_token.clone(),
                recall_after_seconds: None,
                segments: vec![MessageSegment::Text {
                    text: chunk.clone(),
                }],
            };

            let (status, mid, raw, err, cached, persisted) = self
                .execute_idempotent(&chunk_key, || plugin.send_message(outbound))
                .await;
            last_mid = mid;
            last_raw = raw;
            any_cached |= cached;
            any_persisted |= persisted;
            if status != DeliveryStatus::Sent {
                return DeliveryOutcome {
                    status,
                    message_id: last_mid,
                    raw_result: last_raw,
                    error: err,
                    cached: any_cached,
                    persisted: any_persisted,
                    method: method.into(),
                    chunks_sent: idx,
                    should_save_history: false,
                    delivered_text: String::new(),
                };
            }
        }

        DeliveryOutcome {
            status: DeliveryStatus::Sent,
            message_id: last_mid,
            raw_result: last_raw,
            error: String::new(),
            cached: any_cached,
            persisted: any_persisted,
            method: method.into(),
            chunks_sent: chunks.len(),
            should_save_history: true,
            delivered_text: text.to_string(),
        }
    }

    async fn capture_sent_text(
        &self,
        plugin: &dyn ChannelPlugin,
        req: &SendReplyRequest,
        message_id: Option<&str>,
        text: &str,
    ) {
        let Some(mid) = message_id.filter(|m| !m.is_empty()) else {
            return;
        };
        if let Some(gid) = req.group_id.as_deref().filter(|g| !g.is_empty()) {
            let _ = self
                .db
                .save_group_message_log(
                    gid,
                    mid,
                    None,
                    &plugin.bot_id(),
                    &req.ai_name,
                    text,
                    &json!([]),
                    None,
                    false,
                    true,
                )
                .await;
        } else if let Some(uid) = req.user_id.as_deref().filter(|u| !u.is_empty()) {
            let _ = self
                .db
                .save_direct_message_log(
                    uid,
                    None,
                    "private",
                    mid,
                    None,
                    &req.ai_name,
                    text,
                    &json!([]),
                )
                .await;
        }
    }
}
