//! Stage D.3 / Phase V3-1: Generic Host Schedule Service (`ScheduleService`) + real
//! NativeAgentEngine execution callback.
//!
//! Supports 6 authoritative time rules (`after`, `at`, `every`, `daily`, `weekly`, `cron`),
//! anti-replay-storm catch-up (fires at most ONCE after downtime), 60s minimum interval,
//! 50-receipt retention, and real read-only Agent execution writing results to admin history
//! and `SystemEventBus`.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use an0_config::{ConfigStore, ModelGroup, RuntimePaths, ShellSandboxMode};
use an0_llm::{ChatTurn, LlmBackend};
use an0_net::{WebFetchClient, WebSearchClient};
use an0_storage::{
    An0Db, EventCategory, EventSeverity, HistoryTurnInput, NewScheduledTask, NewSystemEvent,
    ScheduledTaskRow, StorageError, SystemEventBus,
};
use an0_tools::{
    ActiveGoalState, ActiveWorktreeState, ChannelMask, DEFAULT_JOB_RING_BUFFER_BYTES,
    DeliverablesTracker, JobRegistry, ObservedStateGate, SkillCatalog, TodoState, ToolContext,
    ToolRegistry,
};
use an0_vector::VectorMemoryEngine;
use chrono::Utc;
use dashmap::DashMap;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub use an0_tools::{
    DEFAULT_SCHEDULE_TZ, MIN_SCHEDULE_INTERVAL_SECS, ScheduleRuleKind, compute_next_run_ms,
    parse_duration_secs, resolve_tz_offset,
};

use crate::approval::ApprovalMode;
use crate::context::{CacheSafeContextInput, RuntimeContextTracker, beijing_minute_str};
use crate::native_engine::{NativeAgentEngine, NativeAgentRunInput};
use crate::policy::PolicyProfile;

/// Read-only tool whitelist permitted during scheduled read-only executions.
pub const SCHEDULE_READ_ONLY_TOOLS: &[&str] = &[
    "workspace_list",
    "workspace_survey",
    "workspace_search",
    "workspace_read",
    "system_info",
    "system_events_query",
    "memory_search",
    "skill_read",
    "web_search",
    "web_fetch",
    "weather",
    "schedule_list",
    "goal_list",
    "lesson_list",
    "job_list",
    "job_output",
];

