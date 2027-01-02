use std::future::Future;
use std::sync::{Arc, Mutex};

use an0_config::ModelGroup;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::error_classify::ErrorScope;
use crate::media::GifMetadata;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmRequestType {
    Chat,
    Image,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageOutputFormat {
    Default,
    Gif,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineImage {
    pub mime_type: String,
    pub data_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_png_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gif_metadata: Option<GifMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallBlock {
    pub id: String,
    pub name: String,
    /// Preserve raw JSON string so malformed arguments can be diagnosed and self-healed by the tool layer.
    pub arguments_json: String,
    /// Passthrough provider-specific extension fields (e.g. Gemini `extra_content.google.thought_signature`),
    /// echoed back only within the same multi-step ReAct turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_extra: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultBlock {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named(String),
}

impl ToolChoice {
    pub fn to_openai_json(&self) -> Value {
        match self {
            Self::Auto => Value::String("auto".into()),
            Self::None => Value::String("none".into()),
            Self::Required => Value::String("required".into()),
            Self::Named(name) => serde_json::json!({
                "type": "function",
                "function": { "name": name }
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentPart {
    Text(String),
    Image(InlineImage),
    ToolCall(ToolCallBlock),
    ToolResult(ToolResultBlock),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurn {
    pub role: String,
    pub parts: Vec<ContentPart>,
    /// Optional reasoning/thought trace returned by reasoning models (e.g. DeepSeek-R1) within the
    /// same multi-step tool loop; never exposed to clients or persisted to conversation history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl ChatTurn {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            parts: vec![ContentPart::Text(text.into())],
            reasoning_content: None,
        }
    }
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            parts: vec![ContentPart::Text(text.into())],
            reasoning_content: None,
        }
    }
    pub fn model(text: impl Into<String>) -> Self {
        Self {
            role: "model".into(),
            parts: vec![ContentPart::Text(text.into())],
            reasoning_content: None,
        }
    }
    pub fn new(role: impl Into<String>, parts: Vec<ContentPart>) -> Self {
        Self { role: role.into(), parts, reasoning_content: None }
    }
    pub fn assistant_with_tool_calls(
        text: Option<String>,
        tool_calls: Vec<ToolCallBlock>,
        reasoning_content: Option<String>,
    ) -> Self {
        let mut parts = Vec::with_capacity(tool_calls.len() + usize::from(text.is_some()));
        if let Some(t) = text
            && !t.is_empty()
        {
            parts.push(ContentPart::Text(t));
        }
        for tc in tool_calls {
            parts.push(ContentPart::ToolCall(tc));
        }
        Self { role: "assistant".into(), parts, reasoning_content }
    }
    pub fn tool_result(block: ToolResultBlock) -> Self {
        Self {
            role: "tool".into(),
            parts: vec![ContentPart::ToolResult(block)],
            reasoning_content: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

impl TokenUsage {
    /// Normalize upstream OpenAI/Gemini usage structures.
    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let get_u64 = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| obj.get(*k).and_then(Value::as_u64))
        };
        let mut prompt = get_u64(&["prompt_tokens", "input_tokens"]);
        let mut completion = get_u64(&["completion_tokens", "output_tokens", "image_tokens"]);
        let mut total = get_u64(&["total_tokens"]);
        if prompt.is_none()
            && let (Some(t), Some(c)) = (total, completion)
        {
            prompt = Some(t.saturating_sub(c));
        }
        if completion.is_none()
            && let (Some(t), Some(p)) = (total, prompt)
        {
            completion = Some(t.saturating_sub(p));
        }
        if total.is_none()
            && let (Some(p), Some(c)) = (prompt, completion)
        {
            total = Some(p + c);
        }
        let reasoning = obj
            .get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| {
                obj.get("output_tokens_details")
                    .and_then(|d| d.get("reasoning_tokens"))
                    .and_then(Value::as_u64)
            })
            .or_else(|| get_u64(&["reasoning_tokens", "thoughtsTokenCount"]));

        if prompt.is_none() && completion.is_none() && total.is_none() {
            return None;
        }
        Some(Self {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
            reasoning_tokens: reasoning,
        })
    }
}

#[derive(Debug, Clone)]
pub struct FailoverEvent {
    pub stage: String,
    pub from_provider: String,
    pub from_model: String,
    pub to_provider: String,
    pub to_model: String,
    pub reason: String,
    pub scope: ErrorScope,
    /// Fixed vs legacy JS bug: forwards the real upstream HTTP status when available.
    pub http_status: Option<u16>,
    pub elapsed_ms: u64,
}

pub type FailoverCallback = Arc<dyn Fn(FailoverEvent) + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct UsageSnapshot {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub calls: u32,
    pub missing_usage_calls: u32,
    pub prompt_reported_calls: u32,
    pub completion_reported_calls: u32,
}

#[derive(Default)]
struct UsageInner {
    snapshot: UsageSnapshot,
    on_failover: Option<FailoverCallback>,
}

#[derive(Clone, Default)]
pub struct UsageTracker {
    inner: Arc<Mutex<UsageInner>>,
}

impl UsageTracker {
    pub fn new(on_failover: Option<FailoverCallback>) -> Self {
        Self { inner: Arc::new(Mutex::new(UsageInner { snapshot: UsageSnapshot::default(), on_failover })) }
    }

    pub fn record_success(&self, usage: Option<&TokenUsage>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot.calls += 1;
        match usage {
            Some(u) if u.prompt_tokens.is_some() || u.completion_tokens.is_some() => {
                if let Some(p) = u.prompt_tokens {
                    guard.snapshot.prompt_tokens += p;
                    guard.snapshot.prompt_reported_calls += 1;
                }
                if let Some(c) = u.completion_tokens {
                    guard.snapshot.completion_tokens += c;
                    guard.snapshot.completion_reported_calls += 1;
                }
                guard.snapshot.total_tokens =
                    guard.snapshot.prompt_tokens + guard.snapshot.completion_tokens;
            }
            _ => {
                guard.snapshot.missing_usage_calls += 1;
            }
        }
    }

    pub fn emit_failover(&self, event: FailoverEvent) {
        let cb = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.on_failover.clone()
        };
        if let Some(cb) = cb {
            cb(event);
        }
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).snapshot.clone()
    }
}

tokio::task_local! {
    static ACTIVE_USAGE_TRACKER: UsageTracker;
}

pub async fn with_usage_tracking<F>(tracker: UsageTracker, fut: F) -> F::Output
where
    F: Future,
{
    ACTIVE_USAGE_TRACKER.scope(tracker, fut).await
}

pub fn current_usage_tracker() -> Option<UsageTracker> {
    ACTIVE_USAGE_TRACKER.try_with(Clone::clone).ok()
}

/// Callback sink invoked incrementally as visible assistant text deltas arrive over SSE.
#[derive(Clone)]
pub struct StreamDeltaSink(Arc<dyn Fn(&str) + Send + Sync>);

impl StreamDeltaSink {
    pub fn new(f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn emit(&self, delta: &str) {
        if !delta.is_empty() {
            (self.0)(delta);
        }
    }
}

impl std::fmt::Debug for StreamDeltaSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StreamDeltaSink(..)")
    }
}

#[derive(Debug, Clone)]
pub enum LlmTelemetryEvent {
    CooldownTriggered {
        stage: String,
        provider_id: String,
        provider_name: String,
        model_id: String,
        scope: ErrorScope,
        quota_exhausted: bool,
        cooldown_secs: u64,
        http_status: Option<u16>,
        reason: String,
    },
    PoolExhausted {
        stage: String,
        model_group: String,
        attempts: usize,
        candidate_count: usize,
        stopped_by_budget: bool,
        summary: String,
    },
}

pub type LlmTelemetryCallback = Arc<dyn Fn(LlmTelemetryEvent) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct LlmRequestOptions {
    pub request_type: LlmRequestType,
    pub model_group: ModelGroup,
    pub max_tokens: u32,
    pub stage: String,
    pub request_id: Option<String>,
    pub max_attempts: Option<usize>,
    pub response_format_json: bool,
    pub image_output_format: ImageOutputFormat,
    pub suppress_error_details: bool,
    pub stream_delta: Option<StreamDeltaSink>,
    /// OpenAI-compatible function tool schemas (`[{ "type": "function", "function": {...} }]`).
    pub tools: Vec<Value>,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub cancel: CancellationToken,
}

impl Default for LlmRequestOptions {
    fn default() -> Self {
        Self {
            request_type: LlmRequestType::Chat,
            model_group: ModelGroup::Flash,
            max_tokens: 4096,
            stage: "chat".to_string(),
            request_id: None,
            max_attempts: None,
            response_format_json: false,
            image_output_format: ImageOutputFormat::Default,
            suppress_error_details: false,
            stream_delta: None,
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            cancel: CancellationToken::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LlmResponse {
    pub data: String,
    pub model_id: String,
    pub provider_id: String,
    pub finish_reason: Option<String>,
    pub usage: Option<TokenUsage>,
    pub elapsed_ms: u64,
    pub tool_calls: Vec<ToolCallBlock>,
    pub reasoning_content: Option<String>,
}

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("AGENT_CANCELLED")]
    Cancelled,
    #[error("gif_output_unsupported: {0}")]
    GifOutputUnsupported(String),
    #[error("no_available_models: {0}")]
    NoAvailableModels(String),
    #[error("context_length_exceeded: {0}")]
    ContextLengthExceeded(String),
    #[error("{0}")]
    RequestFailed(String),
}
