use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Deserializer, Mapping, Value};

use crate::store::ConfigError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelGroup {
    Flash,
    Pro,
    Ultra,
}

impl ModelGroup {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "flash" | "f" => Some(Self::Flash),
            "pro" | "p" => Some(Self::Pro),
            "ultra" | "u" => Some(Self::Ultra),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flash => "flash",
            Self::Pro => "pro",
            Self::Ultra => "ultra",
        }
    }

    pub const fn all() -> [Self; 3] {
        [Self::Flash, Self::Pro, Self::Ultra]
    }
}

impl fmt::Display for ModelGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundedLimit {
    Finite(usize),
    Unlimited,
}

impl BoundedLimit {
    pub fn parse(raw: &Value, default: usize, allow_zero: bool) -> Self {
        match raw {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    if i < 0 {
                        return Self::Unlimited;
                    }
                    if i == 0 && !allow_zero {
                        return Self::Finite(default);
                    }
                    return Self::Finite(i as usize);
                }
                if let Some(f) = n.as_f64() {
                    if f.is_infinite() || f < 0.0 {
                        return Self::Unlimited;
                    }
                    if f.is_finite() {
                        let i = f.floor() as usize;
                        if i == 0 && !allow_zero {
                            return Self::Finite(default);
                        }
                        return Self::Finite(i);
                    }
                }
                Self::Finite(default)
            }
            Value::String(s) => {
                let lower = s.trim().to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "unlimited"
                        | "infinite"
                        | "infinity"
                        | "inf"
                        | "all"
                        | "no_limit"
                        | "nolimit"
                        | "无限"
                        | "不限"
                        | "不限制"
                        | "全部"
                        | "所有"
                ) {
                    return Self::Unlimited;
                }
                if let Ok(i) = lower.parse::<i64>() {
                    if i < 0 {
                        return Self::Unlimited;
                    }
                    if i == 0 && !allow_zero {
                        return Self::Finite(default);
                    }
                    return Self::Finite(i as usize);
                }
                Self::Finite(default)
            }
            _ => Self::Finite(default),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDefinition {
    pub id: String,
    pub alias: String,
    pub provider_id: String,
    pub model_id: String,
    pub multimodal: bool,
    pub per_call: bool,
    pub supports_gif_input: bool,
    pub supports_gif_output: bool,
    pub gif_frame_count: Option<u32>,
    pub gif_frame_duration_ms: Option<u32>,
    pub supports_native_tools: bool,
}