/// Callback executed when a scheduled task fires.
pub type ScheduleFireCallback = Arc<
    dyn Fn(
            ScheduledTaskRow,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

/// Runtime dependencies for executing fired schedules through real `NativeAgentEngine`.
#[derive(Clone)]
pub struct ScheduleExecutionDeps {
    pub config_store: Arc<ConfigStore>,
    pub paths: RuntimePaths,
    pub db: Arc<An0Db>,
    pub llm: Arc<dyn LlmBackend>,
    pub vector: Option<Arc<VectorMemoryEngine>>,
    pub event_bus: Option<Arc<SystemEventBus>>,
    pub tools: Arc<ToolRegistry>,
    pub web_fetcher: Arc<WebFetchClient>,
    pub web_search: Arc<WebSearchClient>,
    pub job_registry: Arc<JobRegistry>,
}

fn filter_readonly_registry(source: &ToolRegistry) -> Arc<ToolRegistry> {
    let mut ro = ToolRegistry::new();
    for &name in SCHEDULE_READ_ONLY_TOOLS {
        if let Some(t) = source.get(name) {
            ro.register(Arc::clone(t));
        }
    }
    Arc::new(ro)
}

/// Execute a single due `ScheduledTaskRow` via real `NativeAgentEngine` under strict safety bounds,
/// persist the output into `user_histories` (`meta.source = "schedule_task"`), and return a concise
/// summary for receipt + `SystemEventBus` delivery.
pub async fn execute_scheduled_task(
    deps: &ScheduleExecutionDeps,
    task: ScheduledTaskRow,
    cancel: CancellationToken,
) -> Result<String, String> {
    let effective_registry = if task.read_only {
        filter_readonly_registry(&deps.tools)
    } else {
        Arc::clone(&deps.tools)
    };
    let skills = Arc::new(SkillCatalog::new(deps.paths.skills_dir.clone()));
    let engine = NativeAgentEngine::new(effective_registry, skills);

    let sandbox_override = if task.read_only {
        Some(ShellSandboxMode::ReadOnly)
    } else {
        Some(ShellSandboxMode::WorkspaceWrite)
    };

    let approved_lessons = deps
        .db
        .recall_approved_episodic_lessons(None, &task.prompt, 3)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|l| format!("#{} [{}] {}", l.id, l.domain, l.lesson_text))
        .collect::<Vec<_>>();

    let mut tracker = RuntimeContextTracker::new();
    let initial_turns = tracker.build_initial_turns(CacheSafeContextInput {
        persona_turns: Vec::new(),
        static_system_prompt: format!(
            "你是 AN0 宿主持久化日程执行代理（日程：{}，schedule_id={}，模式={}）。\n\
             请围绕日程指令使用允许的工具收集客观事实，并输出简洁清晰的中文执行报告（不超过 1200 字）。\n\
             非交互后台任务禁止执行需人工确认的破坏性操作。",
            task.name,
            task.schedule_id,
            if task.read_only { "read_only" } else { "workspace_write" }
        ),
        checkpoint: String::new(),
        profile: String::new(),
        profile_max_chars: 0,
        history_turns: Vec::<ChatTurn>::new(),
        server_time_minute: beijing_minute_str(),
        account_summary: format!("定时任务归属管理员：{}", task.owner_user_id),
        approval_mode: "auto".into(),
        compact_skill_catalog: String::new(),
        unread_events_digest: None,
        episodic_lessons: approved_lessons,
        semantic_memory: None,
        user_prompt: task.prompt.clone(),
        inline_images: Vec::new(),
    });

    let tool_ctx = ToolContext {
        paths: deps.paths.clone(),
        config: Arc::clone(&deps.config_store),
        db: Arc::clone(&deps.db),
        event_bus: deps.event_bus.clone(),
        llm: Arc::clone(&deps.llm),
        vector: deps.vector.clone(),
        web_fetcher: Arc::clone(&deps.web_fetcher),
        web_search: Arc::clone(&deps.web_search),
        image_deliverer: None,
        last_resolved_paths: Arc::new(DashMap::new()),
        platform: "cli".into(),
        channel_mask: ChannelMask::MOBILE,
        user_id: task.owner_user_id.clone(),
        group_id: None,
        is_master: true,
        mobile_admin: true,
        content_safety_admin: true,
        enforce_tool_scope: false,
        authorized_tool_names: HashSet::new(),
        authorized_master_tool_names: HashSet::new(),
        user_message: task.prompt.clone(),
        original_user_message: task.prompt.clone(),
        request_id: format!("sched-{}", task.schedule_id),
        stage: "schedule_task".into(),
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
        job_registry: Arc::clone(&deps.job_registry),
        sandbox_mode_override: sandbox_override,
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
        max_generated_image_bytes: 8 * 1024 * 1024,
        cancel: cancel.clone(),
    };

    let run_fut = engine.run(NativeAgentRunInput {
        initial_turns,
        user_prompt: task.prompt.clone(),
        has_images: false,
        allow_draw: false,
        model_group: ModelGroup::Flash,
        max_tokens: 2048,
        approval_mode: ApprovalMode::Auto,
        interactive_approval: false,
        tool_context: tool_ctx,
        approver: None,
        progress: None,
        timeout_budget: None,
        stream_delta: None,
        policy_override: Some(PolicyProfile::AdminDirect),
        context_budget_hook: None,
        max_rounds_override: Some(6),
        goal_manager: None,
        stage: format!("schedule_task_{}", task.schedule_id),
        suppress_error_details: false,
    });

    let out = tokio::time::timeout(Duration::from_secs(120), run_fut)
        .await
        .map_err(|_| "日程任务执行超时 (120s)".to_string())?
        .map_err(|e| format!("日程任务执行失败: {e}"))?;

    let final_text = if out.final_text.trim().is_empty() {
        format!("日程「{}」已完成执行（{} 步，{} 次工具调用）。", task.name, out.steps_executed, out.successful_tool_count)
    } else {
        out.final_text.trim().to_string()
    };

    // Persist execution output into admin conversation history (`source = "schedule_task"`)
    if !task.owner_user_id.trim().is_empty() {
        let now_ms = Utc::now().timestamp_millis();
        let meta = json!({
            "source": "schedule_task",
            "schedule_id": task.schedule_id,
            "schedule_name": task.name,
            "read_only": task.read_only,
            "steps_executed": out.steps_executed,
            "successful_tool_count": out.successful_tool_count,
            "created_at_ms": now_ms,
        });
        let report_body = format!("【定时日程 · {}】\n{}", task.name, final_text);
        if let Err(err) = deps
            .db
            .append_conversation_turns(
                &task.owner_user_id,
                vec![HistoryTurnInput {
                    role: "model".into(),
                    parts: json!([{ "text": report_body }]),
                    meta,
                    date_str: None,
                    created_at: None,
                }],
            )
            .await
        {
            warn!(schedule_id = %task.schedule_id, error = %err, "failed to persist schedule_task history turn");
        }
    }

    info!(
        schedule_id = %task.schedule_id,
        name = %task.name,
        steps = out.steps_executed,
        tools = out.successful_tool_count,
        "scheduled task executed via NativeAgentEngine"
    );
    Ok(final_text)
}

