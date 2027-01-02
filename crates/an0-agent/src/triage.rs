//! Stage D.1 / Phase V3-1: Event-Driven Read-Only Auto-Triage Worker (`EventTriageWorker`).
//!
//! Subscribes to `SystemEventBus` and drives a restricted read-only `NativeAgentEngine`
//! (`TRIAGE_READ_ONLY_TOOLS` + `ShellSandboxMode::ReadOnly` + max 5 steps + `ModelGroup::Flash`)
//! for high-severity operational alerts (`Error` / `Critical`) with per-`dedup_key` cooldown
//! (default 60 minutes). Collects deterministic host/event/log evidence via tools and writes
//! a structured《根因分析与建议操作》report back into `events.db` (broadcast live to admins)
//! without ever performing mutating remediation.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use an0_config::{ConfigStore, ModelGroup, RuntimePaths, ShellSandboxMode};
use an0_llm::{ChatTurn, LlmBackend, LlmRequestOptions};
use an0_net::{WebFetchClient, WebSearchClient};
use an0_storage::{
    An0Db, EventCategory, EventSeverity, NewSystemEvent, SystemEventBus, SystemEventRow,
};
use an0_tools::{
    ActiveGoalState, ActiveWorktreeState, ChannelMask, DEFAULT_JOB_RING_BUFFER_BYTES,
    DeliverablesTracker, JobRegistry, ObservedStateGate, SkillCatalog, TodoState, ToolContext,
    ToolRegistry,
};
use an0_vector::VectorMemoryEngine;
use dashmap::DashMap;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::approval::ApprovalMode;
use crate::context::{CacheSafeContextInput, RuntimeContextTracker, beijing_minute_str};
use crate::native_engine::{NativeAgentEngine, NativeAgentRunInput};
use crate::policy::PolicyProfile;

/// Read-only tool whitelist permitted during automated event triage.
pub const TRIAGE_READ_ONLY_TOOLS: &[&str] = &[
    "system_info",
    "system_events_query",
    "workspace_list",
    "workspace_search",
    "workspace_read",
];

pub const TRIAGE_MAX_STEPS: usize = 5;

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

/// Full runtime dependencies enabling `EventTriageWorker` to gather real tool evidence.
#[derive(Clone)]
pub struct TriageDeps {
    pub config_store: Arc<ConfigStore>,
    pub paths: RuntimePaths,
    pub db: Arc<An0Db>,
    pub llm: Arc<dyn LlmBackend>,
    pub event_bus: Arc<SystemEventBus>,
    pub vector: Option<Arc<VectorMemoryEngine>>,
    pub tools: Arc<ToolRegistry>,
    pub web_fetcher: Arc<WebFetchClient>,
    pub web_search: Arc<WebSearchClient>,
}

#[derive(Debug, Clone)]
pub struct TriageReport {
    pub analysis: String,
    pub tools_used: Vec<String>,
    pub steps_executed: usize,
}

pub struct EventTriageWorker {
    config_store: Arc<ConfigStore>,
    llm: Arc<dyn LlmBackend>,
    event_bus: Arc<SystemEventBus>,
    deps: Option<TriageDeps>,
    cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    shutdown: CancellationToken,
}

impl EventTriageWorker {
    /// Start an `EventTriageWorker` with full read-only tool-backed diagnostic capabilities.
    pub fn start_with_deps(deps: TriageDeps, shutdown: CancellationToken) -> Arc<Self> {
        let worker = Arc::new(Self {
            config_store: Arc::clone(&deps.config_store),
            llm: Arc::clone(&deps.llm),
            event_bus: Arc::clone(&deps.event_bus),
            deps: Some(deps),
            cooldowns: Arc::new(Mutex::new(HashMap::new())),
            shutdown,
        });
        let w = Arc::clone(&worker);
        tokio::spawn(async move {
            w.run_loop().await;
        });
        worker
    }