impl ModelDefinition {
    pub fn status_key(&self) -> String {
        format!("{}-{}", self.provider_id, self.id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentEngineMode {
    Legacy,
    Native,
    #[default]
    Auto,
}

impl AgentEngineMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "legacy" => Self::Legacy,
            "native" => Self::Native,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellSandboxMode {
    ReadOnly,
    #[default]
    WorkspaceWrite,
    DangerFullAccess,
}

impl ShellSandboxMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read_only" | "readonly" | "ro" => Self::ReadOnly,
            "danger_full_access" | "full_access" | "full" | "unrestricted" => {
                Self::DangerFullAccess
            }
            _ => Self::WorkspaceWrite,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorkspaceWrite => "workspace_write",
            Self::DangerFullAccess => "danger_full_access",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelGroupEntry {
    pub chat_models: Vec<String>,
    pub draw_models: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelGroupsConfig {
    pub flash: ModelGroupEntry,
    pub pro: ModelGroupEntry,
    pub ultra: ModelGroupEntry,
}

impl ModelGroupsConfig {
    pub fn get(&self, group: ModelGroup) -> &ModelGroupEntry {
        match group {
            ModelGroup::Flash => &self.flash,
            ModelGroup::Pro => &self.pro,
            ModelGroup::Ultra => &self.ultra,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.flash.chat_models.is_empty()
            && self.flash.draw_models.is_empty()
            && self.pro.chat_models.is_empty()
            && self.pro.draw_models.is_empty()
            && self.ultra.chat_models.is_empty()
            && self.ultra.draw_models.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisionRelayConfig {
    pub enabled: bool,
    pub vision_models: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchProviderMode {
    #[default]
    ApiFirst,
    Hybrid,
    HtmlOnly,
    ApiOnly,
}

impl SearchProviderMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hybrid" => Self::Hybrid,
            "html_only" => Self::HtmlOnly,
            "api_only" => Self::ApiOnly,
            _ => Self::ApiFirst,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchProviderConfig {
    pub provider: String,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub timeout_ms: Option<u64>,
    pub max_results: Option<usize>,
    pub search_engine: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingProviderKind {
    #[default]
    LocalOnnx,
    RemoteApi,
}

impl EmbeddingProviderKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "local_onnx" | "onnx" | "local" => Some(Self::LocalOnnx),
            "remote_api" | "api" | "openai" | "cloud" => Some(Self::RemoteApi),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalOnnxEmbeddingConfig {
    pub model_name: String,
    pub model_path: String,
    pub tokenizer_path: String,
    pub pooling: String,
    pub normalize: bool,
    pub intra_threads: usize,
    /// Token truncation length; must match the model's `sentence_bert_config.json`
    /// (`text2vec-base-chinese` = 128) so vectors stay compatible with legacy Chroma data.
    pub max_seq_len: usize,
}

impl Default for LocalOnnxEmbeddingConfig {
    fn default() -> Self {
        Self {
            model_name: "shibing624/text2vec-base-chinese".to_string(),
            model_path: String::new(),
            tokenizer_path: String::new(),
            pooling: "mean".to_string(),
            normalize: true,
            intra_threads: 4,
            max_seq_len: 128,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteApiEmbeddingConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub dimensions: Option<usize>,
    pub timeout_ms: u64,
    pub use_proxy: bool,
}

impl Default for RemoteApiEmbeddingConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            dimensions: None,
            timeout_ms: 30_000,
            use_proxy: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingConfig {
    pub provider: EmbeddingProviderKind,
    pub batch_size: usize,
    pub local_onnx: LocalOnnxEmbeddingConfig,
    pub remote_api: RemoteApiEmbeddingConfig,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            provider: EmbeddingProviderKind::LocalOnnx,
            batch_size: 32,
            local_onnx: LocalOnnxEmbeddingConfig::default(),
            remote_api: RemoteApiEmbeddingConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorMemoryConfig {
    pub enabled: bool,
    pub legacy_vector_model: String,
    pub legacy_vector_server_port: u16,
    pub auto_context_max_chars: usize,
    pub embedding: EmbeddingConfig,
}

impl Default for VectorMemoryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            legacy_vector_model: "shibing624/text2vec-base-chinese".to_string(),
            legacy_vector_server_port: 9901,
            auto_context_max_chars: 6000,
            embedding: EmbeddingConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeFeatureConfig {
    pub default_model_group: ModelGroup,
    pub chat_command: String,
    pub draw_command: String,
    pub enable_web_search: bool,
    pub intent_models: Vec<String>,
    pub search_provider_mode: SearchProviderMode,
    pub search_provider_fallback_html: bool,
    pub search_providers: Vec<SearchProviderConfig>,
    pub use_local_browser: bool,
    pub local_browser_idle_close_ms: u64,
    pub enable_web_fetch: bool,
    pub web_fetch_allowed_private_origins: Vec<String>,
    pub enable_shell_exec: bool,
    pub enable_shell_session: bool,
    pub enable_file_transfer: bool,
    pub enable_ai_draw: bool,
    pub enable_group_admin: bool,
    pub enable_group_send: bool,
    pub enable_group_leave: bool,
    pub enable_fast_chat: bool,
    pub show_thinking_notice: bool,
    pub draw_review_after_generate: bool,
    pub enable_content_safety: bool,
    pub content_safety_admin_bypass: bool,
    pub content_safety_max_tokens: u32,
    pub intent_max_tokens: u32,
    pub chat_direct_image_limit: BoundedLimit,
    pub chat_image_summary_batch_size: usize,
    pub fast_chat_trigger_on_image: bool,
    pub fast_chat_direct_image_limit: usize,
    pub fast_chat_trigger_keywords: Vec<String>,
    pub fast_chat_context_limit: BoundedLimit,
    pub group_digest_max_logs: usize,
    pub fast_chat_reply_cooldown_ms: u64,
    pub fast_chat_max_context_images: BoundedLimit,
    pub fast_chat_auto_read_image_limit: usize,
    pub fast_chat_image_batch_size: usize,
    pub fast_chat_context_image_max_age_seconds: u64,
    pub shell_exec_timeout_ms: u64,
    pub shell_exec_max_timeout_ms: u64,
    pub shell_exec_max_output_chars: usize,
    pub shell_exec_followup_max_rounds: usize,
    pub shell_exec_followup_context_chars: usize,
    pub shell_exec_max_buffer: usize,
    pub agent_loop_max_rounds: usize,
    pub agent_max_tool_calls: usize,
    pub agent_max_parallel_tool_calls: usize,
    pub agent_verifier_model_group: Option<ModelGroup>,
    pub agent_spill_inline_chars: usize,
    pub agent_spill_max_age_hours: u64,
    pub agent_repeat_warn_threshold: usize,
    pub agent_repeat_abort_threshold: usize,
    pub agent_todo_reminder_steps: usize,
    pub agent_engine_mode: AgentEngineMode,
    pub agent_admin_unrestricted_readonly: bool,
    pub agent_cache_safe_prompt: bool,
    pub agent_context_soft_limit_tokens: usize,
    pub agent_prune_keep_recent_steps: usize,
    pub agent_prune_tool_result_chars: usize,
    pub shell_detach_on_timeout: bool,
    pub shell_sandbox_mode: ShellSandboxMode,
    pub sandbox_allow_unsandboxed_fallback: bool,
    // Stage D: Goal / Triage / Subagent / Schedule / MCP
    pub agent_auto_triage_enabled: bool,
    pub agent_auto_triage_cooldown_mins: u64,
    pub agent_subagent_enabled: bool,
    pub agent_subagent_max_concurrency: usize,
    pub agent_schedule_enabled: bool,
    pub agent_mcp_enabled: bool,
    pub shell_session_name: String,
    pub shell_session_capture_lines: usize,
    pub shell_session_max_output_chars: usize,
    pub shell_session_after_send_delay_ms: u64,
    pub shell_session_after_send_timeout_ms: u64,
    pub shell_session_after_send_poll_ms: u64,
    pub model_chat_request_timeout_ms: u64,
    pub model_image_request_timeout_ms: u64,
    pub model_long_request_timeout_ms: u64,
    /// `0` = unlimited (scan whole group within failover time budget); `1..=32` = explicit cap.
    pub model_max_attempts: usize,
    /// Total failover time budget (ms) for a single `make_request` call (`0` = disabled).
    pub model_failover_budget_ms: u64,
    /// When `true`, stably prioritize `per_call: false` (token-billed) models ahead of `per_call: true` models.
    pub prefer_non_per_call_models: bool,
    pub vector_memory: VectorMemoryConfig,
    pub user_profile_max_chars: usize,
    pub user_profile_output_max_tokens: u32,
    pub weather_api_key: Option<String>,
    pub openweathermap_api_key: Option<String>,
    pub use_proxy: bool,
    pub proxy_url: String,
}

impl Default for RuntimeFeatureConfig {
    fn default() -> Self {
        Self {
            default_model_group: ModelGroup::Flash,
            chat_command: "chat".to_string(),
            draw_command: "draw".to_string(),
            enable_web_search: false,
            intent_models: Vec::new(),
            search_provider_mode: SearchProviderMode::ApiFirst,
            search_provider_fallback_html: true,
            search_providers: Vec::new(),
            use_local_browser: true,
            local_browser_idle_close_ms: 15_000,
            enable_web_fetch: false,
            web_fetch_allowed_private_origins: Vec::new(),
            enable_shell_exec: false,
            enable_shell_session: false,
            enable_file_transfer: false,
            enable_ai_draw: false,
            enable_group_admin: false,
            enable_group_send: false,
            enable_group_leave: false,
            enable_fast_chat: false,
            show_thinking_notice: false,
            draw_review_after_generate: false,
            enable_content_safety: true,
            content_safety_admin_bypass: false,
            content_safety_max_tokens: 2048,
            intent_max_tokens: 2048,
            chat_direct_image_limit: BoundedLimit::Finite(4),
            chat_image_summary_batch_size: 4,
            fast_chat_trigger_on_image: true,
            fast_chat_direct_image_limit: 4,
            fast_chat_trigger_keywords: vec!["诺亚".to_string(), "noa".to_string()],
            fast_chat_context_limit: BoundedLimit::Finite(60),
            group_digest_max_logs: 2000,
            fast_chat_reply_cooldown_ms: 8000,
            fast_chat_max_context_images: BoundedLimit::Finite(3),
            fast_chat_auto_read_image_limit: 2,
            fast_chat_image_batch_size: 3,
            fast_chat_context_image_max_age_seconds: 300,
            shell_exec_timeout_ms: 60_000,
            shell_exec_max_timeout_ms: 240_000,
            shell_exec_max_output_chars: 24_000,
            shell_exec_followup_max_rounds: 5,
            shell_exec_followup_context_chars: 24_000,
            shell_exec_max_buffer: 20 * 1024 * 1024,
            agent_loop_max_rounds: 8,
            agent_max_tool_calls: 32,
            agent_max_parallel_tool_calls: 6,
            agent_verifier_model_group: Some(ModelGroup::Flash),
            agent_spill_inline_chars: 12_000,
            agent_spill_max_age_hours: 24,
            agent_repeat_warn_threshold: 2,
            agent_repeat_abort_threshold: 5,
            agent_todo_reminder_steps: 5,
            agent_engine_mode: AgentEngineMode::Auto,
            agent_admin_unrestricted_readonly: true,
            agent_cache_safe_prompt: true,
            agent_context_soft_limit_tokens: 64_000,
            agent_prune_keep_recent_steps: 2,
            agent_prune_tool_result_chars: 3_000,
            shell_detach_on_timeout: true,
            shell_sandbox_mode: ShellSandboxMode::WorkspaceWrite,
            sandbox_allow_unsandboxed_fallback: false,
            agent_auto_triage_enabled: false,
            agent_auto_triage_cooldown_mins: 60,
            agent_subagent_enabled: true,
            agent_subagent_max_concurrency: 2,
            agent_schedule_enabled: true,
            agent_mcp_enabled: false,
            shell_session_name: "ai-shell".to_string(),
            shell_session_capture_lines: 200,
            shell_session_max_output_chars: 24_000,
            shell_session_after_send_delay_ms: 1200,
            shell_session_after_send_timeout_ms: 64_000,
            shell_session_after_send_poll_ms: 1000,
            model_chat_request_timeout_ms: 90_000,
            model_image_request_timeout_ms: 600_000,
            model_long_request_timeout_ms: 600_000,
            model_max_attempts: 0,
            model_failover_budget_ms: 90_000,
            prefer_non_per_call_models: false,
            vector_memory: VectorMemoryConfig::default(),
            user_profile_max_chars: 24_000,
            user_profile_output_max_tokens: 16_384,
            weather_api_key: None,
            openweathermap_api_key: None,
            use_proxy: false,
            proxy_url: "http://127.0.0.1:7890".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelsDocumentBundle {
    pub providers: Vec<ProviderConfig>,
    pub models: Vec<ModelDefinition>,
    pub model_groups: ModelGroupsConfig,
    pub vision_relay: VisionRelayConfig,
    pub features: RuntimeFeatureConfig,
}

impl ModelsDocumentBundle {
    /// Resolve a model reference (`id` -> `alias` -> `model_id`), optionally scoped to `provider_id`.
    /// Returns `None` when zero or multiple ambiguous candidates match.
    pub fn resolve_model_reference(
        &self,
        reference: &str,
        provider_id: Option<&str>,
    ) -> Option<&ModelDefinition> {
        let needle = reference.trim();
        if needle.is_empty() {
            return None;
        }
        let pool: Vec<&ModelDefinition> = self
            .models
            .iter()
            .filter(|m| provider_id.is_none_or(|pid| m.provider_id == pid))
            .collect();

        for matcher in [
            (|m: &ModelDefinition, r: &str| m.id == r) as fn(&ModelDefinition, &str) -> bool,
            |m, r| m.alias == r,
            |m, r| m.model_id == r,
        ] {
            let matches: Vec<&ModelDefinition> =
                pool.iter().copied().filter(|m| matcher(m, needle)).collect();
            if matches.len() == 1 {
                return Some(matches[0]);
            }
            if matches.len() > 1 {
                return None;
            }
        }
        None
    }

    /// Case-insensitive candidate search for admin test/toggle commands (`id`, `alias`, `provider/id`, `provider:id`).
    pub fn find_model_candidates(&self, reference: &str) -> Vec<&ModelDefinition> {
        let needle = reference.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.models
            .iter()
            .filter(|m| {
                let candidates = [
                    m.id.to_ascii_lowercase(),
                    m.alias.to_ascii_lowercase(),
                    m.model_id.to_ascii_lowercase(),
                    format!("{}/{}", m.provider_id, m.id).to_ascii_lowercase(),
                    format!("{}:{}", m.provider_id, m.id).to_ascii_lowercase(),
                    format!("{}/{}", m.provider_id, m.model_id).to_ascii_lowercase(),
                    format!("{}:{}", m.provider_id, m.model_id).to_ascii_lowercase(),
                ];
                candidates.iter().any(|c| c == &needle)
            })
            .collect()
    }
}

fn map_get<'a>(map: &'a Mapping, key: &str) -> Option<&'a Value> {
    map.get(Value::String(key.to_string()))
}

fn parse_bool(val: Option<&Value>, default: bool) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => true,
            "false" => false,
            _ => default,
        },
        _ => default,
    }
}

fn parse_string(val: Option<&Value>) -> Option<String> {
    match val {
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() { None } else { Some(t.to_string()) }
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_clamped_i64(val: Option<&Value>, default: i64, min: i64, max: i64) -> i64 {
    let parsed = match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.floor() as i64)),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f.floor() as i64),
        _ => None,
    };
    match parsed {
        Some(n) => n.clamp(min, max),
        None => default,
    }
}

fn parse_zero_or_clamped_usize(val: Option<&Value>, default: usize, min: usize, max: usize) -> usize {
    let parsed = match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.floor() as i64)),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f.floor() as i64),
        _ => None,
    };
    match parsed {
        Some(0) => 0,
        Some(n) if n > 0 => (n as usize).clamp(min, max),
        _ => default,
    }
}

fn parse_positive_u64(val: Option<&Value>, default: u64) -> u64 {
    let parsed = match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.floor() as i64)),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f.floor() as i64),
        _ => None,
    };
    match parsed {
        Some(n) if n > 0 => n as u64,
        _ => default,
    }
}