/// Build a production `ScheduleFireCallback` backed by `NativeAgentEngine`.
pub fn build_schedule_fire_callback(
    deps: ScheduleExecutionDeps,
    shutdown: CancellationToken,
) -> ScheduleFireCallback {
    Arc::new(move |task: ScheduledTaskRow| {
        let deps_c = deps.clone();
        let cancel = shutdown.child_token();
        Box::pin(async move { execute_scheduled_task(&deps_c, task, cancel).await })
    })
}

pub struct ScheduleService {
    db: Arc<An0Db>,
    event_bus: Option<Arc<SystemEventBus>>,
}

impl ScheduleService {
    pub fn new(db: Arc<An0Db>, event_bus: Option<Arc<SystemEventBus>>) -> Self {
        Self { db, event_bus }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_schedule(
        &self,
        owner_user_id: &str,
        name: &str,
        prompt: &str,
        kind: ScheduleRuleKind,
        expr: &str,
        timezone: Option<&str>,
        read_only: bool,
        now_ms: i64,
    ) -> Result<ScheduledTaskRow, String> {
        let tz = timezone
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SCHEDULE_TZ);
        let next_run_ms = compute_next_run_ms(kind, expr, tz, now_ms)?;
        if next_run_ms.is_none() {
            return Err("规则没有未来的触发时刻，请检查时间参数".to_string());
        }
        let schedule_id = format!("sched-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        self.db
            .create_scheduled_task(NewScheduledTask {
                schedule_id: schedule_id.clone(),
                owner_user_id: owner_user_id.to_string(),
                name: name.trim().to_string(),
                prompt: prompt.trim().to_string(),
                rule_kind: kind.as_str().to_string(),
                rule_expr: expr.trim().to_string(),
                timezone: tz.to_string(),
                enabled: true,
                read_only,
                next_run_ms,
                now_ms,
            })
            .await
            .map_err(|e| e.to_string())?;
        self.db
            .get_scheduled_task(&schedule_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "创建日程后回读失败".to_string())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_schedule(
        &self,
        schedule_id: &str,
        name: Option<&str>,
        prompt: Option<&str>,
        kind: Option<ScheduleRuleKind>,
        expr: Option<&str>,
        timezone: Option<&str>,
        enabled: Option<bool>,
        read_only: Option<bool>,
        now_ms: i64,
    ) -> Result<ScheduledTaskRow, String> {
        let existing = self
            .db
            .get_scheduled_task(schedule_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("未找到日程: {schedule_id}"))?;

        let eff_kind = kind
            .or_else(|| ScheduleRuleKind::parse(&existing.rule_kind))
            .ok_or_else(|| format!("无效的 rule_kind: {}", existing.rule_kind))?;
        let eff_expr = expr
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&existing.rule_expr);
        let eff_tz = timezone
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&existing.timezone);
        let eff_enabled = enabled.unwrap_or(existing.enabled);

        let recompute = kind.is_some()
            || expr.is_some()
            || timezone.is_some()
            || (enabled == Some(true) && (!existing.enabled || existing.next_run_ms.is_none()));

        let next_run_override = if !eff_enabled {
            Some(None)
        } else if recompute {
            let next = compute_next_run_ms(eff_kind, eff_expr, eff_tz, now_ms)?;
            if next.is_none() {
                return Err("更新后的规则没有未来触发时刻".to_string());
            }
            Some(next)
        } else {
            None
        };

        self.db
            .update_scheduled_task(
                schedule_id,
                name.map(str::trim).filter(|s| !s.is_empty()),
                prompt.map(str::trim).filter(|s| !s.is_empty()),
                kind.map(ScheduleRuleKind::as_str),
                expr.map(str::trim).filter(|s| !s.is_empty()),
                timezone.map(str::trim).filter(|s| !s.is_empty()),
                enabled,
                read_only,
                next_run_override,
                now_ms,
            )
            .await
            .map_err(|e| e.to_string())?;

        self.db
            .get_scheduled_task(schedule_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "更新日程后回读失败".to_string())
    }

