//! Stage D.1: Event-Driven Read-Only Auto-Triage Worker (`EventTriageWorker`).
//!
//! Subscribes to `SystemEventBus` and runs read-only automated root-cause diagnostics
//! for high-severity operational alerts (`Error` / `Critical`) with per-`dedup_key`
//! cooldown (default 60 minutes). Strictly executes under `SandboxMode::ReadOnly`
//! and a read-only tool whitelist; writes structured analysis back into `events.db`
//! without ever performing mutating remediation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use an0_config::{ConfigStore, ModelGroup, ShellSandboxMode};
use an0_llm::{ChatTurn, LlmBackend, LlmRequestOptions};
use an0_storage::{
    EventCategory, EventSeverity, NewSystemEvent, SystemEventBus, SystemEventRow,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Read-only tool whitelist permitted during automated event triage.
pub const TRIAGE_READ_ONLY_TOOLS: &[&str] = &[
    "system_info",
    "system_events_query",
    "workspace_list",
    "workspace_search",
    "workspace_read",
];

#[derive(Debug, Clone)]
pub struct TriageConfig {
    pub enabled: bool,
    pub cooldown: Duration,
    pub sandbox_mode: ShellSandboxMode,
}

impl Default for TriageConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cooldown: Duration::from_secs(60 * 60),
            sandbox_mode: ShellSandboxMode::ReadOnly,
        }
    }
}

pub struct EventTriageWorker {
    config_store: Arc<ConfigStore>,
    llm: Arc<dyn LlmBackend>,
    event_bus: Arc<SystemEventBus>,
    cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    shutdown: CancellationToken,
}

impl EventTriageWorker {
    pub fn start(
        config_store: Arc<ConfigStore>,
        llm: Arc<dyn LlmBackend>,
        event_bus: Arc<SystemEventBus>,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        let worker = Arc::new(Self {
            config_store,
            llm,
            event_bus,
            cooldowns: Arc::new(Mutex::new(HashMap::new())),
            shutdown,
        });
        let w = Arc::clone(&worker);
        tokio::spawn(async move {
            w.run_loop().await;
        });
        worker
    }

    pub fn should_triage_event(&self, event: &SystemEventRow) -> bool {
        let cfg = self.config_store.get();
        if !cfg.models.features.agent_auto_triage_enabled {
            return false;
        }
        Self::is_eligible_alert(event)
    }

    /// Pure eligibility check (separated for deterministic unit testing).
    pub fn is_eligible_alert(event: &SystemEventRow) -> bool {
        // Never self-trigger on our own triage reports
        if event.source == "event-triage" {
            return false;
        }
        matches!(event.severity.as_str(), "error" | "critical")
            && matches!(
                event.category.as_str(),
                "system" | "runtime_error" | "llm_failover" | "scheduler" | "channel" | "vector"
            )
    }

    /// Check & record per-`dedup_key` cooldown. Returns `true` if allowed to run now.
    pub fn check_and_record_cooldown(&self, key: &str, cooldown: Duration) -> bool {
        let now = Instant::now();
        let mut map = self.cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = map.get(key)
            && now.duration_since(*last) < cooldown
        {
            return false;
        }
        map.insert(key.to_string(), now);
        // Bound map growth
        if map.len() > 256 {
            map.retain(|_, ts| now.duration_since(*ts) < cooldown);
        }
        true
    }

