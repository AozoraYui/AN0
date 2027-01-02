use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use an0_config::{
    AppConfig, ConfigStore, ModelDefinition, ModelGroup, ModelStatusEntry, ModelStatusFile,
    ProviderConfig, ProviderStatusEntry,
};
use an0_observability::sanitize_log_text;
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use chrono::Utc;
use rand::Rng as _;
use regex::Regex;
use reqwest::multipart;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::error_classify::{ErrorScope, classify_request_error};
use crate::media::detect_image_mime;
use crate::prompt_security::APPLICATION_SECURITY_INSTRUCTION;
use crate::types::{
    ChatTurn, ContentPart, FailoverEvent, ImageOutputFormat, LlmError, LlmRequestOptions,
    LlmRequestType, LlmResponse, LlmTelemetryCallback, LlmTelemetryEvent, StreamDeltaSink,
    TokenUsage, ToolCallBlock, ToolChoice, current_usage_tracker,
};

const EMPTY_INTENT_RETRY_INSTRUCTION: &str = "上次输出为空或不是有效 JSON。请重新判断并直接返回完整 JSON 对象；若无法确定是否安全，decision 必须为 review。";
const RETRY_BACKOFF_BASE_MS: u64 = 150;
const RETRY_BACKOFF_MAX_MS: u64 = 1200;
const LATENCY_SAMPLE_WEIGHT: f64 = 0.3;
const ULTRA_CHAT_REQUEST_TIMEOUT_MS: u64 = 600_000;
const DEFAULT_GIF_FRAME_COUNT: u32 = 8;
const DEFAULT_GIF_FRAME_DURATION_MS: u32 = 200;
const LOCAL_PROXY_PORTS: &[u16] = &[7897, 7890, 7891, 10809, 1080];
const LOCAL_PROXY_PROBE_TIMEOUT_MS: u64 = 180;
const AUTO_PROXY_CACHE_TTL_MS: u64 = 60_000;
/// Short-term circuit-breaker cooldowns (demote only, never permanently blacklist).
const PROVIDER_COOLDOWN_TRIGGER: u32 = 2;
const PROVIDER_COOLDOWN_STEPS_SECS: &[u64] = &[60, 180, 300];
const MODEL_COOLDOWN_STEPS_SECS: &[u64] = &[30, 60, 120];
/// Longer model-only cooldown when upstream explicitly reports daily capacity/quota exhaustion.
const MODEL_QUOTA_COOLDOWN_SECS: u64 = 300;
/// Minimum per-attempt timeout floor when clamping against the failover budget.
const MIN_BUDGET_ATTEMPT_TIMEOUT_MS: u64 = 5_000;

#[derive(Debug, Clone)]
pub struct ModelPoolView {
    pub default_group: ModelGroup,
    pub available_chat: Vec<ModelGroup>,
    pub available_draw: Vec<ModelGroup>,
    pub supports_gif_output: BTreeMap<ModelGroup, bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelTestOutcome {
    pub success: bool,
    pub cancelled: bool,
    pub ambiguous: bool,
    pub error: Option<String>,
    pub provider: Option<String>,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub model_key: Option<String>,
    pub alias: Option<String>,
    pub request_type: String,
    pub elapsed_ms: u64,
    pub multimodal: bool,
    pub data: Option<String>,
    pub usage: Option<TokenUsage>,
    pub candidates: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct QuickIntentOptions {
    pub request_id: Option<String>,
    pub stage: String,
    pub require_multimodal: bool,
    pub max_attempts: Option<usize>,
    pub max_tokens: u32,
    pub retry_on_empty_response: bool,
    pub retry_on_truncated_or_invalid: bool,
    pub response_format_json: bool,
    pub suppress_error_details: bool,
    pub cancel: CancellationToken,
}

impl Default for QuickIntentOptions {
    fn default() -> Self {
        Self {
            request_id: None,
            stage: "intent".to_string(),
            require_multimodal: false,
            max_attempts: None,
            max_tokens: 2048,
            retry_on_empty_response: false,
            retry_on_truncated_or_invalid: false,
            response_format_json: false,
            suppress_error_details: false,
            cancel: CancellationToken::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelTestTarget {
    pub provider_id: String,
    pub provider_name: String,
    pub model_key: String,
    pub model_id: String,
    pub alias: String,
    pub multimodal: bool,
    pub request_type: LlmRequestType,
}

#[async_trait]
pub trait LlmBackend: Send + Sync {
    async fn make_request(
        &self,
        turns: &[ChatTurn],
        opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError>;

    async fn quick_intent_request(
        &self,
        turns: &[ChatTurn],
        opts: &QuickIntentOptions,
        validator: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
    ) -> Result<Option<LlmResponse>, LlmError>;

    fn has_intent_models(&self) -> bool;
    fn has_multimodal_intent_model(&self) -> bool;
    fn model_pool_view(&self) -> ModelPoolView;
    fn model_group_status_snapshot(&self) -> Value;
    fn list_model_test_targets(&self) -> Vec<ModelTestTarget>;

    async fn test_model(
        &self,
        reference: &str,
        request_type: Option<LlmRequestType>,
        prompt: Option<&str>,
        timeout_ms: Option<u64>,
        cancel: CancellationToken,
        persist_now: bool,
    ) -> ModelTestOutcome;
}

#[derive(Debug, Clone)]
struct PoolCandidate {
    provider: ProviderConfig,
    model: ModelDefinition,
    status_key: String,
    score: f64,
}

#[derive(Default)]
struct ProxyClientCache {
    detected_proxy: Option<String>,
    detected_expires_at: Option<Instant>,
    client_for_proxy: Option<(String, reqwest::Client)>,
    last_logged_proxy: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct CooldownEntry {
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
}

#[derive(Default)]
struct CooldownTracker {
    providers: BTreeMap<String, CooldownEntry>,
    models: BTreeMap<String, CooldownEntry>,
}

impl CooldownTracker {
    fn active_cooldown_until(&self, provider_id: &str, model_key: &str, now: Instant) -> Option<Instant> {
        let p_until = self
            .providers
            .get(provider_id)
            .and_then(|e| e.cooldown_until)
            .filter(|&t| t > now);
        let m_until = self
            .models
            .get(model_key)
            .and_then(|e| e.cooldown_until)
            .filter(|&t| t > now);
        match (p_until, m_until) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    fn record_success(&mut self, provider_id: &str, model_key: &str) {
        self.providers.remove(provider_id);
        self.models.remove(model_key);
    }

    /// Returns newly entered cooldown duration (seconds) if this failure triggered or extended cooldown.
    fn record_failure(
        &mut self,
        provider_id: &str,
        model_key: &str,
        scope: ErrorScope,
        quota_exhausted: bool,
        now: Instant,
    ) -> Option<u64> {
        match scope {
            ErrorScope::Provider => {
                let entry = self.providers.entry(provider_id.to_string()).or_default();
                entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                if entry.consecutive_failures >= PROVIDER_COOLDOWN_TRIGGER {
                    let step = (entry.consecutive_failures - PROVIDER_COOLDOWN_TRIGGER) as usize;
                    let secs = PROVIDER_COOLDOWN_STEPS_SECS[step.min(PROVIDER_COOLDOWN_STEPS_SECS.len() - 1)];
                    entry.cooldown_until = Some(now + Duration::from_secs(secs));
                    return Some(secs);
                }
                None
            }
            ErrorScope::Model => {
                let entry = self.models.entry(model_key.to_string()).or_default();
                entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                let secs = if quota_exhausted {
                    MODEL_QUOTA_COOLDOWN_SECS
                } else {
                    let step = entry.consecutive_failures.saturating_sub(1) as usize;
                    MODEL_COOLDOWN_STEPS_SECS[step.min(MODEL_COOLDOWN_STEPS_SECS.len() - 1)]
                };
                entry.cooldown_until = Some(now + Duration::from_secs(secs));
                Some(secs)
            }
        }
    }

    fn remaining_secs_provider(&self, provider_id: &str, now: Instant) -> u64 {
        self.providers
            .get(provider_id)
            .and_then(|e| e.cooldown_until)
            .and_then(|t| t.checked_duration_since(now))
            .map_or(0, |d| d.as_secs())
    }

    fn remaining_secs_model(&self, model_key: &str, now: Instant) -> u64 {
        self.models
            .get(model_key)
            .and_then(|e| e.cooldown_until)
            .and_then(|t| t.checked_duration_since(now))
            .map_or(0, |d| d.as_secs())
    }
}

pub struct AiClient {
    config_store: Arc<ConfigStore>,
    direct_http: reqwest::Client,
    proxy_cache: Arc<Mutex<ProxyClientCache>>,
    cooldowns: Arc<Mutex<CooldownTracker>>,
    status: Arc<Mutex<ModelStatusFile>>,
    save_pending: Arc<std::sync::atomic::AtomicBool>,
    telemetry: Option<LlmTelemetryCallback>,
}

fn format_token_usage_note(usage: Option<&TokenUsage>) -> String {
    let Some(u) = usage else {
        return String::new();
    };
    let in_tok = u.prompt_tokens.unwrap_or(0);
    let out_tok = u.completion_tokens.unwrap_or(0);
    if in_tok == 0 && out_tok == 0 {
        return String::new();
    }
    if let Some(r) = u.reasoning_tokens.filter(|&n| n > 0) {
        format!(" · tokens={in_tok}→{out_tok}(思考{r})")
    } else {
        format!(" · tokens={in_tok}→{out_tok}")
    }
}

fn normalize_http_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = url::Url::parse(&with_scheme).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    Some(parsed.to_string())
}

fn is_direct_bypass_target(target_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(target_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local") {
        return true;
    }
    if let Ok(ip) = lower.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

fn explicit_proxy_from_config_or_env(cfg: &AppConfig) -> Option<String> {
    if cfg.models.features.use_proxy
        && let Some(p) = normalize_http_proxy_url(&cfg.models.features.proxy_url)
    {
        return Some(p);
    }
    for key in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key)
            && let Some(p) = normalize_http_proxy_url(&val)
        {
            return Some(p);
        }
    }
    None
}

async fn can_connect_proxy(proxy_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(proxy_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addr = format!("{host}:{port}");
    matches!(
        tokio::time::timeout(
            Duration::from_millis(LOCAL_PROXY_PROBE_TIMEOUT_MS),
            tokio::net::TcpStream::connect(&addr),
        )
        .await,
        Ok(Ok(_))
    )
}

impl AiClient {
    pub fn new(config_store: Arc<ConfigStore>) -> Result<Self, LlmError> {
        let direct_http = reqwest::Client::builder()
            .use_rustls_tls()
            .no_proxy()
            .pool_idle_timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| LlmError::RequestFailed(format!("failed to construct HTTP client: {e}")))?;

        let initial_status = config_store.get().model_status.clone();
        Ok(Self {
            config_store,
            direct_http,
            proxy_cache: Arc::new(Mutex::new(ProxyClientCache::default())),
            cooldowns: Arc::new(Mutex::new(CooldownTracker::default())),
            status: Arc::new(Mutex::new(initial_status)),
            save_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            telemetry: None,
        })
    }

    pub fn with_telemetry_callback(mut self, callback: LlmTelemetryCallback) -> Self {
        self.telemetry = Some(callback);
        self
    }

    fn emit_telemetry(&self, event: LlmTelemetryEvent) {
        if let Some(ref cb) = self.telemetry {
            cb(event);
        }
    }

    /// Mirrors legacy `common.js:resolveProxyUrl({ autoDetectProxy: true })`:
    /// bypasses proxy for loopback/private targets, prefers explicit config/env proxy,
    /// otherwise probes `PROXY_URL` + `[7897, 7890, 7891, 10809, 1080]` (180ms TCP probe, 60s cache).
    async fn resolve_http_client(&self, target_url: &str) -> reqwest::Client {
        if is_direct_bypass_target(target_url) {
            return self.direct_http.clone();
        }
        let cfg = self.config_store.get();
        let proxy_url = if let Some(explicit) = explicit_proxy_from_config_or_env(&cfg) {
            Some(explicit)
        } else {
            let now = Instant::now();
            let cached = {
                let guard = self.proxy_cache.lock().unwrap_or_else(|e| e.into_inner());
                if guard.detected_expires_at.is_some_and(|exp| exp > now) {
                    Some(guard.detected_proxy.clone())
                } else {
                    None
                }
            };
            if let Some(hit) = cached {
                hit
            } else {
                let mut candidates = Vec::with_capacity(LOCAL_PROXY_PORTS.len() + 1);
                if let Some(cfg_p) = normalize_http_proxy_url(&cfg.models.features.proxy_url) {
                    candidates.push(cfg_p);
                }
                for port in LOCAL_PROXY_PORTS {
                    let cand = format!("http://127.0.0.1:{port}/");
                    if !candidates.contains(&cand) {
                        candidates.push(cand);
                    }
                }
                let mut found = None;
                for cand in candidates {
                    if can_connect_proxy(&cand).await {
                        found = Some(cand);
                        break;
                    }
                }
                let mut guard = self.proxy_cache.lock().unwrap_or_else(|e| e.into_inner());
                guard.detected_proxy = found.clone();
                guard.detected_expires_at =
                    Some(Instant::now() + Duration::from_millis(AUTO_PROXY_CACHE_TTL_MS));
                if guard.last_logged_proxy != found {
                    if let Some(ref p) = found {
                        info!("网络请求自动使用本地代理: {}", p.trim_end_matches('/'));
                    }
                    guard.last_logged_proxy = found.clone();
                }
                found
            }
        };

        let Some(proxy_str) = proxy_url else {
            return self.direct_http.clone();
        };
        {
            let guard = self.proxy_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref cached_url, ref cli)) = guard.client_for_proxy
                && cached_url == &proxy_str
            {
                return cli.clone();
            }
        }
        let Ok(proxy) = reqwest::Proxy::all(&proxy_str) else {
            return self.direct_http.clone();
        };
        let Ok(cli) = reqwest::Client::builder()
            .use_rustls_tls()
            .proxy(proxy)
            .pool_idle_timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(30))
            .build()
        else {
            return self.direct_http.clone();
        };
        let mut guard = self.proxy_cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.client_for_proxy = Some((proxy_str, cli.clone()));
        cli
    }

    pub fn config(&self) -> Arc<AppConfig> {
        self.config_store.get()
    }

    fn resolve_pool(
        &self,
        cfg: &AppConfig,
        group: ModelGroup,
        req_type: LlmRequestType,
    ) -> Vec<PoolCandidate> {
        let entry = cfg.models.model_groups.get(group);
        let refs = match req_type {
            LlmRequestType::Chat => &entry.chat_models,
            LlmRequestType::Image => &entry.draw_models,
        };
        let status_guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for model_ref in refs {
            let Some(model) = cfg.models.resolve_model_reference(model_ref, None) else {
                continue;
            };
            let status_key = model.status_key();
            if cfg.disabled_models.contains(&status_key) {
                continue;
            }
            let Some(provider) = cfg.models.providers.iter().find(|p| p.id == model.provider_id) else {
                continue;
            };
            let score = status_guard.models.get(&status_key).map_or(0.0, compute_model_score);
            out.push(PoolCandidate {
                provider: provider.clone(),
                model: model.clone(),
                status_key,
                score,
            });
        }
        if cfg.models.features.prefer_non_per_call_models {
            out.sort_by_key(|c| c.model.per_call);
        }
        out
    }

    fn intent_models(&self, cfg: &AppConfig, require_multimodal: bool) -> Vec<(ProviderConfig, ModelDefinition)> {
        let mut out = Vec::new();
        for model_ref in &cfg.models.features.intent_models {
            let Some(model) = cfg.models.resolve_model_reference(model_ref, None) else {
                continue;
            };
            if require_multimodal && !model.multimodal {
                continue;
            }
            let Some(provider) = cfg.models.providers.iter().find(|p| p.id == model.provider_id) else {
                continue;
            };
            out.push((provider.clone(), model.clone()));
        }
        out
    }

    fn record_model_success(&self, status_key: &str, elapsed_ms: u64) {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.models.entry(status_key.to_string()).or_default();
        entry.success_count += 1;
        entry.last_used = Utc::now().timestamp_millis();
        let sample = elapsed_ms as f64;
        if entry.avg_latency_ms > 0.0 {
            entry.avg_latency_ms =
                (entry.avg_latency_ms * (1.0 - LATENCY_SAMPLE_WEIGHT) + sample * LATENCY_SAMPLE_WEIGHT)
                    .round();
        } else {
            entry.avg_latency_ms = sample;
        }
    }

    fn record_model_fail(&self, status_key: &str) {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.models.entry(status_key.to_string()).or_default();
        entry.fail_count += 1;
        entry.last_used = Utc::now().timestamp_millis();
    }

    fn record_provider_success(&self, provider_id: &str) {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.providers.entry(provider_id.to_string()).or_default();
        entry.success_count += 1;
        entry.last_error.clear();
        entry.last_used = Utc::now().timestamp_millis();
    }

    fn record_provider_fail(&self, provider_id: &str, error_msg: &str) {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.providers.entry(provider_id.to_string()).or_default();
        entry.fail_count += 1;
        entry.last_error = error_msg.chars().take(500).collect();
        entry.last_used = Utc::now().timestamp_millis();
    }

    pub fn flush_model_status_save(&self) {
        let cfg = self.config_store.get();
        let valid_models: HashSet<String> = cfg.models.models.iter().map(ModelDefinition::status_key).collect();
        let valid_providers: HashSet<String> = cfg.models.providers.iter().map(|p| p.id.clone()).collect();
        let snapshot = {
            let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
            guard.prune_and_sanitize(&valid_models, &valid_providers);
            guard.clone()
        };
        if let Err(err) = self.config_store.save_model_status(&snapshot) {
            warn!(error = %err, "failed to save model_status.json");
        }
    }

    fn schedule_model_status_save(&self) {
        use std::sync::atomic::Ordering;
        if self.save_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let store = Arc::clone(&self.config_store);
        let status = Arc::clone(&self.status);
        let pending = Arc::clone(&self.save_pending);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(750)).await;
            pending.store(false, Ordering::Release);
            let cfg = store.get();
            let valid_models: HashSet<String> =
                cfg.models.models.iter().map(ModelDefinition::status_key).collect();
            let valid_providers: HashSet<String> =
                cfg.models.providers.iter().map(|p| p.id.clone()).collect();
            let snapshot = {
                let mut guard = status.lock().unwrap_or_else(|e| e.into_inner());
                guard.prune_and_sanitize(&valid_models, &valid_providers);
                guard.clone()
            };
            let _ = tokio::task::spawn_blocking(move || store.save_model_status(&snapshot)).await;
        });
    }