    pub async fn list_schedules(
        &self,
        owner_user_id: Option<&str>,
    ) -> Result<Vec<ScheduledTaskRow>, StorageError> {
        self.db.list_scheduled_tasks(owner_user_id).await
    }

    pub async fn delete_schedule(&self, schedule_id: &str) -> Result<bool, StorageError> {
        self.db.delete_scheduled_task(schedule_id).await
    }

    /// Evaluate all due schedules at `now_ms`, firing each at most ONCE (anti-replay-storm)
    /// and respecting the 60s minimum delivery interval.
    pub async fn tick_once(
        &self,
        now_ms: i64,
        on_fire: Option<&ScheduleFireCallback>,
    ) -> Result<usize, StorageError> {
        let due = self.db.list_due_scheduled_tasks(now_ms).await?;
        let mut fired = 0usize;
        for task in due {
            // Enforce 60s minimum delivery interval
            if let Some(last) = task.last_run_ms
                && now_ms - last < MIN_SCHEDULE_INTERVAL_SECS * 1000
            {
                continue;
            }
            let kind = ScheduleRuleKind::parse(&task.rule_kind).unwrap_or(ScheduleRuleKind::After);
            // Compute next run strictly AFTER `now_ms` so downtime never causes replay storms
            let (next_run_ms, enabled_after) = if kind.is_one_shot() {
                (None, false)
            } else {
                match compute_next_run_ms(kind, &task.rule_expr, &task.timezone, now_ms) {
                    Ok(Some(ts)) => (Some(ts), true),
                    _ => (None, false),
                }
            };

            let outcome = if let Some(cb) = on_fire {
                cb(task.clone()).await
            } else {
                Ok(format!("日程 '{}' 已触发", task.name))
            };

            let (ok, detail) = match outcome {
                Ok(msg) => (true, msg),
                Err(err) => (false, err),
            };
            let receipt = json!({
                "fired_at_ms": now_ms,
                "ok": ok,
                "detail": detail.chars().take(400).collect::<String>(),
            });
            let _ = self
                .db
                .record_scheduled_task_delivery(
                    &task.schedule_id,
                    now_ms,
                    next_run_ms,
                    enabled_after,
                    receipt,
                )
                .await;

            if let Some(ref bus) = self.event_bus {
                let _ = bus.emit(
                    NewSystemEvent::new(
                        EventCategory::Scheduler,
                        if ok { EventSeverity::Info } else { EventSeverity::Warn },
                        "schedule-service",
                        format!(
                            "日程任务 [{}] {}: {}",
                            task.name,
                            if ok { "执行完成" } else { "执行异常" },
                            detail.chars().take(200).collect::<String>()
                        ),
                    )
                    .with_dedup_key(format!("schedule:{}", task.schedule_id))
                    .with_payload(json!({
                        "schedule_id": task.schedule_id,
                        "owner_user_id": task.owner_user_id,
                        "ok": ok,
                        "detail": detail.chars().take(800).collect::<String>(),
                    })),
                );
            }
            fired += 1;
        }
        Ok(fired)
    }

    /// Spawn background 15s polling loop until `shutdown` is cancelled.
    pub fn spawn_loop(
        self: Arc<Self>,
        on_fire: Option<ScheduleFireCallback>,
        shutdown: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        self.spawn_loop_with_config(None, on_fire, shutdown)
    }

    /// Spawn background 15s polling loop that checks `agent_schedule_enabled` live when `config_store` is supplied.
    pub fn spawn_loop_with_config(
        self: Arc<Self>,
        config_store: Option<Arc<ConfigStore>>,
        on_fire: Option<ScheduleFireCallback>,
        shutdown: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        if let Some(ref cfg) = config_store
                            && !cfg.get().models.features.agent_schedule_enabled
                        {
                            continue;
                        }
                        let now_ms = Utc::now().timestamp_millis();
                        if let Err(err) = self.tick_once(now_ms, on_fire.as_ref()).await {
                            warn!(error = %err, "ScheduleService tick failed");
                        }
                    }
                }
            }
        })
    }
}