    async fn run_loop(&self) {
        let mut rx = self.event_bus.subscribe();
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                msg = rx.recv() => {
                    match msg {
                        Ok(broadcast) => {
                            if !self.should_triage_event(&broadcast.event) {
                                continue;
                            }
                            let cfg = self.config_store.get();
                            let cooldown = Duration::from_secs(
                                cfg.models.features.agent_auto_triage_cooldown_mins.max(1) * 60
                            );
                            let dedup = broadcast
                                .event
                                .dedup_key
                                .clone()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| format!("{}:{}", broadcast.event.category, broadcast.event.source));
                            if !self.check_and_record_cooldown(&dedup, cooldown) {
                                continue;
                            }
                            let event = broadcast.event.clone();
                            let llm = Arc::clone(&self.llm);
                            let bus = Arc::clone(&self.event_bus);
                            let cancel = self.shutdown.child_token();
                            tokio::spawn(async move {
                                let _ = run_readonly_triage(llm, bus, event, cancel).await;
                            });
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!(skipped = n, "EventTriageWorker lagged behind SystemEventBus");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }
}

/// Run a single read-only automated root-cause triage for `event` and persist the report
/// into `events.db` (source = `"event-triage"`). Never performs mutating actions.
pub async fn run_readonly_triage(
    llm: Arc<dyn LlmBackend>,
    event_bus: Arc<SystemEventBus>,
    event: SystemEventRow,
    cancel: CancellationToken,
) -> Result<String, String> {
    let payload_str = event
        .payload_json
        .as_deref()
        .unwrap_or("{}")
        .chars()
        .take(2000)
        .collect::<String>();

    let prompt = format!(
        "你是 AN0 只读自动巡检诊断器（SandboxMode::ReadOnly，严禁执行任何修改操作）。\n\
         请根据以下系统高优告警，输出简洁的《根因分析与建议操作》（中文，不超过 400 字，包含：1. 可能根因 2. 建议管理员确认/执行的排查命令）。\n\n\
         - 告警 ID: {}\n\
         - 分类: {}\n\
         - 级别: {}\n\
         - 来源: {}\n\
         - 摘要: {}\n\
         - 详情: {}",
        event.id,
        event.category,
        event.severity,
        event.source,
        event.summary,
        payload_str
    );

    let req = LlmRequestOptions {
        stage: "event_triage_readonly".to_string(),
        model_group: ModelGroup::Flash,
        max_tokens: 800,
        cancel: cancel.clone(),
        ..Default::default()
    };

    let resp = llm
        .make_request(&[ChatTurn::user(prompt)], &req)
        .await
        .map_err(|e| e.to_string())?;

    let analysis = resp.data.trim().to_string();
    if analysis.is_empty() {
        return Err("empty triage response".to_string());
    }

    let dedup_key = format!("triage:event:{}", event.id);
    let _ = event_bus.emit(
        NewSystemEvent::new(
            EventCategory::System,
            EventSeverity::Info,
            "event-triage",
            format!("自动只读巡检完成（针对事件 #{}）", event.id),
        )
        .with_dedup_key(dedup_key)
        .with_payload(json!({
            "target_event_id": event.id,
            "target_category": event.category,
            "target_source": event.source,
            "sandbox_mode": ShellSandboxMode::ReadOnly.as_str(),
            "analysis": analysis,
        })),
    );
    info!(event_id = event.id, "EventTriageWorker completed read-only analysis");
    Ok(analysis)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use an0_llm::{
        LlmError, LlmResponse, ModelPoolView, ModelTestOutcome, ModelTestTarget,
        QuickIntentOptions,
    };
    use an0_storage::{EventQuery, EventSeverity};
    use async_trait::async_trait;
    use std::collections::BTreeMap;

    struct StubTriageLlm;

    #[async_trait]
    impl LlmBackend for StubTriageLlm {
        async fn make_request(
            &self,
            _messages: &[ChatTurn],
            _options: &LlmRequestOptions,
        ) -> Result<LlmResponse, LlmError> {
            Ok(LlmResponse {
                data: "1. 可能根因：磁盘 /var/log 日志膨胀\n2. 建议操作：管理员确认后执行 `du -sh /var/log/*`".to_string(),
                model_id: "flash-stub".to_string(),
                provider_id: "stub".to_string(),
                finish_reason: Some("stop".to_string()),
                usage: None,
                tool_calls: vec![],
                reasoning_content: None,
                elapsed_ms: 10,
            })
        }

        async fn quick_intent_request(
            &self,
            _turns: &[ChatTurn],
            _opts: &QuickIntentOptions,
            _validator: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
        ) -> Result<Option<LlmResponse>, LlmError> {
            Ok(None)
        }
        fn has_intent_models(&self) -> bool { false }
        fn has_multimodal_intent_model(&self) -> bool { false }
        fn model_pool_view(&self) -> ModelPoolView {
            ModelPoolView {
                default_group: ModelGroup::Flash,
                available_chat: vec![ModelGroup::Flash],
                available_draw: vec![],
                supports_gif_output: BTreeMap::new(),
            }
        }
        fn model_group_status_snapshot(&self) -> serde_json::Value { json!({}) }
        fn list_model_test_targets(&self) -> Vec<ModelTestTarget> { Vec::new() }
        async fn test_model(
            &self,
            _model_ref: &str,
            _request_type: Option<an0_llm::LlmRequestType>,
            _provider_id: Option<&str>,
            _timeout_ms: Option<u64>,
            _cancel: CancellationToken,
            _respect_cooldown: bool,
        ) -> ModelTestOutcome {
            ModelTestOutcome {
                success: false,
                cancelled: false,
                ambiguous: false,
                error: Some("stub".into()),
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
            }
        }
    }

    #[tokio::test]
    async fn readonly_triage_writes_report_and_does_not_self_trigger() {
        let bus = SystemEventBus::open_in_memory().unwrap();
        let outcome = bus
            .emit(
                NewSystemEvent::new(
                    EventCategory::System,
                    EventSeverity::Critical,
                    "host-monitor",
                    "磁盘使用率达到 94%",
                )
                .with_dedup_key("host:disk:root"),
            )
            .unwrap();
        let rows = bus.query(&EventQuery::default()).unwrap();
        let alert = rows.into_iter().find(|r| r.id == outcome.event.id).unwrap();
        assert!(EventTriageWorker::is_eligible_alert(&alert));

        let analysis = run_readonly_triage(
            Arc::new(StubTriageLlm),
            Arc::clone(&bus),
            alert,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(analysis.contains("可能根因"));

        let after = bus.query(&EventQuery::default()).unwrap();
        let report = after
            .iter()
            .find(|r| r.source == "event-triage")
            .expect("triage report event should be stored");
        // Self-trigger guard
        assert!(!EventTriageWorker::is_eligible_alert(report));
    }
}