    fn resolve_timeout_ms(
        cfg: &AppConfig,
        req_type: LlmRequestType,
        max_tokens: u32,
        group: ModelGroup,
        has_images: bool,
    ) -> u64 {
        let f = &cfg.models.features;
        if req_type == LlmRequestType::Image {
            return f.model_image_request_timeout_ms;
        }
        if group == ModelGroup::Ultra {
            return ULTRA_CHAT_REQUEST_TIMEOUT_MS;
        }
        if max_tokens > 16_384 {
            return f.model_long_request_timeout_ms;
        }
        if has_images {
            return f
                .model_chat_request_timeout_ms
                .max(f.model_image_request_timeout_ms.min(180_000));
        }
        f.model_chat_request_timeout_ms
    }

    #[allow(clippy::too_many_arguments)]
    async fn attempt_request(
        &self,
        req_type: LlmRequestType,
        turns: &[ChatTurn],
        provider: &ProviderConfig,
        model: &ModelDefinition,
        max_tokens: u32,
        timeout_ms: u64,
        opts: &AttemptOptions,
    ) -> Result<LlmResponse, AttemptError> {
        if opts.cancel.is_cancelled() {
            return Err(AttemptError::Cancelled);
        }

        if req_type == LlmRequestType::Image && is_openai_image_model(&model.model_id) {
            return self
                .execute_direct_image_endpoint(turns, provider, model, timeout_ms, opts)
                .await;
        }

        let url = format!("{}/chat/completions", provider.base_url.trim_end_matches('/'));
        let converted = convert_turns_to_openai_messages(turns, model.multimodal, model);
        let mut messages = if req_type == LlmRequestType::Chat {
            let mut sys_parts: Vec<String> = Vec::new();
            let mut rest = Vec::with_capacity(converted.len());
            for msg in converted {
                if msg.get("role").and_then(Value::as_str) == Some("system") {
                    if let Some(s) = msg.get("content").and_then(Value::as_str)
                        && !s.is_empty()
                    {
                        sys_parts.push(s.to_string());
                    }
                } else {
                    rest.push(msg);
                }
            }
            sys_parts.push(APPLICATION_SECURITY_INSTRUCTION.to_string());
            let mut out = vec![json!({ "role": "system", "content": sys_parts.join("\n\n") })];
            out.extend(rest);
            out
        } else {
            converted
        };

        if req_type == LlmRequestType::Image
            && opts.image_output_format == ImageOutputFormat::Gif
            && model.supports_gif_output
            && let Some(last) = messages.last_mut()
        {
            let hint = "输出格式要求：生成 GIF 动图。若有参考动图且当前接口只收到按时间顺序排列的关键帧拼图，请依据关键帧制作连续、自然的动画。";
            match last.get_mut("content") {
                Some(Value::Array(arr)) => arr.push(json!({ "type": "text", "text": hint })),
                Some(Value::String(s)) => {
                    if !s.is_empty() {
                        s.push('\n');
                    }
                    s.push_str(hint);
                }
                _ => {}
            }
        }

        let want_stream = req_type == LlmRequestType::Chat && opts.stream_delta.is_some();
        let mut body = json!({
            "model": model.model_id,
            "messages": messages,
            "max_tokens": max_tokens,
            "stream": want_stream
        });
        if want_stream {
            body["stream_options"] = json!({ "include_usage": true });
        }
        if opts.response_format_json {
            body["response_format"] = json!({ "type": "json_object" });
        }
        if req_type == LlmRequestType::Chat && !opts.tools.is_empty() {
            body["tools"] = Value::Array(opts.tools.clone());
            if let Some(ref tc) = opts.tool_choice {
                body["tool_choice"] = tc.to_openai_json();
            }
            if let Some(par) = opts.parallel_tool_calls {
                body["parallel_tool_calls"] = json!(par);
            }
        }

        let started = Instant::now();
        let http = self.resolve_http_client(&url).await;
        let send_once = || {
            http.post(&url)
                .timeout(Duration::from_millis(timeout_ms.max(1000)))
                .header("Authorization", format!("Bearer {}", provider.api_key))
                .header("HTTP-Referer", "https://yuzubot.com")
                .header("X-Title", "Yuzu-Bot")
                .json(&body)
                .send()
        };

        let resp = match tokio::select! {
            _ = opts.cancel.cancelled() => return Err(AttemptError::Cancelled),
            res = send_once() => res,
        } {
            Ok(r) => r,
            Err(err) => {
                if opts.cancel.is_cancelled() {
                    return Err(AttemptError::Cancelled);
                }
                let msg = err.to_string();
                let classified = classify_request_error(&msg, None);
                if req_type == LlmRequestType::Chat && classified.retryable && !classified.is_timeout && !err.is_timeout() {
                    wait_with_cancel(backoff_delay_ms(1), &opts.cancel).await?;
                    warn!(provider = %provider.name, model = %model.model_id, "retrying chat transport error once");
                    tokio::select! {
                        _ = opts.cancel.cancelled() => return Err(AttemptError::Cancelled),
                        res = send_once() => res.map_err(|e| AttemptError::Failed {
                            message: e.to_string(),
                            status: None,
                        })?,
                    }
                } else {
                    return Err(AttemptError::Failed {
                        message: if err.is_timeout() {
                            format!("请求超时: {msg}")
                        } else {
                            msg
                        },
                        status: None,
                    });
                }
            }
        };

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let (raw_text, streamed_doc) = if status.is_success()
            && (want_stream || content_type.contains("text/event-stream"))
        {
            read_sse_or_json_stream(resp, req_type, opts.stream_delta.as_ref(), &opts.cancel)
                .await
                .map_err(|e| match e {
                    AttemptError::Cancelled => AttemptError::Cancelled,
                    AttemptError::Failed { message, .. } => AttemptError::Failed {
                        message,
                        status: Some(status.as_u16()),
                    },
                })?
        } else {
            let txt = tokio::select! {
                _ = opts.cancel.cancelled() => return Err(AttemptError::Cancelled),
                res = resp.text() => res.map_err(|e| AttemptError::Failed { message: e.to_string(), status: Some(status.as_u16()) })?,
            };
            (txt, None)
        };

        if !status.is_success() {
            if req_type == LlmRequestType::Image
                && status.as_u16() == 503
                && (raw_text.contains("/images/generations") || raw_text.contains("/images/edits"))
            {
                info!(provider = %provider.name, model = %model.model_id, "retrying image via /images endpoint");
                return self
                    .execute_direct_image_endpoint(turns, provider, model, timeout_ms, opts)
                    .await;
            }
            let snippet: String = raw_text.chars().take(500).collect();
            return Err(AttemptError::Failed {
                message: format!(
                    "HTTP状态码: {}{}",
                    status.as_u16(),
                    if snippet.is_empty() {
                        "，上游未返回错误正文".to_string()
                    } else {
                        format!("，响应: {snippet}")
                    }
                ),
                status: Some(status.as_u16()),
            });
        }

        let data: Value = if let Some(doc) = streamed_doc {
            doc
        } else {
            match serde_json::from_str(&raw_text) {
                Ok(v) => v,
                Err(_) => {
                    if raw_text.trim_start().starts_with("data: ")
                        && (raw_text.contains("[DONE]") || raw_text.contains("\"finish_reason\""))
                    {
                        parse_sse_stream_response(&raw_text, req_type)
                    } else {
                        let preview: String = raw_text.chars().take(200).collect();
                        return Err(AttemptError::Failed {
                            message: format!("无法解析的响应: {preview}..."),
                            status: Some(status.as_u16()),
                        });
                    }
                }
            }
        };

        match parse_openai_response(&data, req_type) {
            Ok(parsed) => {
                if let Some(tracker) = current_usage_tracker() {
                    tracker.record_success(parsed.usage.as_ref());
                }
                Ok(LlmResponse {
                    data: parsed.content,
                    model_id: model.model_id.clone(),
                    provider_id: provider.id.clone(),
                    finish_reason: parsed.finish_reason,
                    usage: parsed.usage,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    tool_calls: parsed.tool_calls,
                    reasoning_content: parsed.reasoning_content,
                })
            }
            Err(err_msg) => {
                if req_type == LlmRequestType::Image
                    && (err_msg.contains("/images/generations") || err_msg.contains("/images/edits"))
                {
                    info!(provider = %provider.name, model = %model.model_id, "retrying business image error via /images endpoint");
                    return self
                        .execute_direct_image_endpoint(turns, provider, model, timeout_ms, opts)
                        .await;
                }
                Err(AttemptError::Failed {
                    message: format!("API业务错误: {err_msg}"),
                    status: Some(status.as_u16()),
                })
            }
        }
    }