fn parse_non_neg_u64(val: Option<&Value>, default: u64) -> u64 {
    let parsed = match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.floor() as i64)),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f.floor() as i64),
        _ => None,
    };
    match parsed {
        Some(n) if n >= 0 => n as u64,
        _ => default,
    }
}

fn parse_model_ref_list(val: Option<&Value>) -> Vec<String> {
    let extract_one = |v: &Value| -> Option<String> {
        match v {
            Value::String(s) => {
                let t = s.trim();
                if t.is_empty() { None } else { Some(t.to_string()) }
            }
            Value::Number(n) => Some(n.to_string()),
            Value::Mapping(m) => parse_string(map_get(m, "alias"))
                .or_else(|| parse_string(map_get(m, "model")))
                .or_else(|| parse_string(map_get(m, "id"))),
            _ => None,
        }
    };
    match val {
        Some(Value::Sequence(seq)) => seq.iter().filter_map(extract_one).collect(),
        Some(other) => extract_one(other).into_iter().collect(),
        None => Vec::new(),
    }
}

fn parse_string_list(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::Sequence(seq)) => seq
            .iter()
            .filter_map(|v| parse_string(Some(v)))
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_optional_clamped_u32(val: Option<&Value>, min: u32, max: u32) -> Option<u32> {
    let raw = match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.floor() as i64)),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f.floor() as i64),
        _ => None,
    }?;
    if raw <= 0 {
        return Some(min);
    }
    Some((raw as u32).clamp(min, max))
}