/// Convenience helper for creating a default standalone `JobRegistry` when constructing `ScheduleExecutionDeps` in tests.
pub fn default_schedule_job_registry(event_bus: Option<Arc<SystemEventBus>>) -> Arc<JobRegistry> {
    Arc::new(JobRegistry::new(DEFAULT_JOB_RING_BUFFER_BYTES, event_bus))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use tempfile::TempDir;

    #[test]
    fn computes_all_six_schedule_rule_kinds() {
        // 2027-01-01 08:00:00+08:00 (Friday)
        let base_ms = DateTime::parse_from_rfc3339("2027-01-01T08:00:00+08:00")
            .unwrap()
            .timestamp_millis();

        // after
        let t_after =
            compute_next_run_ms(ScheduleRuleKind::After, "30m", DEFAULT_SCHEDULE_TZ, base_ms)
                .unwrap()
                .unwrap();
        assert_eq!(t_after - base_ms, 30 * 60 * 1000);

        // at
        let t_at = compute_next_run_ms(
            ScheduleRuleKind::At,
            "2027-01-01 09:30",
            DEFAULT_SCHEDULE_TZ,
            base_ms,
        )
        .unwrap()
        .unwrap();
        assert_eq!(t_at - base_ms, 90 * 60 * 1000);

        // every (<60s rejected)
        assert!(
            compute_next_run_ms(ScheduleRuleKind::Every, "30s", DEFAULT_SCHEDULE_TZ, base_ms)
                .is_err()
        );
        let t_every =
            compute_next_run_ms(ScheduleRuleKind::Every, "5m", DEFAULT_SCHEDULE_TZ, base_ms)
                .unwrap()
                .unwrap();
        assert_eq!(t_every - base_ms, 5 * 60 * 1000);

        // daily (past 08:00 today -> tomorrow 07:30)
        let t_daily =
            compute_next_run_ms(ScheduleRuleKind::Daily, "07:30", DEFAULT_SCHEDULE_TZ, base_ms)
                .unwrap()
                .unwrap();
        assert_eq!(t_daily - base_ms, (23 * 60 + 30) * 60 * 1000);

        // weekly (Mon 09:00 -> 3 days + 1 hour later)
        let t_weekly = compute_next_run_ms(
            ScheduleRuleKind::Weekly,
            "Mon 09:00",
            DEFAULT_SCHEDULE_TZ,
            base_ms,
        )
        .unwrap()
        .unwrap();
        assert_eq!(t_weekly - base_ms, (3 * 24 + 1) * 3600 * 1000);

        // cron: every 15 minutes
        let t_cron = compute_next_run_ms(
            ScheduleRuleKind::Cron,
            "*/15 * * * *",
            DEFAULT_SCHEDULE_TZ,
            base_ms,
        )
        .unwrap()
        .unwrap();
        assert_eq!(t_cron - base_ms, 15 * 60 * 1000);
    }

    #[tokio::test]
    async fn anti_replay_storm_fires_once_after_downtime_and_update_schedule_works() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(An0Db::open(dir.path().join("an0.db")).unwrap());
        let svc = ScheduleService::new(Arc::clone(&db), None);
        let t0 = DateTime::parse_from_rfc3339("2027-01-01T08:00:00+08:00")
            .unwrap()
            .timestamp_millis();

        let created = svc
            .create_schedule(
                "admin-1",
                "磁盘巡检",
                "检查磁盘空间",
                ScheduleRuleKind::Every,
                "10m",
                None,
                true,
                t0,
            )
            .await
            .unwrap();

        // Update schedule rule and verify next_run_ms is recomputed
        let edited = svc
            .update_schedule(
                &created.schedule_id,
                Some("磁盘与内存巡检"),
                None,
                None,
                Some("15m"),
                None,
                None,
                None,
                t0,
            )
            .await
            .unwrap();
        assert_eq!(edited.name, "磁盘与内存巡检");
        assert_eq!(edited.next_run_ms, Some(t0 + 15 * 60 * 1000));

        // Simulate 3 hours of downtime -> must fire ONLY ONCE
        let t_after_downtime = t0 + 3 * 3600 * 1000;
        let fired1 = svc.tick_once(t_after_downtime, None).await.unwrap();
        assert_eq!(fired1, 1);

        // Immediate second tick must fire 0 times (advanced strictly past now_ms)
        let fired2 = svc.tick_once(t_after_downtime + 1000, None).await.unwrap();
        assert_eq!(fired2, 0);

        let updated = db
            .get_scheduled_task(&created.schedule_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.run_count, 1);
        assert!(updated.next_run_ms.unwrap() > t_after_downtime);
        assert!(updated.receipts_json.contains("fired_at_ms"));
    }
}