    async fn execute_direct_image_endpoint(
        &self,
        turns: &[ChatTurn],
        provider: &ProviderConfig,
        model: &ModelDefinition,
        timeout_ms: u64,
        opts: &AttemptOptions,
    ) -> Result<LlmResponse, AttemptError> {
        let parts = turns.first().map(|t| t.parts.as_slice()).unwrap_or(&[]);
        let mut prompt = parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text(t) if !t.is_empty() => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        let mut ref_images: Vec<(Vec<u8>, String)> = Vec::new();
        let mut has_gif_input = false;
        let mut gif_meta = None;
        for p in parts {
            if let ContentPart::Image(img) = p {
                if img.mime_type == "image/gif" {
                    has_gif_input = true;
                }
                if gif_meta.is_none() && img.gif_metadata.is_some() {
                    gif_meta = img.gif_metadata.clone();
                }
                let use_gif = img.mime_type == "image/gif" && model.supports_gif_input;
                let (mime, b64) = if use_gif {
                    (img.mime_type.as_str(), img.data_b64.as_str())
                } else if let Some(fb) = img.fallback_png_b64.as_deref() {
                    ("image/png", fb)
                } else {
                    (img.mime_type.as_str(), img.data_b64.as_str())
                };
                if let Ok(decoded) = BASE64_STD.decode(b64) {
                    ref_images.push((decoded, mime.to_string()));
                }
            }
        }

        let want_gif = opts.image_output_format == ImageOutputFormat::Gif && model.supports_gif_output;
        let gif_settings = if want_gif {
            Some(resolve_gif_output_settings(gif_meta.as_ref(), model))
        } else {
            None
        };
        if want_gif && !model.supports_gif_input && has_gif_input {
            prompt.push_str("\n参考 GIF 已转换为按时间顺序排列的关键帧拼图，请将其理解为同一动画的不同时间点。");
        }
        if let (Some(meta), Some(settings)) = (gif_meta.as_ref(), gif_settings.as_ref()) {
            let avg_ms = meta
                .total_duration_ms
                .and_then(|tot| (meta.frame_count > 0).then(|| tot / meta.frame_count as u64))
                .or_else(|| settings.frame_duration_ms.map(u64::from))
                .unwrap_or(u64::from(DEFAULT_GIF_FRAME_DURATION_MS));
            let timing_hint = if meta.has_variable_frame_duration {
                format!("原始逐帧时长不一致；当前接口只支持统一时长时，平均每帧约 {avg_ms}ms，无法完全保留原始节奏。")
            } else if meta.has_frame_timing {
                format!("原始单帧时长约为 {avg_ms}ms。")
            } else {
                "未能读取完整的原始帧时序，请依据参考画面保持自然播放节奏。".to_string()
            };
            prompt.push_str(&format!(
                "\n参考 GIF 原始动画包含 {} 帧；请尽量保留完整动作变化，不要只生成首帧或静态图。{timing_hint}",
                meta.frame_count
            ));
        }

        let base = provider.base_url.trim_end_matches('/');
        let started = Instant::now();
        let http = self.resolve_http_client(base).await;

        let req_builder = if ref_images.is_empty() {
            let url = format!("{base}/images/generations");
            let mut body = json!({
                "model": model.model_id,
                "prompt": prompt.trim(),
                "n": 1
            });
            if let Some(gs) = &gif_settings {
                body["output_format"] = json!("gif");
                if let Some(fc) = gs.frame_count {
                    body["frame_count"] = json!(fc);
                }
                if let Some(fd) = gs.frame_duration_ms {
                    body["frame_duration_ms"] = json!(fd);
                }
            }
            http.post(&url).json(&body)
        } else {
            let url = format!("{base}/images/edits");
            let mut form = multipart::Form::new()
                .text("model", model.model_id.clone())
                .text("prompt", prompt.trim().to_string())
                .text("n", "1");
            if let Some(gs) = &gif_settings {
                form = form.text("output_format", "gif");
                if let Some(fc) = gs.frame_count {
                    form = form.text("frame_count", fc.to_string());
                }
                if let Some(fd) = gs.frame_duration_ms {
                    form = form.text("frame_duration_ms", fd.to_string());
                }
            }
            for (idx, (bytes, mime)) in ref_images.into_iter().enumerate() {
                let ext = mime.split('/').nth(1).unwrap_or("png");
                let part = multipart::Part::bytes(bytes)
                    .file_name(format!("reference_{}.{ext}", idx + 1))
                    .mime_str(&mime)
                    .map_err(|e| AttemptError::Failed { message: e.to_string(), status: None })?;
                form = form.part("image", part);
            }
            http.post(&url).multipart(form)
        };

        let resp = tokio::select! {
            _ = opts.cancel.cancelled() => return Err(AttemptError::Cancelled),
            res = req_builder
                .timeout(Duration::from_millis(timeout_ms.max(1000)))
                .header("Authorization", format!("Bearer {}", provider.api_key))
                .header("HTTP-Referer", "https://yuzubot.com")
                .header("X-Title", "Yuzu-Bot")
                .send() => res.map_err(|e| AttemptError::Failed { message: e.to_string(), status: None })?,
        };

        let status = resp.status();
        let raw_text = tokio::select! {
            _ = opts.cancel.cancelled() => return Err(AttemptError::Cancelled),
            res = resp.text() => res.map_err(|e| AttemptError::Failed { message: e.to_string(), status: Some(status.as_u16()) })?,
        };

        if !status.is_success() {
            let snippet: String = raw_text.chars().take(500).collect();
            return Err(AttemptError::Failed {
                message: format!("HTTP状态码: {}，响应: {snippet}", status.as_u16()),
                status: Some(status.as_u16()),
            });
        }

        let data: Value = serde_json::from_str(&raw_text).map_err(|_| AttemptError::Failed {
            message: format!("无法解析的响应: {}...", raw_text.chars().take(200).collect::<String>()),
            status: Some(status.as_u16()),
        })?;
        match parse_openai_response(&data, LlmRequestType::Image) {
            Ok(parsed) => {
                if let Some(tracker) = current_usage_tracker() {
                    tracker.record_success(parsed.usage.as_ref());
                }
                Ok(LlmResponse {
                    data: parsed.content,
                    model_id: model.model_id.clone(),
                    provider_id: provider.id.clone(),
                    finish_reason: parsed.finish_reason,
                    usage: parsed.usage,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    tool_calls: Vec::new(),
                    reasoning_content: None,
                })
            }
            Err(err_msg) => Err(AttemptError::Failed {
                message: format!("API业务错误: {err_msg}"),
                status: Some(status.as_u16()),
            }),
        }
    }
}

#[derive(Debug, Clone)]
struct AttemptOptions {
    response_format_json: bool,
    image_output_format: ImageOutputFormat,
    stream_delta: Option<StreamDeltaSink>,
    tools: Vec<Value>,
    tool_choice: Option<ToolChoice>,
    parallel_tool_calls: Option<bool>,
    cancel: CancellationToken,
}

enum AttemptError {
    Cancelled,
    Failed { message: String, status: Option<u16> },
}

struct GifOutputSettings {
    frame_count: Option<u32>,
    frame_duration_ms: Option<u32>,
}

fn resolve_gif_output_settings(
    meta: Option<&crate::media::GifMetadata>,
    model: &ModelDefinition,
) -> GifOutputSettings {
    let source_fc = meta.map(|m| m.frame_count).unwrap_or(0);
    let has_source = source_fc >= 2;
    let frame_count = if let Some(cfg_fc) = model.gif_frame_count {
        Some(cfg_fc.clamp(2, 16))
    } else if has_source && source_fc <= 16 {
        Some(source_fc as u32)
    } else if !has_source {
        Some(DEFAULT_GIF_FRAME_COUNT)
    } else {
        None
    };

    let inferred_dur = meta
        .and_then(|m| m.total_duration_ms)
        .zip(frame_count)
        .and_then(|(tot, fc)| (fc > 0).then(|| (tot as f64 / f64::from(fc)).round() as u32));
    let frame_duration_ms = if let Some(cfg_fd) = model.gif_frame_duration_ms {
        Some(cfg_fd.clamp(50, 2000))
    } else if has_source {
        inferred_dur.filter(|&d| (50..=2000).contains(&d))
    } else {
        Some(DEFAULT_GIF_FRAME_DURATION_MS)
    };

    GifOutputSettings { frame_count, frame_duration_ms }
}

fn is_openai_image_model(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    lower == "gpt-image" || lower.starts_with("gpt-image-")
}

fn payload_has_images(turns: &[ChatTurn]) -> bool {
    let target = turns
        .iter()
        .rev()
        .find(|t| t.role == "user")
        .or_else(|| turns.last());
    target.is_some_and(|t| t.parts.iter().any(|p| matches!(p, ContentPart::Image(_))))
}

fn convert_turns_to_openai_messages(
    turns: &[ChatTurn],
    allow_images: bool,
    model: &ModelDefinition,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(turns.len());
    for turn in turns {
        let role = match turn.role.as_str() {
            "system" => "system",
            "model" | "assistant" => "assistant",
            "tool" => "tool",
            _ => "user",
        };

        // Tool result messages map 1:1 to OpenAI `role: "tool"` messages.
        if role == "tool"
            || turn
                .parts
                .iter()
                .any(|p| matches!(p, ContentPart::ToolResult(_)))
        {
            for part in &turn.parts {
                if let ContentPart::ToolResult(tr) = part {
                    let mut msg = json!({
                        "role": "tool",
                        "tool_call_id": tr.tool_call_id,
                        "content": tr.content,
                    });
                    if !tr.tool_name.is_empty() {
                        msg["name"] = json!(tr.tool_name);
                    }
                    out.push(msg);
                }
            }
            continue;
        }

        let mut content_parts: Vec<Value> = Vec::new();
        let mut text_parts: Vec<String> = Vec::new();
        let mut tool_calls_json: Vec<Value> = Vec::new();
        let mut dropped_images = 0usize;
        let mut has_image = false;

        for part in &turn.parts {
            match part {
                ContentPart::Text(t) if !t.is_empty() => {
                    text_parts.push(t.clone());
                    content_parts.push(json!({ "type": "text", "text": t }));
                }
                ContentPart::Text(_) => {}
                ContentPart::ToolCall(tc) => {
                    let mut item = json!({
                        "id": tc.id,
                        "type": "function",
                        "function": {
                            "name": tc.name,
                            "arguments": tc.arguments_json,
                        }
                    });
                    if let Some(ref extra) = tc.provider_extra {
                        item["extra_content"] = extra.clone();
                    }
                    tool_calls_json.push(item);
                }
                ContentPart::ToolResult(_) => {}
                ContentPart::Image(img) => {
                    if !allow_images {
                        dropped_images += 1;
                        continue;
                    }
                    has_image = true;
                    let use_gif = img.mime_type == "image/gif" && model.supports_gif_input;
                    let (mime, b64) = if use_gif {
                        (img.mime_type.as_str(), img.data_b64.as_str())
                    } else if let Some(fb) = img.fallback_png_b64.as_deref() {
                        ("image/png", fb)
                    } else {
                        (img.mime_type.as_str(), img.data_b64.as_str())
                    };
                    content_parts.push(json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{mime};base64,{b64}") }
                    }));
                    if !use_gif && img.mime_type == "image/gif" && img.fallback_png_b64.is_some() {
                        let hint = "参考 GIF 已作为按时间顺序排列的关键帧拼图提供。";
                        text_parts.push(hint.to_string());
                        content_parts.push(json!({ "type": "text", "text": hint }));
                    }
                }
            }
        }

        if dropped_images > 0 {
            let note = format!(
                "【系统提示：这里有 {dropped_images} 张历史图片/临时图片，但当前目标模型是纯文本模型，图片内容已在可能的情况下由 Vision Relay 转述；未转述的旧图片不会直接发送给纯文本模型。】"
            );
            text_parts.push(note);
        }

        let joined_text = text_parts.join("\n");
        let content = if has_image {
            Value::Array(content_parts)
        } else if !tool_calls_json.is_empty() && joined_text.is_empty() {
            Value::Null
        } else {
            Value::String(joined_text)
        };
        let mut msg = json!({ "role": role, "content": content });
        if !tool_calls_json.is_empty() {
            msg["tool_calls"] = Value::Array(tool_calls_json);
        }
        if role == "assistant"
            && let Some(ref rc) = turn.reasoning_content
            && !rc.is_empty()
        {
            msg["reasoning_content"] = Value::String(rc.clone());
        }
        out.push(msg);
    }
    out
}

/// Incremental reassembler for OpenAI-compatible streamed `delta.tool_calls`.
/// Handles chunked `id`/`function.name`/`function.arguments`, `extra_content` passthrough,
/// and relays that omit `index` or send complete tool-call blocks in a single frame.
#[derive(Default)]
struct SseToolCallAssembler {
    entries: BTreeMap<usize, SseToolCallSlot>,
    next_fallback_idx: usize,
}

#[derive(Default)]
struct SseToolCallSlot {
    id: String,
    name: String,
    arguments: String,
    provider_extra: Option<Value>,
}

fn merge_json_value(dst: &mut Value, src: &Value) {
    match (dst, src) {
        (Value::Object(dst_map), Value::Object(src_map)) => {
            for (k, v) in src_map {
                if let Some(existing) = dst_map.get_mut(k) {
                    merge_json_value(existing, v);
                } else {
                    dst_map.insert(k.clone(), v.clone());
                }
            }
        }
        (dst_slot, src_val) => {
            *dst_slot = src_val.clone();
        }
    }
}