    /// Legacy minimal starter (no tool registry); prefer `start_with_deps` in production.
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
            deps: None,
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
                            let cancel = self.shutdown.child_token();
                            if let Some(deps) = self.deps.clone() {
                                tokio::spawn(async move {
                                    if let Err(err) = run_readonly_triage_with_tools(&deps, event, cancel).await {
                                        warn!(error = %err, "EventTriageWorker tool-backed triage failed");
                                    }
                                });
                            } else {
                                let llm = Arc::clone(&self.llm);
                                let bus = Arc::clone(&self.event_bus);
                                tokio::spawn(async move {
                                    let _ = run_readonly_triage(llm, bus, event, cancel).await;
                                });
                            }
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

fn build_triage_readonly_registry(source: &ToolRegistry) -> Arc<ToolRegistry> {
    let mut ro = ToolRegistry::new();
    for &name in TRIAGE_READ_ONLY_TOOLS {
        if let Some(tool) = source.get(name) {
            ro.register(Arc::clone(tool));
        }
    }
    Arc::new(ro)
}

/// Run a tool-backed read-only automated root-cause diagnostic session via `NativeAgentEngine`
/// (`TRIAGE_READ_ONLY_TOOLS` + `ShellSandboxMode::ReadOnly` + max 5 steps + `ModelGroup::Flash`),
/// persisting the evidence-backed report into `events.db` (source = `"event-triage"`).
pub async fn run_readonly_triage_with_tools(
    deps: &TriageDeps,
    event: SystemEventRow,
    cancel: CancellationToken,
) -> Result<TriageReport, String> {
    let ro_registry = build_triage_readonly_registry(&deps.tools);
    let skills = Arc::new(SkillCatalog::new(deps.paths.skills_dir.clone()));
    let engine = NativeAgentEngine::new(ro_registry, skills);

    let payload_str = event
        .payload_json
        .as_deref()
        .unwrap_or("{}")
        .chars()
        .take(2000)
        .collect::<String>();

    let user_prompt = format!(
        "收到高优系统告警，请先调用只读诊断工具（如 `system_events_query`、`system_info`、`workspace_search`/`workspace_read`）采集客观证据，再给出简洁中文《根因分析与建议操作》（不超过 600 字，包含：1. 核查到的确定性证据 2. 可能根因 3. 建议管理员确认执行的排查或恢复操作）。\n\n\
         - 告警 ID: {}\n\
         - 分类: {}\n\
         - 级别: {}\n\
         - 来源: {}\n\
         - 摘要: {}\n\
         - 详情: {}",
        event.id, event.category, event.severity, event.source, event.summary, payload_str
    );

    let lesson_query = format!("{} {} {}", event.category, event.source, event.summary);
    let approved_lessons = deps
        .db
        .recall_approved_episodic_lessons(None, &lesson_query, 3)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|l| format!("#{} [{}] {}", l.id, l.domain, l.lesson_text))
        .collect::<Vec<_>>();

    let mut tracker = RuntimeContextTracker::new();
    let initial_turns = tracker.build_initial_turns(CacheSafeContextInput {
        persona_turns: Vec::new(),
        static_system_prompt:
            "你是 AN0 自动只读巡检诊断代理（SandboxMode::ReadOnly，严格禁止任何修改或写操作）。\n\
             你必须优先使用只读工具核实系统近期事件、主机状态或日志证据，绝不能凭空臆测。\n\
             最多 5 步内完成证据采集并输出带确定性证据链的《根因分析与建议操作》。"
                .into(),
        checkpoint: String::new(),
        profile: String::new(),
        profile_max_chars: 0,
        history_turns: Vec::new(),
        server_time_minute: beijing_minute_str(),
        account_summary: "系统自动只读巡检代理 (event-triage)".into(),
        approval_mode: "ask".into(),
        compact_skill_catalog: String::new(),
        unread_events_digest: None,
        episodic_lessons: approved_lessons,
        semantic_memory: None,
        user_prompt: user_prompt.clone(),
        inline_images: Vec::new(),
    });