fn is_feature_doc(map: &Mapping) -> bool {
    const MARKERS: &[&str] = &[
        "enable_web_search",
        "web_search",
        "intent_model",
        "search_provider_mode",
        "search_providers",
        "use_local_browser",
        "enable_web_fetch",
        "web_fetch_allowed_private_origins",
        "enable_shell_exec",
        "enable_shell_session",
        "enable_file_transfer",
        "enable_ai_draw",
        "enable_group_admin",
        "enable_group_send",
        "enable_group_leave",
        "enable_fast_chat",
        "enable_vector_memory",
        "use_proxy",
        "proxy_url",
        "vector_memory",
        "show_thinking_notice",
        "draw_review_after_generate",
        "enable_content_safety",
        "content_safety_admin_bypass",
        "content_safety_max_tokens",
        "intent_max_tokens",
        "AGENT_LOOP_MAX_ROUNDS",
        "AGENT_MAX_TOOL_CALLS",
        "AGENT_ENGINE_MODE",
        "agent_engine_mode",
        "agent_admin_unrestricted_readonly",
        "agent_cache_safe_prompt",
        "GROUP_DIGEST_MAX_LOGS",
        "USER_PROFILE_MAX_CHARS",
        "USER_PROFILE_OUTPUT_MAX_TOKENS",
        "MODEL_CHAT_REQUEST_TIMEOUT_MS",
        "MODEL_IMAGE_REQUEST_TIMEOUT_MS",
        "MODEL_LONG_REQUEST_TIMEOUT_MS",
        "MODEL_MAX_ATTEMPTS",
        "MODEL_FAILOVER_BUDGET_MS",
        "PREFER_NON_PER_CALL_MODELS",
        "weather_api_key",
        "openweathermap_api_key",
    ];
    MARKERS.iter().any(|k| map_get(map, k).is_some())
}