impl SseToolCallAssembler {
    fn push_delta_array(&mut self, arr: &[Value]) {
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let has_id = obj
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            let has_name = obj
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            let idx = if let Some(i) = obj.get("index").and_then(Value::as_u64) {
                let u = i as usize;
                self.next_fallback_idx = self.next_fallback_idx.max(u + 1);
                u
            } else if !has_id
                && !has_name
                && let Some(&last_idx) = self.entries.keys().next_back()
            {
                // Continuation chunk without `index` (arguments/extra_content only): attach to last slot.
                last_idx
            } else {
                let u = self.next_fallback_idx;
                self.next_fallback_idx += 1;
                u
            };
            let slot = self.entries.entry(idx).or_default();
            if let Some(id) = obj.get("id").and_then(Value::as_str)
                && !id.is_empty()
            {
                slot.id = id.to_string();
            }
            if let Some(extra) = obj.get("extra_content").filter(|v| !v.is_null()) {
                if let Some(existing) = slot.provider_extra.as_mut() {
                    merge_json_value(existing, extra);
                } else {
                    slot.provider_extra = Some(extra.clone());
                }
            }
            if let Some(func) = obj.get("function").and_then(Value::as_object) {
                if let Some(name) = func.get("name").and_then(Value::as_str)
                    && !name.is_empty()
                {
                    if slot.name.is_empty() {
                        slot.name = name.to_string();
                    } else if !slot.name.ends_with(name) && slot.name != name {
                        slot.name.push_str(name);
                    }
                }
                if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                    slot.arguments.push_str(args);
                } else if let Some(args_val) = func.get("arguments").filter(|v| v.is_object()) {
                    slot.arguments = args_val.to_string();
                }
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn into_openai_json_array(self) -> Vec<Value> {
        self.entries
            .into_iter()
            .enumerate()
            .filter_map(|(pos, (_, slot))| {
                if slot.name.trim().is_empty() {
                    return None;
                }
                let id = if slot.id.trim().is_empty() {
                    format!("call_sse_{pos}")
                } else {
                    slot.id
                };
                let args = if slot.arguments.is_empty() {
                    "{}".to_string()
                } else {
                    slot.arguments
                };
                let mut item = json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": slot.name,
                        "arguments": args,
                    }
                });
                if let Some(extra) = slot.provider_extra {
                    item["extra_content"] = extra;
                }
                Some(item)
            })
            .collect()
    }
}

static MARKDOWN_IMAGE_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"!\[[^\]]*\]\(([^)]+)\)").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static SSE_DATA_IMAGE_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"!\[[^\]]*\]\((data:image/[^)]+)\)").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

/// Incremental `<think>...</think>` / `<thought>...</thought>` filter so streamed deltas
/// never leak chain-of-thought tags to clients even when tags split across SSE chunks.
#[derive(Default)]
struct ThinkTagStreamFilter {
    in_think: bool,
    pending: String,
}

impl ThinkTagStreamFilter {
    fn push(&mut self, chunk: &str) -> String {
        self.pending.push_str(chunk);
        let mut out = String::new();
        loop {
            if self.in_think {
                if let Some((pos, len)) = Self::find_close_tag(&self.pending) {
                    self.pending.drain(..pos + len);
                    self.in_think = false;
                    continue;
                }
                // Keep at most 16 bytes in case a closing tag spans chunks
                let keep = self.pending.len().min(16);
                let mut cut = self.pending.len().saturating_sub(keep);
                while cut > 0 && !self.pending.is_char_boundary(cut) {
                    cut -= 1;
                }
                if cut > 0 {
                    self.pending.drain(..cut);
                }
                break;
            } else if let Some((pos, len)) = Self::find_open_tag(&self.pending) {
                out.push_str(&self.pending[..pos]);
                self.pending.drain(..pos + len);
                self.in_think = true;
                continue;
            } else if let Some(lt) = self.pending.rfind('<') {
                let tail = &self.pending[lt..];
                if tail.len() < 12 && Self::is_possible_tag_prefix(tail) {
                    out.push_str(&self.pending[..lt]);
                    self.pending.drain(..lt);
                    break;
                }
                out.push_str(&self.pending);
                self.pending.clear();
                break;
            } else {
                out.push_str(&self.pending);
                self.pending.clear();
                break;
            }
        }
        out
    }

    fn finish(&mut self) -> String {
        if self.in_think {
            self.pending.clear();
            String::new()
        } else {
            std::mem::take(&mut self.pending)
        }
    }

    fn find_open_tag(s: &str) -> Option<(usize, usize)> {
        let lower = s.to_ascii_lowercase();
        let mut best: Option<(usize, usize)> = None;
        for tag in ["<think>", "<thought>", "<thinking>"] {
            if let Some(p) = lower.find(tag)
                && best.is_none_or(|(bp, _)| p < bp)
            {
                best = Some((p, tag.len()));
            }
        }
        best
    }

    fn find_close_tag(s: &str) -> Option<(usize, usize)> {
        let lower = s.to_ascii_lowercase();
        let mut best: Option<(usize, usize)> = None;
        for tag in ["</think>", "</thought>", "</thinking>"] {
            if let Some(p) = lower.find(tag)
                && best.is_none_or(|(bp, _)| p < bp)
            {
                best = Some((p, tag.len()));
            }
        }
        best
    }

    fn is_possible_tag_prefix(tail: &str) -> bool {
        let lower = tail.to_ascii_lowercase();
        ["<think>", "<thought>", "<thinking>"]
            .iter()
            .any(|t| t.starts_with(&lower))
    }
}

/// Reads an HTTP response incrementally via `reqwest::Response::chunk()`.
/// If the stream contains SSE `data: ` lines, emits visible content deltas live to `delta_sink`
/// and returns the assembled OpenAI-compatible JSON document; otherwise returns the raw text.
async fn read_sse_or_json_stream(
    mut resp: reqwest::Response,
    req_type: LlmRequestType,
    delta_sink: Option<&StreamDeltaSink>,
    cancel: &CancellationToken,
) -> Result<(String, Option<Value>), AttemptError> {
    let mut raw_bytes: Vec<u8> = Vec::new();
    let mut line_buf = String::new();
    let mut saw_sse_data = false;
    let mut accumulated = String::new();
    let mut accumulated_reasoning = String::new();
    let mut tool_assembler = SseToolCallAssembler::default();
    let mut usage: Option<Value> = None;
    let mut finish_reason: Option<String> = None;
    let mut think_filter = ThinkTagStreamFilter::default();

    let mut process_line = |line: &str| {
        let clean = line.trim_end_matches('\r');
        let Some(rest) = clean.strip_prefix("data:") else {
            return;
        };
        let trimmed = rest.trim();
        if trimmed.is_empty() {
            return;
        }
        saw_sse_data = true;
        if trimmed == "[DONE]" {
            return;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if let Some(u) = chunk.get("usage")
            && !u.is_null()
        {
            usage = Some(u.clone());
        }
        if let Some(choice) = chunk.get("choices").and_then(|c| c.get(0)) {
            if let Some(fr) = choice
                .get("finish_reason")
                .or_else(|| choice.get("finishReason"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                finish_reason = Some(fr.to_ascii_lowercase());
            }
            if let Some(delta) = choice.get("delta") {
                if let Some(rc) = delta.get("reasoning_content").and_then(Value::as_str) {
                    // Never emit reasoning_content to visible stream_delta; keep for same-turn passthrough only.
                    accumulated_reasoning.push_str(rc);
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                    tool_assembler.push_delta_array(tcs);
                }
                if let Some(dc) = delta.get("content").and_then(Value::as_str) {
                    accumulated.push_str(dc);
                    if let Some(sink) = delta_sink {
                        let visible = think_filter.push(dc);
                        if !visible.is_empty() {
                            sink.emit(&visible);
                        }
                    }
                }
            }
        }
    };

    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(AttemptError::Cancelled),
            c = resp.chunk() => c.map_err(|e| AttemptError::Failed {
                message: e.to_string(),
                status: None,
            })?,
        };
        let Some(bytes) = next else {
            break;
        };
        raw_bytes.extend_from_slice(&bytes);
        line_buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(nl) = line_buf.find('\n') {
            let line: String = line_buf.drain(..=nl).collect();
            process_line(line.trim_end_matches('\n'));
        }
    }
    if !line_buf.is_empty() {
        let tail = std::mem::take(&mut line_buf);
        process_line(&tail);
    }
    if saw_sse_data {
        if let Some(sink) = delta_sink {
            let rem = think_filter.finish();
            if !rem.is_empty() {
                sink.emit(&rem);
            }
        }
        let mut message = json!({ "content": accumulated });
        if !accumulated_reasoning.is_empty() {
            message["reasoning_content"] = Value::String(accumulated_reasoning);
        }
        if !tool_assembler.is_empty() {
            let tcs = tool_assembler.into_openai_json_array();
            if !tcs.is_empty() {
                message["tool_calls"] = Value::Array(tcs);
            }
        }
        if req_type == LlmRequestType::Image
            && let Some(cap) = SSE_DATA_IMAGE_RE.captures(&accumulated)
        {
            message["images"] = json!([{ "image_url": { "url": &cap[1] } }]);
        }
        let mut choice = json!({ "message": message });
        if let Some(fr) = finish_reason {
            choice["finish_reason"] = json!(fr);
        }
        let mut doc = json!({ "choices": [choice] });
        if let Some(u) = usage {
            doc["usage"] = u;
        }
        return Ok((String::new(), Some(doc)));
    }

    let raw_text = String::from_utf8_lossy(&raw_bytes).into_owned();
    Ok((raw_text, None))
}