    let tool_ctx = ToolContext {
        paths: deps.paths.clone(),
        config: Arc::clone(&deps.config_store),
        db: Arc::clone(&deps.db),
        event_bus: Some(Arc::clone(&deps.event_bus)),
        llm: Arc::clone(&deps.llm),
        vector: deps.vector.clone(),
        web_fetcher: Arc::clone(&deps.web_fetcher),
        web_search: Arc::clone(&deps.web_search),
        image_deliverer: None,
        last_resolved_paths: Arc::new(DashMap::new()),
        platform: "cli".into(),
        channel_mask: ChannelMask::CLI,
        user_id: "system-triage".into(),
        group_id: None,
        is_master: true,
        mobile_admin: true,
        content_safety_admin: true,
        enforce_tool_scope: false,
        authorized_tool_names: HashSet::new(),
        authorized_master_tool_names: HashSet::new(),
        user_message: user_prompt.clone(),
        original_user_message: user_prompt.clone(),
        request_id: format!("triage-ev-{}", event.id),
        stage: "event_triage_readonly".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: false,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: Vec::new(),
        allowed_read_only_roots: Vec::new(),
        observed_state: Arc::new(ObservedStateGate::new()),
        spill_store: None,
        todo_state: TodoState::new(),
        todo_step_counter: Arc::new(AtomicUsize::new(0)),
        job_registry: Arc::new(JobRegistry::new(
            DEFAULT_JOB_RING_BUFFER_BYTES,
            Some(Arc::clone(&deps.event_bus)),
        )),
        sandbox_mode_override: Some(ShellSandboxMode::ReadOnly),
        deliverables: DeliverablesTracker::new(),
        active_worktree: ActiveWorktreeState::new(),
        active_goal: ActiveGoalState::new(),
        checkpoint_store: None,
        lsp_manager: None,
        subagent_depth: 0,
        progress_callback: None,
        mobile_images: Vec::new(),
        extra_inline_images: Vec::new(),
        model_group: ModelGroup::Flash,
        draw_model_group: None,
        allowed_model_groups: None,
        allowed_draw_model_groups: None,
        max_generated_image_bytes: 0,
        cancel: cancel.clone(),
    };

    let run_fut = engine.run(NativeAgentRunInput {
        initial_turns,
        user_prompt,
        has_images: false,
        allow_draw: false,
        model_group: ModelGroup::Flash,
        max_tokens: 1200,
        approval_mode: ApprovalMode::Ask,
        interactive_approval: false,
        tool_context: tool_ctx,
        approver: None,
        progress: None,
        timeout_budget: None,
        stream_delta: None,
        policy_override: Some(PolicyProfile::AdminDirect),
        context_budget_hook: None,
        max_rounds_override: Some(TRIAGE_MAX_STEPS),
        goal_manager: None,
        stage: format!("event_triage_readonly_{}", event.id),
        suppress_error_details: false,
    });

    let out = tokio::time::timeout(Duration::from_secs(90), run_fut)
        .await
        .map_err(|_| "自动只读巡检超时 (90s)".to_string())?
        .map_err(|e| format!("自动只读巡检失败: {e}"))?;

    let analysis = out.final_text.trim().to_string();
    if analysis.is_empty() {
        return Err("empty triage response".to_string());
    }

    let mut tools_used: Vec<String> = out
        .outcomes
        .iter()
        .filter(|o| o.status == "succeeded")
        .map(|o| o.name.clone())
        .collect();
    tools_used.sort();
    tools_used.dedup();

    let dedup_key = format!("triage:event:{}", event.id);
    let _ = deps.event_bus.emit(
        NewSystemEvent::new(
            EventCategory::System,
            EventSeverity::Info,
            "event-triage",
            format!(
                "自动只读巡检完成（事件 #{} · 取证工具 {} 个）",
                event.id,
                tools_used.len()
            ),
        )
        .with_dedup_key(dedup_key)
        .with_payload(json!({
            "target_event_id": event.id,
            "target_category": event.category,
            "target_source": event.source,
            "sandbox_mode": ShellSandboxMode::ReadOnly.as_str(),
            "tools_used": tools_used,
            "steps_executed": out.steps_executed,
            "analysis": analysis,
        })),
    );
    info!(
        event_id = event.id,
        tools = ?tools_used,
        steps = out.steps_executed,
        "EventTriageWorker completed tool-backed read-only analysis"
    );
    Ok(TriageReport {
        analysis,
        tools_used,
        steps_executed: out.steps_executed,
    })
}

/// Fallback plain-LLM read-only triage (kept for lightweight unit tests without `TriageDeps`).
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
        event.id, event.category, event.severity, event.source, event.summary, payload_str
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
        fn has_intent_models(&self) -> bool {
            false
        }
        fn has_multimodal_intent_model(&self) -> bool {
            false
        }
        fn model_pool_view(&self) -> ModelPoolView {
            ModelPoolView {
                default_group: ModelGroup::Flash,
                available_chat: vec![ModelGroup::Flash],
                available_draw: vec![],
                supports_gif_output: BTreeMap::new(),
            }
        }
        fn model_group_status_snapshot(&self) -> serde_json::Value {
            json!({})
        }
        fn list_model_test_targets(&self) -> Vec<ModelTestTarget> {
            Vec::new()
        }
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