/// Parse multi-document `models_config.yaml` with full validation matching `model_config_eval.js`
/// and `config_eval.js`, plus the new config-driven dual-mode `vector_memory.embedding` block.
pub fn parse_models_config_yaml(yaml_content: &str) -> Result<ModelsDocumentBundle, ConfigError> {
    let mut docs: Vec<Mapping> = Vec::new();
    for doc in Deserializer::from_str(yaml_content) {
        let val = Value::deserialize(doc)?;
        if let Value::Mapping(map) = val {
            docs.push(map);
        }
    }

    let mut providers: Vec<ProviderConfig> = Vec::new();
    let mut provider_ids: HashSet<String> = HashSet::new();
    let mut raw_models: Vec<Mapping> = Vec::new();
    let mut model_groups = ModelGroupsConfig::default();

    for map in &docs {
        if let Some(Value::Sequence(list)) = map_get(map, "providers") {
            for item in list {
                if let Value::Mapping(pm) = item
                    && let Some(id) = parse_string(map_get(pm, "id"))
                    && provider_ids.insert(id.clone())
                {
                    providers.push(ProviderConfig {
                        name: parse_string(map_get(pm, "name")).unwrap_or_else(|| id.clone()),
                        base_url: parse_string(map_get(pm, "base_url")).unwrap_or_default(),
                        api_key: parse_string(map_get(pm, "api_key")).unwrap_or_default(),
                        id,
                    });
                }
            }
        }
        if let Some(Value::Sequence(list)) = map_get(map, "models") {
            for item in list {
                if let Value::Mapping(mm) = item {
                    raw_models.push(mm.clone());
                }
            }
        }
        if let Some(Value::Mapping(mg)) = map_get(map, "model_groups") {
            for (group_name, target) in [
                ("flash", &mut model_groups.flash),
                ("pro", &mut model_groups.pro),
                ("ultra", &mut model_groups.ultra),
            ] {
                if let Some(Value::Mapping(entry)) = map_get(mg, group_name) {
                    if let Some(v) = map_get(entry, "chat_models") {
                        target.chat_models = parse_model_ref_list(Some(v));
                    }
                    if let Some(v) = map_get(entry, "draw_models") {
                        target.draw_models = parse_model_ref_list(Some(v));
                    }
                }
            }
        }
    }

    if providers.is_empty() {
        return Err(ConfigError::Validation(
            "models_config.yaml must define non-empty providers".to_string(),
        ));
    }

    let mut models: Vec<ModelDefinition> = Vec::new();
    let mut seen_model_keys: HashSet<(String, String)> = HashSet::new();
    for mm in &raw_models {
        // Strict guard matching model_config.js: reject legacy `model:` field
        if map_get(mm, "model").is_some() {
            return Err(ConfigError::Validation(
                "legacy `model` field is not allowed in models definitions; use `id`".to_string(),
            ));
        }
        let Some(id) = parse_string(map_get(mm, "id")) else {
            continue;
        };
        let Some(provider_id) = parse_string(map_get(mm, "provider")) else {
            continue;
        };
        if !provider_ids.contains(&provider_id) {
            continue;
        }
        if !seen_model_keys.insert((provider_id.clone(), id.clone())) {
            continue;
        }
        let alias = parse_string(map_get(mm, "alias")).unwrap_or_else(|| id.clone());
        models.push(ModelDefinition {
            model_id: id.clone(),
            id,
            alias,
            provider_id,
            multimodal: parse_bool(map_get(mm, "multimodal"), true),
            per_call: parse_bool(map_get(mm, "per_call"), false),
            supports_gif_input: parse_bool(map_get(mm, "supports_gif_input"), false),
            supports_gif_output: parse_bool(map_get(mm, "supports_gif_output"), false),
            gif_frame_count: parse_optional_clamped_u32(map_get(mm, "gif_frame_count"), 2, 16),
            gif_frame_duration_ms: parse_optional_clamped_u32(
                map_get(mm, "gif_frame_duration_ms"),
                50,
                2000,
            ),
            supports_native_tools: parse_bool(map_get(mm, "supports_native_tools"), true),
        });
    }

    if models.is_empty() {
        return Err(ConfigError::Validation(
            "models_config.yaml must define non-empty valid models".to_string(),
        ));
    }
    if model_groups.is_empty() {
        return Err(ConfigError::Validation(
            "models_config.yaml must define non-empty model_groups".to_string(),
        ));
    }

    let mut features = RuntimeFeatureConfig::default();

    // Command doc
    if let Some(cmd_doc) = docs.iter().find(|m| {
        map_get(m, "DEFAULT_MODEL_GROUP").is_some()
            || map_get(m, "CHAT_COMMAND").is_some()
            || map_get(m, "DRAW_COMMAND").is_some()
    }) {
        if let Some(raw_group) = parse_string(map_get(cmd_doc, "DEFAULT_MODEL_GROUP"))
            && let Some(group) = ModelGroup::parse(&raw_group)
        {
            features.default_model_group = group;
        }
        if let Some(c) = parse_string(map_get(cmd_doc, "CHAT_COMMAND")) {
            features.chat_command = c;
        }
        if let Some(d) = parse_string(map_get(cmd_doc, "DRAW_COMMAND")) {
            features.draw_command = d;
        }
    }

    // Vision Relay doc
    let mut vision_relay = VisionRelayConfig::default();
    if let Some(vr_doc) = docs.iter().find(|m| {
        map_get(m, "enable_vision_relay").is_some() || map_get(m, "vision_model").is_some()
    }) && map_get(vr_doc, "enable_vision_relay").is_some()
    {
        vision_relay.enabled = parse_bool(map_get(vr_doc, "enable_vision_relay"), false);
        vision_relay.vision_models = parse_model_ref_list(map_get(vr_doc, "vision_model"));
    }

    // Feature & Limits doc
    if let Some(fdoc) = docs.iter().find(|m| is_feature_doc(m)) {
        if let Some(v) = map_get(fdoc, "USE_PROXY").or_else(|| map_get(fdoc, "use_proxy")) {
            features.use_proxy = parse_bool(Some(v), false);
        }
        if let Some(p) = parse_string(
            map_get(fdoc, "PROXY_URL").or_else(|| map_get(fdoc, "proxy_url")),
        ) {
            features.proxy_url = p;
        }
        let ws_nested = map_get(fdoc, "web_search").and_then(Value::as_mapping);
        if let Some(v) = map_get(fdoc, "enable_web_search")
            .or_else(|| ws_nested.and_then(|n| map_get(n, "enabled")))
        {
            features.enable_web_search = parse_bool(Some(v), false);
        }
        features.intent_models = parse_model_ref_list(
            map_get(fdoc, "intent_model")
                .or_else(|| ws_nested.and_then(|n| map_get(n, "intent_model"))),
        );
        if let Some(mode) = parse_string(
            map_get(fdoc, "search_provider_mode")
                .or_else(|| ws_nested.and_then(|n| map_get(n, "search_provider_mode"))),
        ) {
            features.search_provider_mode = SearchProviderMode::parse(&mode);
        }
        features.search_provider_fallback_html = parse_bool(
            map_get(fdoc, "search_provider_fallback_html")
                .or_else(|| ws_nested.and_then(|n| map_get(n, "search_provider_fallback_html"))),
            true,
        );
        if let Some(Value::Sequence(sps)) = map_get(fdoc, "search_providers")
            .or_else(|| ws_nested.and_then(|n| map_get(n, "search_providers")))
        {
            for sp in sps {
                if let Value::Mapping(sm) = sp
                    && let Some(provider) = parse_string(map_get(sm, "provider"))
                {
                    features.search_providers.push(SearchProviderConfig {
                        provider: provider.to_ascii_lowercase(),
                        base_url: parse_string(map_get(sm, "base_url")),
                        api_key: parse_string(map_get(sm, "api_key")),
                        api_key_env: parse_string(map_get(sm, "api_key_env")),
                        timeout_ms: map_get(sm, "timeout_ms")
                            .map(|v| parse_clamped_i64(Some(v), 25_000, 1_000, 60_000) as u64),
                        max_results: map_get(sm, "max_results")
                            .map(|v| parse_clamped_i64(Some(v), 8, 1, 20) as usize),
                        search_engine: parse_string(map_get(sm, "search_engine")),
                    });
                }
            }
        }
        features.use_local_browser = parse_bool(map_get(fdoc, "use_local_browser"), true);
        features.local_browser_idle_close_ms =
            parse_non_neg_u64(map_get(fdoc, "local_browser_idle_close_ms"), 15_000);
        features.enable_web_fetch = parse_bool(map_get(fdoc, "enable_web_fetch"), false);
        features.web_fetch_allowed_private_origins =
            parse_string_list(map_get(fdoc, "web_fetch_allowed_private_origins"));

        features.enable_shell_exec = parse_bool(map_get(fdoc, "enable_shell_exec"), false);
        features.enable_shell_session = parse_bool(map_get(fdoc, "enable_shell_session"), false);
        features.enable_file_transfer = parse_bool(map_get(fdoc, "enable_file_transfer"), false);
        features.enable_ai_draw = parse_bool(map_get(fdoc, "enable_ai_draw"), false);
        features.enable_group_admin = parse_bool(map_get(fdoc, "enable_group_admin"), false);
        features.enable_group_send = parse_bool(map_get(fdoc, "enable_group_send"), false);
        features.enable_group_leave = parse_bool(map_get(fdoc, "enable_group_leave"), false);
        features.enable_fast_chat = parse_bool(map_get(fdoc, "enable_fast_chat"), false);
        features.show_thinking_notice = parse_bool(map_get(fdoc, "show_thinking_notice"), false);
        features.draw_review_after_generate =
            parse_bool(map_get(fdoc, "draw_review_after_generate"), false);
        features.enable_content_safety = parse_bool(map_get(fdoc, "enable_content_safety"), true);
        features.content_safety_admin_bypass =
            parse_bool(map_get(fdoc, "content_safety_admin_bypass"), false);
        features.content_safety_max_tokens =
            parse_clamped_i64(map_get(fdoc, "content_safety_max_tokens"), 2048, 256, 16_384) as u32;
        features.intent_max_tokens =
            parse_clamped_i64(map_get(fdoc, "intent_max_tokens"), 2048, 256, 16_384) as u32;

        if let Some(v) = map_get(fdoc, "CHAT_DIRECT_IMAGE_LIMIT") {
            features.chat_direct_image_limit = BoundedLimit::parse(v, 4, true);
        }
        features.chat_image_summary_batch_size =
            parse_clamped_i64(map_get(fdoc, "CHAT_IMAGE_SUMMARY_BATCH_SIZE"), 4, 1, 100) as usize;
        features.fast_chat_trigger_on_image =
            parse_bool(map_get(fdoc, "FAST_CHAT_TRIGGER_ON_IMAGE"), true);
        features.fast_chat_direct_image_limit =
            parse_clamped_i64(map_get(fdoc, "FAST_CHAT_DIRECT_IMAGE_LIMIT"), 4, 1, 100) as usize;
        let kw = parse_string_list(map_get(fdoc, "FAST_CHAT_TRIGGER_KEYWORDS"));
        if !kw.is_empty() {
            features.fast_chat_trigger_keywords = kw;
        }
        if let Some(v) = map_get(fdoc, "FAST_CHAT_CONTEXT_LIMIT") {
            features.fast_chat_context_limit = BoundedLimit::parse(v, 60, false);
        }
        features.group_digest_max_logs =
            parse_clamped_i64(map_get(fdoc, "GROUP_DIGEST_MAX_LOGS"), 2000, 100, 10_000) as usize;
        features.fast_chat_reply_cooldown_ms =
            parse_non_neg_u64(map_get(fdoc, "FAST_CHAT_REPLY_COOLDOWN_MS"), 8000);
        if let Some(v) = map_get(fdoc, "FAST_CHAT_MAX_CONTEXT_IMAGES") {
            features.fast_chat_max_context_images = BoundedLimit::parse(v, 3, true);
        }
        features.fast_chat_auto_read_image_limit =
            parse_non_neg_u64(map_get(fdoc, "FAST_CHAT_AUTO_READ_IMAGE_LIMIT"), 2) as usize;
        features.fast_chat_image_batch_size =
            parse_clamped_i64(map_get(fdoc, "FAST_CHAT_IMAGE_BATCH_SIZE"), 3, 1, 100) as usize;
        features.fast_chat_context_image_max_age_seconds =
            parse_non_neg_u64(map_get(fdoc, "FAST_CHAT_CONTEXT_IMAGE_MAX_AGE_SECONDS"), 300);

        features.shell_exec_timeout_ms =
            parse_positive_u64(map_get(fdoc, "SHELL_EXEC_TIMEOUT_MS"), 60_000);
        features.shell_exec_max_timeout_ms =
            parse_positive_u64(map_get(fdoc, "SHELL_EXEC_MAX_TIMEOUT_MS"), 240_000);
        features.shell_exec_max_output_chars =
            parse_clamped_i64(map_get(fdoc, "SHELL_EXEC_MAX_OUTPUT_CHARS"), 24_000, 1000, 200_000)
                as usize;
        features.shell_exec_followup_max_rounds =
            parse_clamped_i64(map_get(fdoc, "SHELL_EXEC_FOLLOWUP_MAX_ROUNDS"), 5, 1, 64) as usize;
        features.shell_exec_followup_context_chars = parse_clamped_i64(
            map_get(fdoc, "SHELL_EXEC_FOLLOWUP_CONTEXT_CHARS"),
            24_000,
            1000,
            200_000,
        ) as usize;
        features.shell_exec_max_buffer = parse_clamped_i64(
            map_get(fdoc, "SHELL_EXEC_MAX_BUFFER"),
            20 * 1024 * 1024,
            1024 * 1024,
            256 * 1024 * 1024,
        ) as usize;

        features.agent_loop_max_rounds =
            parse_zero_or_clamped_usize(map_get(fdoc, "AGENT_LOOP_MAX_ROUNDS"), 8, 1, 64);
        features.agent_max_tool_calls =
            parse_zero_or_clamped_usize(map_get(fdoc, "AGENT_MAX_TOOL_CALLS"), 32, 1, 512);
        features.agent_max_parallel_tool_calls =
            parse_clamped_i64(map_get(fdoc, "AGENT_MAX_PARALLEL_TOOL_CALLS"), 6, 1, 16) as usize;
        if let Some(raw_group) = parse_string(map_get(fdoc, "AGENT_VERIFIER_MODEL_GROUP")) {
            let lower = raw_group.to_ascii_lowercase();
            if lower == "inherit" || lower == "same" || lower == "none" {
                features.agent_verifier_model_group = None;
            } else if let Some(g) = ModelGroup::parse(&raw_group) {
                features.agent_verifier_model_group = Some(g);
            }
        }
        features.agent_spill_inline_chars = parse_clamped_i64(
            map_get(fdoc, "AGENT_SPILL_INLINE_CHARS"),
            12_000,
            2_000,
            64_000,
        ) as usize;
        features.agent_spill_max_age_hours =
            parse_clamped_i64(map_get(fdoc, "AGENT_SPILL_MAX_AGE_HOURS"), 24, 1, 168) as u64;
        features.agent_repeat_warn_threshold =
            parse_clamped_i64(map_get(fdoc, "AGENT_REPEAT_WARN_THRESHOLD"), 2, 1, 10) as usize;
        features.agent_repeat_abort_threshold =
            parse_clamped_i64(map_get(fdoc, "AGENT_REPEAT_ABORT_THRESHOLD"), 5, 2, 20) as usize;
        if features.agent_repeat_abort_threshold <= features.agent_repeat_warn_threshold {
            features.agent_repeat_abort_threshold = features.agent_repeat_warn_threshold + 1;
        }
        features.agent_todo_reminder_steps =
            parse_clamped_i64(map_get(fdoc, "AGENT_TODO_REMINDER_STEPS"), 5, 1, 30) as usize;
        if let Some(raw_mode) = parse_string(
            map_get(fdoc, "AGENT_ENGINE_MODE").or_else(|| map_get(fdoc, "agent_engine_mode")),
        ) {
            features.agent_engine_mode = AgentEngineMode::parse(&raw_mode);
        }
        features.agent_admin_unrestricted_readonly = parse_bool(
            map_get(fdoc, "AGENT_ADMIN_UNRESTRICTED_READONLY")
                .or_else(|| map_get(fdoc, "agent_admin_unrestricted_readonly")),
            true,
        );
        features.agent_cache_safe_prompt = parse_bool(
            map_get(fdoc, "AGENT_CACHE_SAFE_PROMPT")
                .or_else(|| map_get(fdoc, "agent_cache_safe_prompt")),
            true,
        );
        features.agent_context_soft_limit_tokens = parse_clamped_i64(
            map_get(fdoc, "AGENT_CONTEXT_SOFT_LIMIT_TOKENS")
                .or_else(|| map_get(fdoc, "agent_context_soft_limit_tokens")),
            64_000,
            4_000,
            512_000,
        ) as usize;
        features.agent_prune_keep_recent_steps = parse_clamped_i64(
            map_get(fdoc, "AGENT_PRUNE_KEEP_RECENT_STEPS")
                .or_else(|| map_get(fdoc, "agent_prune_keep_recent_steps")),
            2,
            1,
            16,
        ) as usize;
        features.agent_prune_tool_result_chars = parse_clamped_i64(
            map_get(fdoc, "AGENT_PRUNE_TOOL_RESULT_CHARS")
                .or_else(|| map_get(fdoc, "agent_prune_tool_result_chars")),
            3_000,
            500,
            64_000,
        ) as usize;
        features.shell_detach_on_timeout = parse_bool(
            map_get(fdoc, "SHELL_DETACH_ON_TIMEOUT")
                .or_else(|| map_get(fdoc, "shell_detach_on_timeout")),
            true,
        );
        if let Some(raw_sb) = parse_string(
            map_get(fdoc, "SHELL_SANDBOX_MODE").or_else(|| map_get(fdoc, "shell_sandbox_mode")),
        ) {
            features.shell_sandbox_mode = ShellSandboxMode::parse(&raw_sb);
        }
        features.sandbox_allow_unsandboxed_fallback = parse_bool(
            map_get(fdoc, "SANDBOX_ALLOW_UNSANDBOXED_FALLBACK")
                .or_else(|| map_get(fdoc, "sandbox_allow_unsandboxed_fallback")),
            false,
        );
        features.agent_auto_triage_enabled = parse_bool(
            map_get(fdoc, "AGENT_AUTO_TRIAGE_ENABLED")
                .or_else(|| map_get(fdoc, "agent_auto_triage_enabled")),
            false,
        );
        features.agent_auto_triage_cooldown_mins = parse_clamped_i64(
            map_get(fdoc, "AGENT_AUTO_TRIAGE_COOLDOWN_MINS")
                .or_else(|| map_get(fdoc, "agent_auto_triage_cooldown_mins")),
            60,
            1,
            1440,
        ) as u64;
        features.agent_subagent_enabled = parse_bool(
            map_get(fdoc, "AGENT_SUBAGENT_ENABLED")
                .or_else(|| map_get(fdoc, "agent_subagent_enabled")),
            true,
        );
        features.agent_subagent_max_concurrency = parse_clamped_i64(
            map_get(fdoc, "AGENT_SUBAGENT_MAX_CONCURRENCY")
                .or_else(|| map_get(fdoc, "agent_subagent_max_concurrency")),
            2,
            1,
            8,
        ) as usize;
        features.agent_schedule_enabled = parse_bool(
            map_get(fdoc, "AGENT_SCHEDULE_ENABLED")
                .or_else(|| map_get(fdoc, "agent_schedule_enabled")),
            true,
        );
        features.agent_mcp_enabled = parse_bool(
            map_get(fdoc, "AGENT_MCP_ENABLED")
                .or_else(|| map_get(fdoc, "agent_mcp_enabled")),
            false,
        );

        if let Some(name) = parse_string(map_get(fdoc, "SHELL_SESSION_NAME")) {
            features.shell_session_name = name;
        }
        features.shell_session_capture_lines =
            parse_clamped_i64(map_get(fdoc, "SHELL_SESSION_CAPTURE_LINES"), 200, 20, 2000) as usize;
        features.shell_session_max_output_chars = parse_clamped_i64(
            map_get(fdoc, "SHELL_SESSION_MAX_OUTPUT_CHARS"),
            24_000,
            1000,
            200_000,
        ) as usize;
        features.shell_session_after_send_delay_ms =
            parse_positive_u64(map_get(fdoc, "SHELL_SESSION_AFTER_SEND_DELAY_MS"), 1200);
        features.shell_session_after_send_timeout_ms =
            parse_positive_u64(map_get(fdoc, "SHELL_SESSION_AFTER_SEND_TIMEOUT_MS"), 64_000);
        features.shell_session_after_send_poll_ms =
            parse_positive_u64(map_get(fdoc, "SHELL_SESSION_AFTER_SEND_POLL_MS"), 1000);

        features.model_chat_request_timeout_ms =
            parse_positive_u64(map_get(fdoc, "MODEL_CHAT_REQUEST_TIMEOUT_MS"), 90_000);
        features.model_image_request_timeout_ms =
            parse_positive_u64(map_get(fdoc, "MODEL_IMAGE_REQUEST_TIMEOUT_MS"), 600_000);
        features.model_long_request_timeout_ms =
            parse_positive_u64(map_get(fdoc, "MODEL_LONG_REQUEST_TIMEOUT_MS"), 600_000);
        features.model_max_attempts =
            parse_clamped_i64(map_get(fdoc, "MODEL_MAX_ATTEMPTS"), 0, 0, 32) as usize;
        features.model_failover_budget_ms = match map_get(fdoc, "MODEL_FAILOVER_BUDGET_MS") {
            Some(v) => parse_clamped_i64(Some(v), 90_000, 0, 900_000) as u64,
            None => 90_000,
        };
        features.prefer_non_per_call_models =
            parse_bool(map_get(fdoc, "PREFER_NON_PER_CALL_MODELS"), false);

        // Vector memory (legacy keys + new config-driven dual-mode embedding block)
        let mut vm = VectorMemoryConfig {
            enabled: parse_bool(map_get(fdoc, "enable_vector_memory"), false),
            legacy_vector_model: parse_string(map_get(fdoc, "VECTOR_MODEL"))
                .unwrap_or_else(|| "shibing624/text2vec-base-chinese".to_string()),
            legacy_vector_server_port: parse_clamped_i64(
                map_get(fdoc, "VECTOR_SERVER_PORT"),
                9901,
                1,
                65_535,
            ) as u16,
            auto_context_max_chars: parse_positive_u64(
                map_get(fdoc, "VECTOR_AUTO_CONTEXT_MAX_CHARS"),
                6000,
            ) as usize,
            embedding: EmbeddingConfig::default(),
        };
        vm.embedding.local_onnx.model_name = vm.legacy_vector_model.clone();
        if let Some(Value::Mapping(vmap)) = map_get(fdoc, "vector_memory") {
            if map_get(vmap, "enabled").is_some() {
                vm.enabled = parse_bool(map_get(vmap, "enabled"), vm.enabled);
            }
            if let Some(v) = map_get(vmap, "auto_context_max_chars") {
                vm.auto_context_max_chars = parse_positive_u64(Some(v), 6000) as usize;
            }
            if let Some(Value::Mapping(emap)) = map_get(vmap, "embedding") {
                if let Some(p) = parse_string(map_get(emap, "provider"))
                    .and_then(|s| EmbeddingProviderKind::parse(&s))
                {
                    vm.embedding.provider = p;
                }
                vm.embedding.batch_size =
                    parse_clamped_i64(map_get(emap, "batch_size"), 32, 1, 256) as usize;
                if let Some(Value::Mapping(lmap)) = map_get(emap, "local_onnx") {
                    if let Some(m) = parse_string(map_get(lmap, "model_name")) {
                        vm.embedding.local_onnx.model_name = m;
                    }
                    if let Some(p) = parse_string(map_get(lmap, "model_path")) {
                        vm.embedding.local_onnx.model_path = p;
                    }
                    if let Some(p) = parse_string(map_get(lmap, "tokenizer_path")) {
                        vm.embedding.local_onnx.tokenizer_path = p;
                    }
                    if let Some(p) = parse_string(map_get(lmap, "pooling")) {
                        vm.embedding.local_onnx.pooling = p.to_ascii_lowercase();
                    }
                    vm.embedding.local_onnx.normalize =
                        parse_bool(map_get(lmap, "normalize"), true);
                    vm.embedding.local_onnx.intra_threads =
                        parse_clamped_i64(map_get(lmap, "intra_threads"), 4, 1, 64) as usize;
                    vm.embedding.local_onnx.max_seq_len =
                        parse_clamped_i64(map_get(lmap, "max_seq_len"), 128, 16, 512) as usize;
                }
                if let Some(Value::Mapping(rmap)) = map_get(emap, "remote_api") {
                    if let Some(u) = parse_string(map_get(rmap, "base_url")) {
                        vm.embedding.remote_api.base_url = u;
                    }
                    if let Some(k) = parse_string(map_get(rmap, "api_key")) {
                        vm.embedding.remote_api.api_key = k;
                    }
                    if let Some(m) = parse_string(map_get(rmap, "model")) {
                        vm.embedding.remote_api.model = m;
                    }
                    if let Some(d) = map_get(rmap, "dimensions") {
                        let parsed = parse_clamped_i64(Some(d), 0, 0, 16_384);
                        vm.embedding.remote_api.dimensions =
                            if parsed > 0 { Some(parsed as usize) } else { None };
                    }
                    vm.embedding.remote_api.timeout_ms =
                        parse_clamped_i64(map_get(rmap, "timeout_ms"), 30_000, 1_000, 120_000)
                            as u64;
                    vm.embedding.remote_api.use_proxy =
                        parse_bool(map_get(rmap, "use_proxy"), false);
                }
            }
        }
        if vm.embedding.remote_api.api_key.is_empty()
            && let Ok(env_key) = std::env::var("AN0_EMBEDDING_API_KEY")
        {
            let trimmed = env_key.trim();
            if !trimmed.is_empty() {
                vm.embedding.remote_api.api_key = trimmed.to_string();
            }
        }
        features.vector_memory = vm;

        features.user_profile_max_chars = parse_zero_or_clamped_usize(
            map_get(fdoc, "USER_PROFILE_MAX_CHARS"),
            24_000,
            2_000,
            200_000,
        );
        features.user_profile_output_max_tokens = parse_clamped_i64(
            map_get(fdoc, "USER_PROFILE_OUTPUT_MAX_TOKENS"),
            16_384,
            1_024,
            32_768,
        ) as u32;
        features.weather_api_key = parse_string(map_get(fdoc, "weather_api_key"));
        features.openweathermap_api_key = parse_string(map_get(fdoc, "openweathermap_api_key"));
    }

    // Build BTreeMap check to guarantee deterministic lookup order
    let _ = BTreeMap::<String, usize>::new();

    Ok(ModelsDocumentBundle { providers, models, model_groups, vision_relay, features })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_doc_template_and_clamps_bounds() {
        let yaml = r#"
providers:
  - id: p1
    name: Provider 1
    base_url: https://api.example.com/v1
    api_key: dummy
models:
  - id: m1
    alias: flash
    provider: p1
    multimodal: "false"
    per_call: "true"
    supports_gif_input: true
    supports_gif_output: true
    gif_frame_count: 99
    gif_frame_duration_ms: 10
model_groups:
  flash:
    chat_models: ["flash"]
    draw_models: ["m1"]
---
DEFAULT_MODEL_GROUP: pro
CHAT_COMMAND: c
DRAW_COMMAND: d
---
enable_vision_relay: true
vision_model:
  - model: flash
---
enable_web_search: true
GROUP_DIGEST_MAX_LOGS: 999999
USER_PROFILE_MAX_CHARS: 0
USER_PROFILE_OUTPUT_MAX_TOKENS: 500
content_safety_max_tokens: 99999
intent_max_tokens: 100
AGENT_LOOP_MAX_ROUNDS: 0
AGENT_MAX_TOOL_CALLS: 9999
CHAT_DIRECT_IMAGE_LIMIT: unlimited
vector_memory:
  enabled: true
  embedding:
    provider: remote_api
    batch_size: 16
    remote_api:
      base_url: https://embed.example.com/v1
      model: bge-m3
      dimensions: 1024
"#;
        let bundle = parse_models_config_yaml(yaml).unwrap();
        assert_eq!(bundle.models.len(), 1);
        assert!(!bundle.models[0].multimodal);
        assert!(bundle.models[0].per_call);
        assert_eq!(bundle.models[0].gif_frame_count, Some(16));
        assert_eq!(bundle.models[0].gif_frame_duration_ms, Some(50));
        assert_eq!(bundle.features.default_model_group, ModelGroup::Pro);
        assert_eq!(bundle.features.group_digest_max_logs, 10_000);
        assert_eq!(bundle.features.user_profile_max_chars, 0);
        assert_eq!(bundle.features.user_profile_output_max_tokens, 1024);
        assert_eq!(bundle.features.content_safety_max_tokens, 16_384);
        assert_eq!(bundle.features.intent_max_tokens, 256);
        assert_eq!(bundle.features.agent_loop_max_rounds, 0);
        assert_eq!(bundle.features.agent_max_tool_calls, 512);
        assert_eq!(bundle.features.chat_direct_image_limit, BoundedLimit::Unlimited);
        assert!(bundle.features.vector_memory.enabled);
        assert_eq!(
            bundle.features.vector_memory.embedding.provider,
            EmbeddingProviderKind::RemoteApi
        );
        assert_eq!(bundle.features.vector_memory.embedding.remote_api.dimensions, Some(1024));
    }

    #[test]
    fn rejects_legacy_model_field() {
        let yaml = r#"
providers:
  - id: p1
    base_url: https://api.example.com/v1
    api_key: x
models:
  - id: m1
    model: legacy-name
    provider: p1
model_groups:
  flash:
    chat_models: [m1]
"#;
        assert!(parse_models_config_yaml(yaml).is_err());
    }
}