fn parse_sse_stream_response(stream_text: &str, req_type: LlmRequestType) -> Value {
    let mut accumulated = String::new();
    let mut accumulated_reasoning = String::new();
    let mut tool_assembler = SseToolCallAssembler::default();
    let mut usage: Option<Value> = None;
    let mut finish_reason: Option<String> = None;

    for line in stream_text.lines() {
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        let trimmed = rest.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(u) = chunk.get("usage")
            && !u.is_null()
        {
            usage = Some(u.clone());
        }
        if let Some(choice) = chunk.get("choices").and_then(|c| c.get(0)) {
            if let Some(fr) = choice
                .get("finish_reason")
                .or_else(|| choice.get("finishReason"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                finish_reason = Some(fr.to_ascii_lowercase());
            }
            if let Some(delta) = choice.get("delta") {
                if let Some(rc) = delta.get("reasoning_content").and_then(Value::as_str) {
                    accumulated_reasoning.push_str(rc);
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                    tool_assembler.push_delta_array(tcs);
                }
                if let Some(dc) = delta.get("content").and_then(Value::as_str) {
                    accumulated.push_str(dc);
                }
            }
        }
    }

    let mut message = json!({ "content": accumulated });
    if !accumulated_reasoning.is_empty() {
        message["reasoning_content"] = Value::String(accumulated_reasoning);
    }
    if !tool_assembler.is_empty() {
        let tcs = tool_assembler.into_openai_json_array();
        if !tcs.is_empty() {
            message["tool_calls"] = Value::Array(tcs);
        }
    }
    if req_type == LlmRequestType::Image
        && let Some(cap) = SSE_DATA_IMAGE_RE.captures(&accumulated)
    {
        message["images"] = json!([{ "image_url": { "url": &cap[1] } }]);
    }

    let mut choice = json!({ "message": message });
    if let Some(fr) = finish_reason {
        choice["finish_reason"] = json!(fr);
    }
    let mut doc = json!({ "choices": [choice] });
    if let Some(u) = usage {
        doc["usage"] = u;
    }
    doc
}

struct ParsedOpenAiResponse {
    content: String,
    finish_reason: Option<String>,
    usage: Option<TokenUsage>,
    tool_calls: Vec<ToolCallBlock>,
    reasoning_content: Option<String>,
}

fn parse_tool_calls_from_message(msg: &Value) -> Vec<ToolCallBlock> {
    let Some(arr) = msg.get("tool_calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let func = obj.get("function").and_then(Value::as_object);
        let name = func
            .and_then(|f| f.get("name").and_then(Value::as_str))
            .or_else(|| obj.get("name").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("call_{idx}"));
        let arguments_json = match func.and_then(|f| f.get("arguments")) {
            Some(Value::String(s)) => s.clone(),
            Some(v) if !v.is_null() => v.to_string(),
            _ => "{}".to_string(),
        };
        let provider_extra = obj
            .get("extra_content")
            .filter(|v| !v.is_null())
            .cloned();
        out.push(ToolCallBlock {
            id,
            name,
            arguments_json,
            provider_extra,
        });
    }
    out
}

fn parse_openai_response(
    data: &Value,
    req_type: LlmRequestType,
) -> Result<ParsedOpenAiResponse, String> {
    if let Some(err) = data.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| err.as_str().map(ToString::to_string))
            .unwrap_or_else(|| err.to_string());
        return Err(msg);
    }

    let usage = data.get("usage").and_then(TokenUsage::from_json);

    match req_type {
        LlmRequestType::Chat => {
            let choice = data.get("choices").and_then(|c| c.get(0));
            let message = choice.and_then(|c| c.get("message"));
            let text = message
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let reasoning_content = message
                .and_then(|m| m.get("reasoning_content"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let tool_calls = message
                .map(parse_tool_calls_from_message)
                .unwrap_or_default();
            let finish_reason = choice
                .and_then(|c| c.get("finish_reason").or_else(|| c.get("finishReason")))
                .or_else(|| {
                    data.get("candidates")
                        .and_then(|c| c.get(0))
                        .and_then(|c| c.get("finishReason"))
                })
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());

            // Content may legitimately be null or empty when the model issues native tool_calls.
            if !text.trim().is_empty() || !tool_calls.is_empty() {
                return Ok(ParsedOpenAiResponse {
                    content: text.to_string(),
                    finish_reason,
                    usage,
                    tool_calls,
                    reasoning_content,
                });
            }
            Err("AI返回了空消息。这可能是由于内容安全策略或模型内部错误。".to_string())
        }
        LlmRequestType::Image => {
            let mk_img = |s: String| ParsedOpenAiResponse {
                content: s,
                finish_reason: None,
                usage: usage.clone(),
                tool_calls: Vec::new(),
                reasoning_content: None,
            };
            // 1. data.data[0].url
            if let Some(url) = data
                .get("data")
                .and_then(|d| d.get(0))
                .and_then(|item| item.get("url"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Ok(mk_img(url.to_string()));
            }
            // 2. data.choices[0].message.images[0].image_url.url / .url
            if let Some(img0) = data
                .get("choices")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("images"))
                .and_then(|imgs| imgs.get(0))
                && let Some(url) = img0
                    .get("image_url")
                    .and_then(|u| u.get("url"))
                    .or_else(|| img0.get("url"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                return Ok(mk_img(url.to_string()));
            }
            // 3. Markdown image link in choices[0].message.content
            if let Some(content) = data
                .get("choices")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                && let Some(cap) = MARKDOWN_IMAGE_RE.captures(content)
            {
                return Ok(mk_img(cap[1].to_string()));
            }
            // 4. data.data[0].b64_json
            if let Some(item) = data.get("data").and_then(|d| d.get(0))
                && let Some(b64) = item.get("b64_json").and_then(Value::as_str).filter(|s| !s.is_empty())
            {
                let mime = BASE64_STD
                    .decode(b64)
                    .ok()
                    .and_then(|buf| detect_image_mime(&buf))
                    .or_else(|| {
                        item.get("mime_type")
                            .or_else(|| data.get("mime_type"))
                            .and_then(Value::as_str)
                            .filter(|m| m.starts_with("image/"))
                    })
                    .or_else(|| {
                        match item
                            .get("output_format")
                            .or_else(|| item.get("format"))
                            .or_else(|| data.get("output_format"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase()
                            .as_str()
                        {
                            "gif" => Some("image/gif"),
                            "jpeg" | "jpg" => Some("image/jpeg"),
                            "webp" => Some("image/webp"),
                            "png" => Some("image/png"),
                            _ => None,
                        }
                    })
                    .unwrap_or("image/png");
                return Ok(mk_img(format!("data:{mime};base64,{b64}")));
            }
            // 5. Fallback plain text explanation
            if let Some(content) = data
                .get("choices")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return Ok(mk_img(content.to_string()));
            }
            Err("AI返回了空响应，既未生成图片也未提供文本说明。".to_string())
        }
    }
}

fn compute_model_score(entry: &ModelStatusEntry) -> f64 {
    let total = entry.success_count + entry.fail_count;
    if total == 0 {
        return 0.0;
    }
    let success_rate = entry.success_count as f64 / total as f64;
    let latency_score = if entry.avg_latency_ms > 0.0 {
        (1.0 - entry.avg_latency_ms / 30_000.0).max(0.0)
    } else {
        0.5
    };
    success_rate * 0.7 + latency_score * 0.3
}

/// Stable-order candidates by health: healthy/half-open candidates stay in exact config order;
/// cooling candidates are demoted behind them sorted by earliest cooldown expiry (never dropped).
fn order_pool_by_cooldown(pool: Vec<PoolCandidate>, tracker: &CooldownTracker, now: Instant) -> Vec<PoolCandidate> {
    let mut healthy = Vec::with_capacity(pool.len());
    let mut cooling: Vec<(Instant, usize, PoolCandidate)> = Vec::new();
    for (idx, cand) in pool.into_iter().enumerate() {
        if let Some(until) = tracker.active_cooldown_until(&cand.provider.id, &cand.status_key, now) {
            cooling.push((until, idx, cand));
        } else {
            healthy.push(cand);
        }
    }
    cooling.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    healthy.extend(cooling.into_iter().map(|(_, _, c)| c));
    healthy
}

/// Demote every remaining candidate from a provider that just suffered a provider-scope failure
/// to the tail of the current request's pool, while preserving relative order among healthy
/// providers first so every distinct provider gets a turn before retrying any degraded provider.
fn demote_provider_in_pool(pool: &mut Vec<PoolCandidate>, failed_provider_id: &str) -> bool {
    let had_other = pool.iter().any(|c| c.provider.id != failed_provider_id);
    if !had_other {
        return false;
    }
    let first_was_same = pool.first().is_some_and(|c| c.provider.id == failed_provider_id);
    let mut others = Vec::with_capacity(pool.len());
    let mut same = Vec::new();
    for cand in pool.drain(..) {
        if cand.provider.id == failed_provider_id {
            same.push(cand);
        } else {
            others.push(cand);
        }
    }
    let moved = first_was_same || !same.is_empty();
    others.extend(same);
    *pool = others;
    moved
}

fn backoff_delay_ms(attempt: usize) -> u64 {
    let exp = 2u64.saturating_pow(attempt.saturating_sub(1).min(10) as u32);
    let base = RETRY_BACKOFF_BASE_MS.saturating_mul(exp).min(RETRY_BACKOFF_MAX_MS);
    let jitter = rand::rng().random_range(0..100u64);
    base + jitter
}

async fn wait_with_cancel(delay_ms: u64, cancel: &CancellationToken) -> Result<(), AttemptError> {
    tokio::select! {
        _ = cancel.cancelled() => Err(AttemptError::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => Ok(()),
    }
}

#[async_trait]
impl LlmBackend for AiClient {
    async fn make_request(
        &self,
        turns: &[ChatTurn],
        opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        if opts.cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let cfg = self.config_store.get();
        let mut pool = self.resolve_pool(&cfg, opts.model_group, opts.request_type);
        let task_label = match opts.request_type {
            LlmRequestType::Chat => "对话",
            LlmRequestType::Image => "绘图",
        };

        if opts.request_type == LlmRequestType::Image && opts.image_output_format == ImageOutputFormat::Gif {
            pool.retain(|c| is_openai_image_model(&c.model.model_id) && c.model.supports_gif_output);
            if pool.is_empty() {
                return Err(LlmError::GifOutputUnsupported(format!(
                    "模型组 [{}] 没有声明支持 GIF 输出的直连 gpt-image 绘图模型。请在 models_config.yaml 对支持动画输出的 gpt-image 模型设置 supports_gif_output: true。",
                    opts.model_group
                )));
            }
        }

        let has_images = opts.request_type == LlmRequestType::Chat && payload_has_images(turns);
        if has_images && !pool.is_empty() {
            let mm_pool: Vec<_> = pool.into_iter().filter(|c| c.model.multimodal).collect();
            if mm_pool.is_empty() {
                return Err(LlmError::NoAvailableModels(format!(
                    "模型组 [{}] 当前筛选范围内没有可用的多模态对话模型，无法直接处理图片。",
                    opts.model_group
                )));
            }
            pool = mm_pool;
        }

        if opts.request_type == LlmRequestType::Chat && !opts.tools.is_empty() && !pool.is_empty() {
            let native_pool: Vec<_> = pool
                .into_iter()
                .filter(|c| c.model.supports_native_tools)
                .collect();
            if native_pool.is_empty() {
                return Err(LlmError::NoAvailableModels(format!(
                    "模型组 [{}] 当前没有支持原生 Function Calling 的对话模型。",
                    opts.model_group
                )));
            }
            pool = native_pool;
        }

        if pool.is_empty() {
            return Err(LlmError::NoAvailableModels(format!(
                "模型组 [{}] 中没有可用的 [{}] 模型。",
                opts.model_group, task_label
            )));
        }

        let now = Instant::now();
        {
            let cd = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
            pool = order_pool_by_cooldown(pool, &cd, now);
        }

        let candidate_count = pool.len();
        let timeout_ms = Self::resolve_timeout_ms(
            &cfg,
            opts.request_type,
            opts.max_tokens,
            opts.model_group,
            has_images,
        );
        // `MODEL_MAX_ATTEMPTS: 0` means unlimited (scan all candidates within time budget).
        let configured_max = if cfg.models.features.model_max_attempts == 0 {
            candidate_count
        } else {
            cfg.models.features.model_max_attempts
        };
        let max_attempts = opts
            .max_attempts
            .filter(|&n| n > 0)
            .map_or(configured_max, |n| n.min(configured_max));

        // Failover total budget only applies to normal chat/tool calls (long/image requests use their own long timeouts).
        let is_long_or_image = opts.request_type == LlmRequestType::Image
            || opts.max_tokens > 16_384
            || opts.model_group == ModelGroup::Ultra;
        let budget_ms = if is_long_or_image {
            0
        } else {
            cfg.models.features.model_failover_budget_ms
        };
        let failover_started = Instant::now();

        let attempt_opts = AttemptOptions {
            response_format_json: opts.response_format_json,
            image_output_format: opts.image_output_format,
            stream_delta: opts.stream_delta.clone(),
            tools: opts.tools.clone(),
            tool_choice: opts.tool_choice.clone(),
            parallel_tool_calls: opts.parallel_tool_calls,
            cancel: opts.cancel.clone(),
        };

        let mut attempt = 0usize;
        let mut stopped_by_budget = false;
        let mut last_errors = Vec::new();
        while !pool.is_empty() && attempt < max_attempts {
            let mut effective_timeout_ms = timeout_ms;
            if attempt > 0 && budget_ms > 0 {
                let elapsed_total = failover_started.elapsed().as_millis() as u64;
                let remaining_budget = budget_ms.saturating_sub(elapsed_total);
                if remaining_budget < MIN_BUDGET_ATTEMPT_TIMEOUT_MS {
                    stopped_by_budget = true;
                    break;
                }
                effective_timeout_ms = timeout_ms.min(remaining_budget);
            }
            if attempt > 0
                && wait_with_cancel(backoff_delay_ms(attempt), &opts.cancel)
                    .await
                    .is_err()
            {
                return Err(LlmError::Cancelled);
            }
            let cand = pool.remove(0);
            attempt += 1;
            let started = Instant::now();

            match self
                .attempt_request(
                    opts.request_type,
                    turns,
                    &cand.provider,
                    &cand.model,
                    opts.max_tokens,
                    effective_timeout_ms,
                    &attempt_opts,
                )
                .await
            {
                Ok(resp) => {
                    let elapsed = started.elapsed().as_millis() as u64;
                    {
                        let mut cd = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
                        cd.record_success(&cand.provider.id, &cand.status_key);
                    }
                    self.record_model_success(&cand.status_key, elapsed);
                    self.record_provider_success(&cand.provider.id);
                    self.schedule_model_status_save();
                    let tok_note = format_token_usage_note(resp.usage.as_ref());
                    let attempt_note = if attempt > 1 {
                        format!(" · 第{attempt}次尝试")
                    } else {
                        String::new()
                    };
                    info!(
                        "• 模型生成 [{}] | {}/{} ({:.2}s{}{})",
                        opts.stage,
                        cand.provider.name,
                        cand.model.model_id,
                        elapsed as f64 / 1000.0,
                        tok_note,
                        attempt_note,
                    );
                    return Ok(resp);
                }
                Err(AttemptError::Cancelled) => return Err(LlmError::Cancelled),
                Err(AttemptError::Failed { message, status }) => {
                    let elapsed = started.elapsed().as_millis() as u64;
                    let classified = classify_request_error(&message, status);
                    if classified.is_context_overflow {
                        // Context window overflow is a prompt-size condition, not a broken model/provider.
                        // Return structured `LlmError::ContextLengthExceeded` immediately (even when
                        // `suppress_error_details` is enabled) so `NativeAgentEngine` can prune/compact
                        // and transparently retry without cooling down the healthy model pool.
                        let safe_err = sanitize_log_text(&message);
                        warn!(
                            "• 上下文超限 [{}] | {}/{} ({:.2}s): {}",
                            opts.stage,
                            cand.provider.name,
                            cand.model.model_id,
                            elapsed as f64 / 1000.0,
                            safe_err,
                        );
                        return Err(LlmError::ContextLengthExceeded(if opts.suppress_error_details {
                            "当前会话上下文超出模型窗口上限".to_string()
                        } else {
                            safe_err
                        }));
                    }
                    let cooled_secs = {
                        let mut cd = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
                        cd.record_failure(
                            &cand.provider.id,
                            &cand.status_key,
                            classified.scope,
                            classified.quota_exhausted,
                            Instant::now(),
                        )
                    };
                    if classified.scope == ErrorScope::Provider
                        && demote_provider_in_pool(&mut pool, &cand.provider.id)
                    {
                        if let (Some(next), Some(tracker)) = (pool.first(), current_usage_tracker()) {
                            tracker.emit_failover(FailoverEvent {
                                stage: opts.stage.clone(),
                                from_provider: cand.provider.name.clone(),
                                from_model: cand.model.model_id.clone(),
                                to_provider: next.provider.name.clone(),
                                to_model: next.model.model_id.clone(),
                                reason: "供应商级失败".to_string(),
                                scope: ErrorScope::Provider,
                                http_status: classified.status,
                                elapsed_ms: elapsed,
                            });
                        }
                    } else if !pool.is_empty()
                        && attempt < max_attempts
                        && let (Some(next), Some(tracker)) = (pool.first(), current_usage_tracker())
                    {
                        tracker.emit_failover(FailoverEvent {
                            stage: opts.stage.clone(),
                            from_provider: cand.provider.name.clone(),
                            from_model: cand.model.model_id.clone(),
                            to_provider: next.provider.name.clone(),
                            to_model: next.model.model_id.clone(),
                            reason: "模型调用失败".to_string(),
                            scope: classified.scope,
                            http_status: classified.status,
                            elapsed_ms: elapsed,
                        });
                    }
                    self.record_model_fail(&cand.status_key);
                    self.record_provider_fail(&cand.provider.id, &message);
                    self.schedule_model_status_save();
                    let safe_err = sanitize_log_text(&message);
                    if let Some(secs) = cooled_secs {
                        self.emit_telemetry(LlmTelemetryEvent::CooldownTriggered {
                            stage: opts.stage.clone(),
                            provider_id: cand.provider.id.clone(),
                            provider_name: cand.provider.name.clone(),
                            model_id: cand.model.model_id.clone(),
                            scope: classified.scope,
                            quota_exhausted: classified.quota_exhausted,
                            cooldown_secs: secs,
                            http_status: classified.status,
                            reason: safe_err.chars().take(320).collect(),
                        });
                    }
                    let cooldown_note = cooled_secs
                        .map(|s| format!(" · 冷却{s}s"))
                        .unwrap_or_default();
                    warn!(
                        "• 模型容灾 [{}] | {}/{} 第{}次失败 ({:.2}s · {:?} · score={:.2}{}): {}",
                        opts.stage,
                        cand.provider.name,
                        cand.model.model_id,
                        attempt,
                        elapsed as f64 / 1000.0,
                        classified.scope,
                        cand.score,
                        cooldown_note,
                        safe_err,
                    );
                    if opts.suppress_error_details {
                        last_errors.push(format!("[{}-{}]: 上游调用失败", cand.provider.name, cand.model.model_id));
                    } else {
                        last_errors.push(format!("[{}-{}]: {safe_err}", cand.provider.name, cand.model.model_id));
                    }
                }
            }
        }

        let remaining = candidate_count.saturating_sub(attempt);
        let summary = if stopped_by_budget && remaining > 0 {
            format!(
                "本轮已尝试 {attempt}/{candidate_count} 个候选模型，受容灾总时间预算 MODEL_FAILOVER_BUDGET_MS={budget_ms}ms 限制提前结束，仍有 {remaining} 个候选未尝试。"
            )
        } else if remaining > 0 {
            format!(
                "本轮已尝试 {attempt}/{candidate_count} 个候选模型，受 MODEL_MAX_ATTEMPTS={max_attempts} 限制，仍有 {remaining} 个候选未尝试。"
            )
        } else {
            format!("本轮已尝试全部 {attempt} 个候选模型。")
        };
        let err_msg = if opts.suppress_error_details {
            format!("模型组 [{}] 容灾失败：{summary}", opts.model_group)
        } else {
            format!(
                "模型组 [{}] 容灾失败：{summary}\n具体错误:\n{}",
                opts.model_group,
                last_errors.join("\n")
            )
        };
        error!(stage = %opts.stage, error = %err_msg, "all model candidates failed");
        self.emit_telemetry(LlmTelemetryEvent::PoolExhausted {
            stage: opts.stage.clone(),
            model_group: opts.model_group.to_string(),
            attempts: attempt,
            candidate_count,
            stopped_by_budget,
            summary: summary.clone(),
        });
        Err(LlmError::RequestFailed(err_msg))
    }

    async fn quick_intent_request(
        &self,
        turns: &[ChatTurn],
        opts: &QuickIntentOptions,
        validator: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
    ) -> Result<Option<LlmResponse>, LlmError> {
        let cfg = self.config_store.get();
        let raw_candidates = self.intent_models(&cfg, opts.require_multimodal);
        if raw_candidates.is_empty() {
            return Ok(None);
        }
        let mut pool: Vec<PoolCandidate> = raw_candidates
            .into_iter()
            .map(|(provider, model)| {
                let status_key = model.status_key();
                PoolCandidate {
                    provider,
                    model,
                    status_key,
                    score: 0.0,
                }
            })
            .collect();
        {
            let cd = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
            pool = order_pool_by_cooldown(pool, &cd, Instant::now());
        }
        let max_attempts = opts
            .max_attempts
            .filter(|&n| n > 0)
            .map_or(pool.len(), |n| n.min(pool.len()));
        let base_max_tokens = opts.max_tokens.max(256);
        let attempt_opts = AttemptOptions {
            response_format_json: opts.response_format_json,
            image_output_format: ImageOutputFormat::Default,
            stream_delta: None,
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            cancel: opts.cancel.clone(),
        };

        let mut empty_retried = false;
        let mut tried = 0usize;
        while !pool.is_empty() && tried < max_attempts {
            if opts.cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            let cand = pool.remove(0);
            tried += 1;
            let provider = cand.provider;
            let model = cand.model;
            let status_key = cand.status_key;
            let started = Instant::now();
            let mut res = self
                .attempt_request(
                    LlmRequestType::Chat,
                    turns,
                    &provider,
                    &model,
                    base_max_tokens,
                    30_000,
                    &attempt_opts,
                )
                .await;

            if let Err(AttemptError::Failed { ref message, .. }) = res
                && opts.retry_on_empty_response
                && !empty_retried
                && message.contains("AI返回了空消息")
            {
                empty_retried = true;
                let mut retry_turns = turns.to_vec();
                if let Some(first) = retry_turns.first_mut()
                    && first.role == "system"
                {
                    first.parts.push(ContentPart::Text(EMPTY_INTENT_RETRY_INSTRUCTION.to_string()));
                }
                res = self
                    .attempt_request(
                        LlmRequestType::Chat,
                        &retry_turns,
                        &provider,
                        &model,
                        base_max_tokens,
                        30_000,
                        &attempt_opts,
                    )
                    .await;
            }

            if let Ok(ref ok_resp) = res
                && let Some(validate) = validator
                && !validate(ok_resp)
            {
                let truncated = ok_resp.finish_reason.as_deref().is_some_and(|fr| {
                    fr.eq_ignore_ascii_case("length") || fr.eq_ignore_ascii_case("max_tokens")
                });
                if opts.retry_on_truncated_or_invalid
                    && truncated
                    && base_max_tokens < 16_384
                    && !opts.cancel.is_cancelled()
                {
                    let expanded = (base_max_tokens.saturating_mul(2)).clamp(2048, 16_384);
                    res = self
                        .attempt_request(
                            LlmRequestType::Chat,
                            turns,
                            &provider,
                            &model,
                            expanded,
                            30_000,
                            &attempt_opts,
                        )
                        .await;
                }
                if let Ok(ref recheck) = res
                    && !validate(recheck)
                {
                    continue;
                }
            }

            let elapsed = started.elapsed().as_millis() as u64;
            match res {
                Ok(ok_resp) => {
                    {
                        let mut cd = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
                        cd.record_success(&provider.id, &status_key);
                    }
                    self.record_model_success(&status_key, elapsed);
                    self.record_provider_success(&provider.id);
                    self.schedule_model_status_save();
                    let tok_note = format_token_usage_note(ok_resp.usage.as_ref());
                    info!(
                        "• 意图模型 [{}] | {}/{} ({:.2}s{})",
                        opts.stage,
                        provider.name,
                        model.model_id,
                        elapsed as f64 / 1000.0,
                        tok_note,
                    );
                    return Ok(Some(ok_resp));
                }
                Err(AttemptError::Cancelled) => {
                    // Explicit contract: cancellation MUST NOT record model/provider failure!
                    return Err(LlmError::Cancelled);
                }
                Err(AttemptError::Failed { message, status }) => {
                    let classified = classify_request_error(&message, status);
                    let cooled_secs = {
                        let mut cd = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
                        cd.record_failure(
                            &provider.id,
                            &status_key,
                            classified.scope,
                            classified.quota_exhausted,
                            Instant::now(),
                        )
                    };
                    if classified.scope == ErrorScope::Provider {
                        demote_provider_in_pool(&mut pool, &provider.id);
                    }
                    self.record_model_fail(&status_key);
                    self.record_provider_fail(&provider.id, &message);
                    self.schedule_model_status_save();
                    let safe_err = sanitize_log_text(&message);
                    if let Some(secs) = cooled_secs {
                        self.emit_telemetry(LlmTelemetryEvent::CooldownTriggered {
                            stage: opts.stage.clone(),
                            provider_id: provider.id.clone(),
                            provider_name: provider.name.clone(),
                            model_id: model.model_id.clone(),
                            scope: classified.scope,
                            quota_exhausted: classified.quota_exhausted,
                            cooldown_secs: secs,
                            http_status: classified.status,
                            reason: safe_err.chars().take(320).collect(),
                        });
                    }
                    let cooldown_note = cooled_secs
                        .map(|s| format!(" · 冷却{s}s"))
                        .unwrap_or_default();
                    warn!(
                        "• 意图模型失败 [{}] | {}/{} ({:.2}s · {:?}{}): {}",
                        opts.stage,
                        provider.name,
                        model.model_id,
                        elapsed as f64 / 1000.0,
                        classified.scope,
                        cooldown_note,
                        safe_err,
                    );
                }
            }
        }
        Ok(None)
    }

    fn has_intent_models(&self) -> bool {
        let cfg = self.config_store.get();
        !self.intent_models(&cfg, false).is_empty()
    }

    fn has_multimodal_intent_model(&self) -> bool {
        let cfg = self.config_store.get();
        !self.intent_models(&cfg, true).is_empty()
    }

    fn model_pool_view(&self) -> ModelPoolView {
        let cfg = self.config_store.get();
        let mut available_chat = Vec::new();
        let mut available_draw = Vec::new();
        let mut supports_gif_output = BTreeMap::new();
        for g in ModelGroup::all() {
            if !self.resolve_pool(&cfg, g, LlmRequestType::Chat).is_empty() {
                available_chat.push(g);
            }
            let draw = self.resolve_pool(&cfg, g, LlmRequestType::Image);
            if !draw.is_empty() {
                available_draw.push(g);
            }
            let gif_ok = draw
                .iter()
                .any(|c| is_openai_image_model(&c.model.model_id) && c.model.supports_gif_output);
            supports_gif_output.insert(g, gif_ok);
        }
        ModelPoolView {
            default_group: cfg.models.features.default_model_group,
            available_chat,
            available_draw,
            supports_gif_output,
        }
    }

    fn model_group_status_snapshot(&self) -> Value {
        let cfg = self.config_store.get();
        let status_guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let cd_guard = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let mut groups = serde_json::Map::new();

        for g in ModelGroup::all() {
            let entry = cfg.models.model_groups.get(g);
            let map_list = |refs: &[String]| -> Vec<Value> {
                refs.iter()
                    .filter_map(|r| cfg.models.resolve_model_reference(r, None))
                    .map(|m| {
                        let key = m.status_key();
                        let provider_name = cfg
                            .models
                            .providers
                            .iter()
                            .find(|p| p.id == m.provider_id)
                            .map_or(m.provider_id.as_str(), |p| p.name.as_str());
                        let st = status_guard.models.get(&key).cloned().unwrap_or_default();
                        let disabled = cfg.disabled_models.contains(&key);
                        let cooldown_remaining_secs = cd_guard
                            .remaining_secs_model(&key, now)
                            .max(cd_guard.remaining_secs_provider(&m.provider_id, now));
                        json!({
                            "id": m.id,
                            "model_id": m.model_id,
                            "alias": m.alias,
                            "provider_id": m.provider_id,
                            "provider": provider_name,
                            "status_key": key,
                            "multimodal": m.multimodal,
                            "per_call": m.per_call,
                            "disabled": disabled,
                            "cooldown_remaining_secs": cooldown_remaining_secs,
                            "success_count": st.success_count,
                            "fail_count": st.fail_count,
                            "avg_latency_ms": st.avg_latency_ms.round() as u64,
                            "last_used": st.last_used,
                        })
                    })
                    .collect()
            };
            groups.insert(
                g.as_str().to_string(),
                json!({
                    "chat": map_list(&entry.chat_models),
                    "draw": map_list(&entry.draw_models),
                }),
            );
        }

        let providers: Vec<Value> = cfg
            .models
            .providers
            .iter()
            .map(|p| {
                let st: ProviderStatusEntry = status_guard.providers.get(&p.id).cloned().unwrap_or_default();
                let cooldown_remaining_secs = cd_guard.remaining_secs_provider(&p.id, now);
                json!({
                    "id": p.id,
                    "name": p.name,
                    "cooldown_remaining_secs": cooldown_remaining_secs,
                    "success_count": st.success_count,
                    "fail_count": st.fail_count,
                    "last_used": st.last_used,
                    "last_error": st.last_error,
                })
            })
            .collect();

        json!({
            "default_group": cfg.models.features.default_model_group.as_str(),
            "groups": groups,
            "providers": providers,
            "updated_at": status_guard._meta.updated_at,
        })
    }

    fn list_model_test_targets(&self) -> Vec<ModelTestTarget> {
        let cfg = self.config_store.get();
        let mut seen: BTreeMap<String, (ModelDefinition, Vec<LlmRequestType>)> = BTreeMap::new();
        let mut add = |m: &ModelDefinition, t: LlmRequestType| {
            let key = m.status_key();
            let entry = seen.entry(key).or_insert_with(|| (m.clone(), Vec::new()));
            if !entry.1.contains(&t) {
                entry.1.push(t);
            }
        };
        for g in ModelGroup::all() {
            let entry = cfg.models.model_groups.get(g);
            for r in &entry.chat_models {
                if let Some(m) = cfg.models.resolve_model_reference(r, None) {
                    add(m, LlmRequestType::Chat);
                }
            }
            for r in &entry.draw_models {
                if let Some(m) = cfg.models.resolve_model_reference(r, None) {
                    add(m, LlmRequestType::Image);
                }
            }
        }
        for m in &cfg.models.models {
            seen.entry(m.status_key())
                .or_insert_with(|| (m.clone(), vec![LlmRequestType::Chat]));
        }

        let mut targets = Vec::new();
        for (_, (m, types)) in seen {
            let provider_name = cfg
                .models
                .providers
                .iter()
                .find(|p| p.id == m.provider_id)
                .map_or(m.provider_id.clone(), |p| p.name.clone());
            for t in types {
                targets.push(ModelTestTarget {
                    provider_id: m.provider_id.clone(),
                    provider_name: provider_name.clone(),
                    model_key: m.id.clone(),
                    model_id: m.model_id.clone(),
                    alias: m.alias.clone(),
                    multimodal: m.multimodal,
                    request_type: t,
                });
            }
        }
        targets
    }

    async fn test_model(
        &self,
        reference: &str,
        request_type: Option<LlmRequestType>,
        prompt: Option<&str>,
        timeout_ms: Option<u64>,
        cancel: CancellationToken,
        persist_now: bool,
    ) -> ModelTestOutcome {
        let cfg = self.config_store.get();
        let candidates = cfg.models.find_model_candidates(reference);
        if candidates.is_empty() {
            return ModelTestOutcome {
                success: false,
                cancelled: false,
                ambiguous: false,
                error: Some(format!("未找到模型「{reference}」")),
                provider: None,
                provider_id: None,
                model_id: None,
                model_key: None,
                alias: None,
                request_type: "chat".into(),
                elapsed_ms: 0,
                multimodal: false,
                data: None,
                usage: None,
                candidates: Vec::new(),
            };
        }
        if candidates.len() > 1 {
            return ModelTestOutcome {
                success: false,
                cancelled: false,
                ambiguous: true,
                error: Some(format!(
                    "模型「{reference}」对应多个配置，请使用 provider/model 或 provider:model 指定来源。"
                )),
                provider: None,
                provider_id: None,
                model_id: None,
                model_key: None,
                alias: None,
                request_type: "chat".into(),
                elapsed_ms: 0,
                multimodal: false,
                data: None,
                usage: None,
                candidates: candidates.iter().map(|c| format!("{}/{}", c.provider_id, c.id)).collect(),
            };
        }
        let model = candidates[0].clone();
        let Some(provider) = cfg.models.providers.iter().find(|p| p.id == model.provider_id).cloned() else {
            return ModelTestOutcome {
                success: false,
                cancelled: false,
                ambiguous: false,
                error: Some(format!("模型供应商「{}」不存在", model.provider_id)),
                provider: None,
                provider_id: Some(model.provider_id),
                model_id: Some(model.model_id),
                model_key: Some(model.id),
                alias: Some(model.alias),
                request_type: "chat".into(),
                elapsed_ms: 0,
                multimodal: model.multimodal,
                data: None,
                usage: None,
                candidates: Vec::new(),
            };
        };

        let inferred_type = request_type.unwrap_or_else(|| {
            self.list_model_test_targets()
                .into_iter()
                .find(|t| t.provider_id == model.provider_id && t.model_key == model.id)
                .map_or(LlmRequestType::Chat, |t| t.request_type)
        });
        let type_str = match inferred_type {
            LlmRequestType::Chat => "chat",
            LlmRequestType::Image => "image",
        };
        if cancel.is_cancelled() {
            return ModelTestOutcome {
                success: false,
                cancelled: true,
                ambiguous: false,
                error: Some("测试已取消".into()),
                provider: Some(provider.name),
                provider_id: Some(provider.id),
                model_id: Some(model.model_id),
                model_key: Some(model.id),
                alias: Some(model.alias),
                request_type: type_str.into(),
                elapsed_ms: 0,
                multimodal: model.multimodal,
                data: None,
                usage: None,
                candidates: Vec::new(),
            };
        }

        let effective_timeout = timeout_ms
            .filter(|&t| t > 0)
            .unwrap_or_else(|| Self::resolve_timeout_ms(&cfg, inferred_type, 256, ModelGroup::Flash, false));
        let text = prompt.filter(|s| !s.trim().is_empty()).unwrap_or(match inferred_type {
            LlmRequestType::Image => "连通性测试：请生成一张简洁的抽象几何图，不要包含文字。",
            LlmRequestType::Chat => "请只回复：模型测试通过。",
        });
        let turns = vec![ChatTurn::user(text)];
        let started = Instant::now();
        let res = self
            .attempt_request(
                inferred_type,
                &turns,
                &provider,
                &model,
                256,
                effective_timeout,
                &AttemptOptions {
                    response_format_json: false,
                    image_output_format: ImageOutputFormat::Default,
                    stream_delta: None,
                    tools: Vec::new(),
                    tool_choice: None,
                    parallel_tool_calls: None,
                    cancel: cancel.clone(),
                },
            )
            .await;
        let elapsed_ms = started.elapsed().as_millis().max(1) as u64;
        let status_key = model.status_key();

        match res {
            Ok(resp) => {
                self.record_model_success(&status_key, elapsed_ms);
                self.record_provider_success(&provider.id);
                if persist_now {
                    self.flush_model_status_save();
                } else {
                    self.schedule_model_status_save();
                }
                ModelTestOutcome {
                    success: true,
                    cancelled: false,
                    ambiguous: false,
                    error: None,
                    provider: Some(provider.name),
                    provider_id: Some(provider.id),
                    model_id: Some(model.model_id),
                    model_key: Some(model.id),
                    alias: Some(model.alias),
                    request_type: type_str.into(),
                    elapsed_ms,
                    multimodal: model.multimodal,
                    data: Some(resp.data),
                    usage: resp.usage,
                    candidates: Vec::new(),
                }
            }
            Err(AttemptError::Cancelled) => ModelTestOutcome {
                success: false,
                cancelled: true,
                ambiguous: false,
                error: Some("测试已取消".into()),
                provider: Some(provider.name),
                provider_id: Some(provider.id),
                model_id: Some(model.model_id),
                model_key: Some(model.id),
                alias: Some(model.alias),
                request_type: type_str.into(),
                elapsed_ms,
                multimodal: model.multimodal,
                data: None,
                usage: None,
                candidates: Vec::new(),
            },
            Err(AttemptError::Failed { message, .. }) => {
                self.record_model_fail(&status_key);
                self.record_provider_fail(&provider.id, &message);
                if persist_now {
                    self.flush_model_status_save();
                } else {
                    self.schedule_model_status_save();
                }
                ModelTestOutcome {
                    success: false,
                    cancelled: false,
                    ambiguous: false,
                    error: Some(sanitize_log_text(&message)),
                    provider: Some(provider.name),
                    provider_id: Some(provider.id),
                    model_id: Some(model.model_id),
                    model_key: Some(model.id),
                    alias: Some(model.alias),
                    request_type: type_str.into(),
                    elapsed_ms,
                    multimodal: model.multimodal,
                    data: None,
                    usage: None,
                    candidates: Vec::new(),
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use an0_config::RuntimePaths;
    use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    #[derive(Clone)]
    struct MockState {
        calls: Arc<Mutex<Vec<String>>>,
        bodies: Arc<Mutex<Vec<Value>>>,
        attempt_counter: Arc<AtomicUsize>,
    }

    async fn mock_chat(
        State(state): State<MockState>,
        Json(body): Json<Value>,
    ) -> (StatusCode, String) {
        let model = body["model"].as_str().unwrap_or("").to_string();
        state.calls.lock().unwrap().push(model.clone());
        state.bodies.lock().unwrap().push(body.clone());
        let _n = state.attempt_counter.fetch_add(1, Ordering::SeqCst);

        // Verify APPLICATION_SECURITY_INSTRUCTION was injected for chat requests,
        // and NOT spuriously injected for image generation requests.
        if model == "m-503-img-redirect" {
            assert_eq!(body["messages"][0]["role"].as_str(), Some("user"));
        } else {
            let sys = body["messages"][0]["content"].as_str().unwrap_or("");
            assert!(sys.contains("系统安全边界"));
        }

        match model.as_str() {
            // Single-model overload -> model scope -> should try p1/m2 next (same provider!)
            "m-overload" => (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":{"message":"No capacity available for model m-overload"}}"#.to_string(),
            ),
            // Provider-level 503 -> provider scope -> should jump to p2/m3!
            "m-provider-down" => (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":{"message":"Service Unavailable"}}"#.to_string(),
            ),
            "m-503-img-redirect" => (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":{"message":"please use /images/generations endpoint"}}"#.to_string(),
            ),
            "m-sse" => (
                StatusCode::OK,
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"SECRET_THOUGHT\",\"content\":\"Hello \"}}]}\n\
                 data: {\"choices\":[{\"delta\":{\"content\":\"SSE!\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\
                 data: [DONE]\n"
                    .to_string(),
            ),
            // SSE chunked delta.tool_calls with content=null, reasoning_content, and extra_content
            "m-sse-tools" => (
                StatusCode::OK,
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"plan step 1\",\"content\":null,\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"type\":\"function\",\"extra_content\":{\"google\":{\"thought_signature\":\"sig-xyz\"}},\"function\":{\"name\":\"workspace_\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\
                 data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"read\",\"arguments\":\"\\\"README.md\\\"}\"}}]}}]}\n\
                 data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_def\",\"type\":\"function\",\"function\":{\"name\":\"system_info\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":15}}\n\
                 data: [DONE]\n"
                    .to_string(),
            ),
            // Non-streaming tool_calls with content: null
            "m-json-tools-null" => (
                StatusCode::OK,
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "reasoning_content": "deep-thought-1",
                            "tool_calls": [{
                                "id": "call_null_1",
                                "type": "function",
                                "extra_content": { "google": { "thought_signature": "sig-999" } },
                                "function": { "name": "system_info", "arguments": "{}" }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": { "prompt_tokens": 18, "completion_tokens": 9 }
                })
                .to_string(),
            ),
            // HTTP 400 tools unsupported -> must classify as Model scope and fail over to next candidate
            "m-no-tools-400" => (
                StatusCode::BAD_REQUEST,
                r#"{"error":{"message":"tools are not supported by this model"}}"#.to_string(),
            ),
            _ => (
                StatusCode::OK,
                json!({
                    "choices": [{"message": {"content": format!("ok-from-{model}")}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 12, "completion_tokens": 7}
                })
                .to_string(),
            ),
        }
    }

    async fn mock_images_gen(
        State(state): State<MockState>,
        Json(body): Json<Value>,
    ) -> (StatusCode, String) {
        let model = body["model"].as_str().unwrap_or("").to_string();
        state.calls.lock().unwrap().push(format!("images_gen:{model}"));
        let one_px = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=";
        (
            StatusCode::OK,
            json!({
                "data": [{ "b64_json": one_px }],
                "usage": { "input_tokens": 11, "image_tokens": 5 }
            })
            .to_string(),
        )
    }

    async fn mock_images_edits(
        State(state): State<MockState>,
        body: axum::body::Bytes,
    ) -> (StatusCode, String) {
        let raw = String::from_utf8_lossy(&body);
        assert!(raw.contains("name=\"image\""));
        assert!(raw.contains("gpt-image-1"));
        state.calls.lock().unwrap().push("images_edits:multipart".to_string());
        let one_px = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=";
        (
            StatusCode::OK,
            json!({ "data": [{ "b64_json": one_px }] }).to_string(),
        )
    }

    async fn spawn_mock_server() -> (String, MockState) {
        let state = MockState {
            calls: Arc::new(Mutex::new(Vec::new())),
            bodies: Arc::new(Mutex::new(Vec::new())),
            attempt_counter: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(mock_chat))
            .route("/v1/images/generations", post(mock_images_gen))
            .route("/v1/images/edits", post(mock_images_edits))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/v1"), state)
    }

    fn make_client_with_yaml(yaml: &str) -> (TempDir, AiClient) {
        let tmp = TempDir::new().unwrap();
        let paths = RuntimePaths::from_root(tmp.path());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(paths.config_file("models_config.yaml"), yaml).unwrap();
        let store = Arc::new(ConfigStore::load(paths).unwrap());
        let client = AiClient::new(store).unwrap();
        (tmp, client)
    }

    #[tokio::test]
    async fn failover_distinguishes_model_scope_vs_provider_scope_and_parses_sse() {
        let (base_url, mock) = spawn_mock_server().await;
        let yaml = format!(
            r#"
providers:
  - id: p1
    name: Aggregator1
    base_url: "{base_url}"
    api_key: "sk-test-1"
  - id: p2
    name: Backup2
    base_url: "{base_url}"
    api_key: "sk-test-2"
models:
  - id: m-overload
    provider: p1
  - id: m-provider-down
    provider: p1
  - id: m-p1-third
    provider: p1
  - id: m-sse
    provider: p2
model_groups:
  flash:
    chat_models:
      - m-overload
      - m-provider-down
      - m-p1-third
      - m-sse
  pro:
    chat_models:
      - m-sse
---
MODEL_MAX_ATTEMPTS: 4
"#
        );
        let (_tmp, client) = make_client_with_yaml(&yaml);

        let failovers = Arc::new(Mutex::new(Vec::<FailoverEvent>::new()));
        let failovers_cb = Arc::clone(&failovers);
        let tracker = crate::types::UsageTracker::new(Some(Arc::new(move |ev| {
            failovers_cb.lock().unwrap().push(ev);
        })));

        let resp = crate::types::with_usage_tracking(
            tracker.clone(),
            client.make_request(&[ChatTurn::user("hi")], &LlmRequestOptions::default()),
        )
        .await
        .unwrap();

        assert_eq!(resp.data, "Hello SSE!");
        assert!(!resp.data.contains("SECRET_THOUGHT"));
        assert_eq!(resp.model_id, "m-sse");

        // Call sequence proves:
        // 1) m-overload (model-scope 503) -> stays on p1 next model (m-provider-down)!
        // 2) m-provider-down (provider-scope 503) -> skips m-p1-third and jumps directly to p2 (m-sse)!
        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(calls, vec!["m-overload", "m-provider-down", "m-sse"]);

        let events = failovers.lock().unwrap().clone();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].scope, ErrorScope::Model);
        assert_eq!(events[0].http_status, Some(503));
        assert_eq!(events[1].scope, ErrorScope::Provider);
        assert_eq!(events[1].http_status, Some(503));

        let snap = tracker.snapshot();
        assert_eq!(snap.calls, 1);
        assert_eq!(snap.prompt_tokens, 10);
        assert_eq!(snap.completion_tokens, 5);
    }

    #[tokio::test]
    async fn quick_intent_cancellation_does_not_record_failure() {
        let (base_url, _mock) = spawn_mock_server().await;
        let yaml = format!(
            r#"
providers:
  - id: p1
    name: P1
    base_url: "{base_url}"
    api_key: "sk-test"
models:
  - id: m1
    provider: p1
model_groups:
  flash:
    chat_models: [m1]
---
intent_model: [m1]
"#
        );
        let (_tmp, client) = make_client_with_yaml(&yaml);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = client
            .quick_intent_request(
                &[ChatTurn::user("check")],
                &QuickIntentOptions { cancel, ..Default::default() },
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::Cancelled));
        let snap = client.model_group_status_snapshot();
        assert_eq!(snap["groups"]["flash"]["chat"][0]["fail_count"], 0);
    }

    #[tokio::test]
    async fn image_endpoints_route_gpt_image_directly_and_fallback_on_503() {
        let (base_url, mock) = spawn_mock_server().await;
        let yaml = format!(
            r#"
providers:
  - id: p1
    name: ImgP1
    base_url: "{base_url}"
    api_key: "sk-test"
models:
  - id: gpt-image-1
    provider: p1
    per_call: true
  - id: m-503-img-redirect
    provider: p1
model_groups:
  flash:
    chat_models: [gpt-image-1]
    draw_models: [gpt-image-1]
  pro:
    draw_models: [m-503-img-redirect]
"#
        );
        let (_tmp, client) = make_client_with_yaml(&yaml);

        // Verify per_call exposed in snapshot
        let snap = client.model_group_status_snapshot();
        assert_eq!(snap["groups"]["flash"]["draw"][0]["per_call"], true);

        // 1. Direct gpt-image-1 text-to-image -> /images/generations
        let r1 = client
            .make_request(
                &[ChatTurn::user("draw a cat")],
                &LlmRequestOptions {
                    request_type: LlmRequestType::Image,
                    model_group: ModelGroup::Flash,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(r1.data.starts_with("data:image/png;base64,"));

        // 2. Direct gpt-image-1 with reference image -> /images/edits multipart
        let r2 = client
            .make_request(
                &[ChatTurn::new(
                    "user",
                    vec![
                        ContentPart::Text("edit cat".into()),
                        ContentPart::Image(crate::types::InlineImage {
                            mime_type: "image/png".into(),
                            data_b64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=".into(),
                            fallback_png_b64: None,
                            gif_metadata: None,
                        }),
                    ],
                )],
                &LlmRequestOptions {
                    request_type: LlmRequestType::Image,
                    model_group: ModelGroup::Flash,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(r2.data.starts_with("data:image/png;base64,"));

        // 3. Non-gpt-image model returning 503 mentioning /images/generations -> auto fallback
        let r3 = client
            .make_request(
                &[ChatTurn::user("draw sunset")],
                &LlmRequestOptions {
                    request_type: LlmRequestType::Image,
                    model_group: ModelGroup::Pro,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(r3.data.starts_with("data:image/png;base64,"));

        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                "images_gen:gpt-image-1",
                "images_edits:multipart",
                "m-503-img-redirect",
                "images_gen:m-503-img-redirect"
            ]
        );
    }

    #[test]
    fn proxy_bypass_and_normalization_match_legacy() {
        assert!(is_direct_bypass_target("http://127.0.0.1:8080/v1"));
        assert!(is_direct_bypass_target("http://localhost:11434/v1"));
        assert!(is_direct_bypass_target("http://192.168.2.194:3001/v1"));
        assert!(!is_direct_bypass_target("https://newapi.example.com/v1"));
        assert_eq!(
            normalize_http_proxy_url("127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897/")
        );
        assert_eq!(normalize_http_proxy_url("socks5://127.0.0.1:7897"), None);
    }

    #[test]
    fn cooldown_demotes_cooling_candidates_and_recovers_on_expiry_or_success() {
        let make_cand = |pid: &str, mid: &str| PoolCandidate {
            provider: ProviderConfig {
                id: pid.to_string(),
                name: pid.to_string(),
                base_url: "http://127.0.0.1:1".to_string(),
                api_key: String::new(),
            },
            model: ModelDefinition {
                id: mid.to_string(),
                model_id: mid.to_string(),
                alias: mid.to_string(),
                provider_id: pid.to_string(),
                multimodal: false,
                per_call: false,
                supports_gif_input: false,
                supports_gif_output: false,
                gif_frame_count: None,
                gif_frame_duration_ms: None,
                supports_native_tools: true,
            },
            status_key: format!("{pid}::{mid}"),
            score: 0.0,
        };

        let mut tracker = CooldownTracker::default();
        let t0 = Instant::now();

        // 1st provider failure does not cool down yet; 2nd triggers 60s provider cooldown.
        assert_eq!(tracker.record_failure("p1", "p1::m1", ErrorScope::Provider, false, t0), None);
        assert_eq!(tracker.record_failure("p1", "p1::m1", ErrorScope::Provider, false, t0), Some(60));
        // 1st model failure triggers 30s model cooldown; quota-exhausted model triggers 300s.
        assert_eq!(tracker.record_failure("p2", "p2::m3", ErrorScope::Model, false, t0), Some(30));
        assert_eq!(tracker.record_failure("p2", "p2::m5", ErrorScope::Model, true, t0), Some(300));

        let pool = vec![
            make_cand("p1", "m1"),
            make_cand("p1", "m2"),
            make_cand("p2", "m3"),
            make_cand("p2", "m4"),
        ];
        // Healthy p2::m4 goes first; cooling p2::m3 (30s) precedes cooling p1 (60s).
        let ordered = order_pool_by_cooldown(pool.clone(), &tracker, t0 + Duration::from_secs(1));
        let ids: Vec<&str> = ordered.iter().map(|c| c.model.id.as_str()).collect();
        assert_eq!(ids, vec!["m4", "m3", "m1", "m2"]);

        // After 61s, all cooldowns expired -> original config order restored (half-open probe).
        let recovered = order_pool_by_cooldown(pool.clone(), &tracker, t0 + Duration::from_secs(61));
        let rec_ids: Vec<&str> = recovered.iter().map(|c| c.model.id.as_str()).collect();
        assert_eq!(rec_ids, vec!["m1", "m2", "m3", "m4"]);

        // Recording success clears both provider and model cooldowns immediately.
        tracker.record_success("p1", "p1::m1");
        assert_eq!(tracker.active_cooldown_until("p1", "p1::m1", t0 + Duration::from_secs(1)), None);
    }

    #[test]
    fn demote_provider_pushes_all_same_provider_candidates_to_tail() {
        let make_cand = |pid: &str, mid: &str| PoolCandidate {
            provider: ProviderConfig {
                id: pid.to_string(),
                name: pid.to_string(),
                base_url: "http://127.0.0.1:1".to_string(),
                api_key: String::new(),
            },
            model: ModelDefinition {
                id: mid.to_string(),
                model_id: mid.to_string(),
                alias: mid.to_string(),
                provider_id: pid.to_string(),
                multimodal: false,
                per_call: false,
                supports_gif_input: false,
                supports_gif_output: false,
                gif_frame_count: None,
                gif_frame_duration_ms: None,
                supports_native_tools: true,
            },
            status_key: format!("{pid}::{mid}"),
            score: 0.0,
        };

        let mut pool = vec![
            make_cand("p1", "a2"),
            make_cand("p1", "a3"),
            make_cand("p2", "b1"),
            make_cand("p1", "a4"),
            make_cand("p3", "c1"),
        ];
        assert!(demote_provider_in_pool(&mut pool, "p1"));
        let ids: Vec<&str> = pool.iter().map(|c| c.model.id.as_str()).collect();
        assert_eq!(ids, vec!["b1", "c1", "a2", "a3", "a4"]);
    }

    #[test]
    fn think_tag_stream_filter_strips_split_tags_without_leaking() {
        let mut f = ThinkTagStreamFilter::default();
        let mut visible = String::new();
        for piece in ["Hel", "lo <thi", "nk>secret ", "cot</thi", "nk> world!"] {
            visible.push_str(&f.push(piece));
        }
        visible.push_str(&f.finish());
        assert_eq!(visible, "Hello  world!");
    }

    #[tokio::test]
    async fn streaming_deltas_emit_live_and_strip_think_tags() {
        let (base_url, _mock) = spawn_mock_server().await;
        let yaml = format!(
            r#"
providers:
  - id: p1
    name: StreamP1
    base_url: "{base_url}"
    api_key: "sk-test"
models:
  - id: m-sse
    provider: p1
model_groups:
  flash:
    chat_models: [m-sse]
"#
        );
        let (_tmp, client) = make_client_with_yaml(&yaml);
        let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
        let deltas_cb = Arc::clone(&deltas);
        let resp = client
            .make_request(
                &[ChatTurn::user("hi")],
                &LlmRequestOptions {
                    stream_delta: Some(StreamDeltaSink::new(move |d| {
                        deltas_cb.lock().unwrap().push(d.to_string());
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.data, "Hello SSE!");
        let joined = deltas.lock().unwrap().join("");
        assert_eq!(joined, "Hello SSE!");
        assert!(!joined.contains("SECRET_THOUGHT"));
    }

    #[tokio::test]
    async fn sse_tool_calls_reassembly_content_null_and_extension_passthrough() {
        let (base_url, mock) = spawn_mock_server().await;
        let yaml = format!(
            r#"
providers:
  - id: p1
    name: NativeP1
    base_url: "{base_url}"
    api_key: "sk-test"
models:
  - id: m-sse-tools
    provider: p1
  - id: m-json-tools-null
    provider: p1
model_groups:
  flash:
    chat_models: [m-sse-tools]
  pro:
    chat_models: [m-json-tools-null]
"#
        );
        let (_tmp, client) = make_client_with_yaml(&yaml);
        let dummy_schema = vec![json!({
            "type": "function",
            "function": {
                "name": "workspace_read",
                "description": "read file",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }
        })];

        // 1. Streaming SSE chunked delta.tool_calls with content=null & extra_content
        let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
        let deltas_cb = Arc::clone(&deltas);
        let r1 = client
            .make_request(
                &[ChatTurn::user("check readme")],
                &LlmRequestOptions {
                    model_group: ModelGroup::Flash,
                    tools: dummy_schema.clone(),
                    tool_choice: Some(ToolChoice::Auto),
                    parallel_tool_calls: Some(true),
                    stream_delta: Some(StreamDeltaSink::new(move |d| {
                        deltas_cb.lock().unwrap().push(d.to_string());
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(r1.data, "");
        assert_eq!(r1.reasoning_content.as_deref(), Some("plan step 1"));
        assert!(deltas.lock().unwrap().is_empty(), "reasoning_content must never leak to stream_delta");
        assert_eq!(r1.tool_calls.len(), 2);
        assert_eq!(r1.tool_calls[0].id, "call_abc");
        assert_eq!(r1.tool_calls[0].name, "workspace_read");
        assert_eq!(r1.tool_calls[0].arguments_json, r#"{"path":"README.md"}"#);
        assert_eq!(
            r1.tool_calls[0]
                .provider_extra
                .as_ref()
                .and_then(|v| v.pointer("/google/thought_signature"))
                .and_then(Value::as_str),
            Some("sig-xyz")
        );
        assert_eq!(r1.tool_calls[1].id, "call_def");
        assert_eq!(r1.tool_calls[1].name, "system_info");
        assert_eq!(r1.tool_calls[1].arguments_json, "{}");

        // 2. Non-streaming JSON response with content: null + same-turn passthrough of reasoning_content & provider_extra
        let r2 = client
            .make_request(
                &[
                    ChatTurn::user("check"),
                    ChatTurn::assistant_with_tool_calls(
                        None,
                        r1.tool_calls.clone(),
                        r1.reasoning_content.clone(),
                    ),
                    ChatTurn::tool_result(crate::types::ToolResultBlock {
                        tool_call_id: "call_abc".into(),
                        tool_name: "workspace_read".into(),
                        content: "ok".into(),
                        is_error: false,
                    }),
                ],
                &LlmRequestOptions {
                    model_group: ModelGroup::Pro,
                    tools: dummy_schema,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(r2.tool_calls.len(), 1);
        assert_eq!(r2.tool_calls[0].id, "call_null_1");
        assert_eq!(r2.reasoning_content.as_deref(), Some("deep-thought-1"));

        // Verify the outbound HTTP body for r2 echoed reasoning_content, extra_content, and role="tool"
        let bodies = mock.bodies.lock().unwrap();
        let req2 = bodies.last().unwrap();
        let msgs = req2["messages"].as_array().unwrap();
        let asst = msgs.iter().find(|m| m["role"] == "assistant").unwrap();
        assert_eq!(asst["reasoning_content"].as_str(), Some("plan step 1"));
        assert_eq!(
            asst["tool_calls"][0]["extra_content"]["google"]["thought_signature"].as_str(),
            Some("sig-xyz")
        );
        let tool_msg = msgs.iter().find(|m| m["role"] == "tool").unwrap();
        assert_eq!(tool_msg["tool_call_id"].as_str(), Some("call_abc"));
        assert_eq!(tool_msg["name"].as_str(), Some("workspace_read"));
    }

    #[tokio::test]
    async fn unsupported_tools_400_fails_over_to_next_candidate_and_skips_non_native_models() {
        let (base_url, mock) = spawn_mock_server().await;
        let yaml = format!(
            r#"
providers:
  - id: p1
    name: MixedP1
    base_url: "{base_url}"
    api_key: "sk-test"
models:
  - id: m-legacy-only
    provider: p1
    supports_native_tools: false
  - id: m-no-tools-400
    provider: p1
    supports_native_tools: true
  - id: m-json-tools-null
    provider: p1
    supports_native_tools: true
model_groups:
  flash:
    chat_models: [m-legacy-only, m-no-tools-400, m-json-tools-null]
"#
        );
        let (_tmp, client) = make_client_with_yaml(&yaml);
        let resp = client
            .make_request(
                &[ChatTurn::user("run tool")],
                &LlmRequestOptions {
                    model_group: ModelGroup::Flash,
                    tools: vec![json!({
                        "type": "function",
                        "function": { "name": "system_info", "parameters": { "type": "object" } }
                    })],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.model_id, "m-json-tools-null");
        assert_eq!(resp.tool_calls.len(), 1);
        let calls = mock.calls.lock().unwrap().clone();
        // m-legacy-only was filtered out up front; m-no-tools-400 returned 400 and failed over to m-json-tools-null.
        assert_eq!(calls, vec!["m-no-tools-400", "m-json-tools-null"]);
    }
}
