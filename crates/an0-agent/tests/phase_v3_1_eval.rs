//! Phase V3-1 Cross-Crate End-to-End Integration & Acceptance Suite.
//!
//! Exercises REAL `ToolRegistry`, `PolicyProfile`, `NativeAgentEngine`, `SubagentExploreTool`,
//! `ScheduleService` + `build_schedule_fire_callback`, `EventTriageWorker` + `run_readonly_triage_with_tools`,
//! `GoalManager` + `goal_*` tools, `episodic_lessons` + `lesson_*` tools + `RuntimeContextTracker`,
//! and Chinese FTS5 (`trigram`) + `VectorMemoryEngine` Hybrid RRF retrieval.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use an0_agent::{
    AgentProgressSink, ApprovalMode, CacheSafeContextInput, EventTriageWorker, GoalManager,
    GoalPhase, NativeAgentEngine, NativeAgentRunInput, PolicyProfile, RuntimeContextTracker,
    SUBAGENT_MAX_RESULT_CHARS, ScheduleExecutionDeps, ScheduleService, TriageDeps,
    build_schedule_fire_callback, default_schedule_job_registry, register_subagent_explore_tool,
    run_readonly_triage_with_tools, verify_tool_pairing_invariant,
};
use an0_config::{ConfigStore, ModelGroup, RuntimePaths};
use an0_llm::{
    ChatTurn, ContentPart, LlmBackend, LlmError, LlmRequestOptions, LlmResponse, ModelPoolView,
    ModelTestOutcome, ModelTestTarget, QuickIntentOptions, ToolCallBlock,
};
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_protocol::{ProcessStep, ProcessStepStatus};
use an0_storage::{
    An0Db, EventCategory, EventQuery, EventSeverity, HistoryTurnInput, NewSystemEvent,
    SystemEventBus,
};
use an0_tools::{
    ActiveGoalState, ActiveWorktreeState, ChannelMask, DEFAULT_JOB_RING_BUFFER_BYTES,
    DeliverablesTracker, JobRegistry, ObservedStateGate, SkillCatalog, TodoState, ToolContext,
    ToolRegistry, build_core_tool_registry,
};
use an0_vector::{
    DeterministicHashEmbedder, MigrationOptions, SearchPermissionFilter, VectorMemoryEngine,
    VectorStore,
};
use async_trait::async_trait;
use dashmap::DashMap;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct RecordingSink {
    steps: Mutex<Vec<ProcessStep>>,
}

impl RecordingSink {
    fn new() -> Self {
        Self {
            steps: Mutex::new(Vec::new()),
        }
    }

    fn snapshot(&self) -> Vec<ProcessStep> {
        self.steps.lock().unwrap().clone()
    }
}

impl AgentProgressSink for RecordingSink {
    fn emit(&self, step: ProcessStep) {
        self.steps.lock().unwrap().push(step);
    }
}

/// Scripted LlmBackend supporting deterministic multi-step responses and message inspection.
type ScriptHandler =
    Box<dyn Fn(usize, &[ChatTurn], &LlmRequestOptions) -> Result<LlmResponse, LlmError> + Send + Sync>;

struct ScriptedLlm {
    calls: AtomicUsize,
    seen_stages: Mutex<Vec<String>>,
    handler: ScriptHandler,
}

impl ScriptedLlm {
    fn new<F>(f: F) -> Arc<Self>
    where
        F: Fn(usize, &[ChatTurn], &LlmRequestOptions) -> Result<LlmResponse, LlmError>
            + Send
            + Sync
            + 'static,
    {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            seen_stages: Mutex::new(Vec::new()),
            handler: Box::new(f),
        })
    }

    fn stages(&self) -> Vec<String> {
        self.seen_stages.lock().unwrap().clone()
    }
}

#[async_trait]
impl LlmBackend for ScriptedLlm {
    async fn make_request(
        &self,
        messages: &[ChatTurn],
        options: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_stages.lock().unwrap().push(options.stage.clone());
        (self.handler)(idx, messages, options)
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
    fn model_group_status_snapshot(&self) -> Value {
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

fn ok_text(data: impl Into<String>) -> Result<LlmResponse, LlmError> {
    Ok(LlmResponse {
        data: data.into(),
        model_id: "mock-flash".into(),
        provider_id: "mock".into(),
        finish_reason: Some("stop".into()),
        usage: None,
        tool_calls: vec![],
        reasoning_content: None,
        elapsed_ms: 5,
    })
}

fn ok_tool_calls(calls: Vec<ToolCallBlock>) -> Result<LlmResponse, LlmError> {
    Ok(LlmResponse {
        data: String::new(),
        model_id: "mock-flash".into(),
        provider_id: "mock".into(),
        finish_reason: Some("tool_calls".into()),
        usage: None,
        tool_calls: calls,
        reasoning_content: None,
        elapsed_ms: 5,
    })
}

struct TestEnv {
    dir: TempDir,
    paths: RuntimePaths,
    config: Arc<ConfigStore>,
    db: Arc<An0Db>,
    bus: Arc<SystemEventBus>,
    vector: Arc<VectorMemoryEngine>,
    tools: Arc<ToolRegistry>,
    web_fetcher: Arc<WebFetchClient>,
    web_search: Arc<WebSearchClient>,
}

impl TestEnv {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let paths = RuntimePaths::from_root(dir.path());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::create_dir_all(&paths.workspace_dir).unwrap();
        std::fs::create_dir_all(&paths.skills_dir).unwrap();
        std::fs::write(
            paths.config_file("models_config.yaml"),
            r#"
providers:
  - id: mock
    name: Mock
    base_url: http://127.0.0.1:9999/v1
    api_key: test
models:
  - id: mock-flash
    alias: flash
    provider: mock
    supports_native_tools: true
model_groups:
  flash:
    chat_models: [mock-flash]
    draw_models: []
---
vector_memory:
  enabled: true
agent_subagent_enabled: true
agent_subagent_max_concurrency: 2
agent_schedule_enabled: true
agent_auto_triage_enabled: true
agent_auto_triage_cooldown_mins: 1
"#,
        )
        .unwrap();
        let config = Arc::new(ConfigStore::load(paths.clone()).unwrap());
        let db = Arc::new(An0Db::open(paths.an0_db_file()).unwrap());
        let bus = SystemEventBus::open_in_memory().unwrap();
        let vstore = Arc::new(VectorStore::open(paths.vectors_db_file()).unwrap());
        let emb = Arc::new(DeterministicHashEmbedder::new("v3-1-eval-emb", 64));
        let vector = Arc::new(VectorMemoryEngine::new(
            Arc::clone(&config),
            Arc::clone(&db),
            vstore,
            Some(emb),
        ));
        let mut reg = build_core_tool_registry();
        register_subagent_explore_tool(&mut reg, 2);
        let tools = Arc::new(reg);
        let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
        let web_fetcher = Arc::new(WebFetchClient::new(browser));
        let web_search = Arc::new(WebSearchClient::new());
        Self {
            dir,
            paths,
            config,
            db,
            bus,
            vector,
            tools,
            web_fetcher,
            web_search,
        }
    }

    fn admin_ctx(&self, llm: Arc<dyn LlmBackend>, user_id: &str) -> ToolContext {
        ToolContext {
            paths: self.paths.clone(),
            config: Arc::clone(&self.config),
            db: Arc::clone(&self.db),
            event_bus: Some(Arc::clone(&self.bus)),
            llm,
            vector: Some(Arc::clone(&self.vector)),
            web_fetcher: Arc::clone(&self.web_fetcher),
            web_search: Arc::clone(&self.web_search),
            image_deliverer: None,
            last_resolved_paths: Arc::new(DashMap::new()),
            platform: "mobile_client".into(),
            channel_mask: ChannelMask::MOBILE,
            user_id: user_id.into(),
            group_id: None,
            is_master: true,
            mobile_admin: true,
            content_safety_admin: true,
            enforce_tool_scope: false,
            authorized_tool_names: HashSet::new(),
            authorized_master_tool_names: HashSet::new(),
            user_message: String::new(),
            original_user_message: String::new(),
            request_id: "req-v3-1".into(),
            stage: "v3_1_eval".into(),
            agent_task_id: String::new(),
            confirmed_pending_action: false,
            skip_directory_safety: false,
            approved_private_origins: Vec::new(),
            allow_private_network: false,
            allowed_workspace_roots: vec![self.paths.workspace_dir.clone()],
            allowed_read_only_roots: Vec::new(),
            observed_state: Arc::new(ObservedStateGate::new()),
            spill_store: None,
            todo_state: TodoState::new(),
            todo_step_counter: Arc::new(AtomicUsize::new(0)),
            job_registry: Arc::new(JobRegistry::new(
                DEFAULT_JOB_RING_BUFFER_BYTES,
                Some(Arc::clone(&self.bus)),
            )),
            sandbox_mode_override: None,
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
            cancel: CancellationToken::new(),
        }
    }
}

/// Acceptance #1:
/// `NativeAgentEngine` invokes `subagent_explore` -> returns <= 4000-char concise summary,
/// pushes nested `ProcessStep` updates, blocks recursive `subagent_explore` calls, and sets
/// `is_error = true` on forbidden tools.
#[tokio::test]
async fn v3_1_subagent_explore_e2e_progress_and_recursion_guard() {
    let env = TestEnv::new();
    std::fs::write(
        env.paths.workspace_dir.join("notes.txt"),
        "line1: hello\nline2: AN0_SUBAGENT_TARGET_TOKEN\n",
    )
    .unwrap();

    let llm = ScriptedLlm::new(|_idx, messages, opts| {
        if opts.stage.starts_with("main_chat") {
            let saw_subagent_result = messages.iter().any(|m| {
                m.parts.iter().any(|p| match p {
                    ContentPart::ToolResult(r) => r.tool_name == "subagent_explore",
                    _ => false,
                })
            });
            if !saw_subagent_result {
                // Verify `subagent_explore` is exposed in parent native tool schemas
                let has_schema = opts.tools.iter().any(|t| {
                    t.pointer("/function/name").and_then(Value::as_str) == Some("subagent_explore")
                });
                assert!(has_schema, "admin parent must see subagent_explore tool");
                ok_tool_calls(vec![ToolCallBlock {
                    id: "call_sub_1".into(),
                    name: "subagent_explore".into(),
                    arguments_json: json!({
                        "objective": "找出工作区中 AN0_SUBAGENT_TARGET_TOKEN 所在文件和行号",
                        "scope_hint": ".",
                        "max_steps": 4
                    })
                    .to_string(),
                    provider_extra: None,
                }])
            } else {
                ok_text("已通过只读子代理定位目标标记：notes.txt:2。")
            }
        } else {
            // Inside child subagent: ensure `subagent_explore` is NOT in child tool schemas
            assert!(
                !opts.tools.iter().any(|t| {
                    t.pointer("/function/name").and_then(Value::as_str) == Some("subagent_explore")
                }),
                "child subagent must never see subagent_explore schema"
            );
            let saw_recursion_block = messages.iter().any(|m| {
                m.parts.iter().any(|p| match p {
                    ContentPart::ToolResult(r) => {
                        r.tool_name == "subagent_explore"
                            && r.is_error
                            && r.content.contains("SUBAGENT_TOOL_FORBIDDEN")
                    }
                    _ => false,
                })
            });
            let saw_read_hit = messages.iter().any(|m| {
                m.parts.iter().any(|p| match p {
                    ContentPart::ToolResult(r) => {
                        r.tool_name == "workspace_read"
                            && !r.is_error
                            && r.content.contains("AN0_SUBAGENT_TARGET_TOKEN")
                    }
                    _ => false,
                })
            });
            if !saw_recursion_block && !saw_read_hit {
                // Attempt BOTH a forbidden recursive call AND a legitimate read-only tool
                ok_tool_calls(vec![
                    ToolCallBlock {
                        id: "sub_tc_rec".into(),
                        name: "subagent_explore".into(),
                        arguments_json: r#"{"objective":"recursive attempt"}"#.into(),
                        provider_extra: None,
                    },
                    ToolCallBlock {
                        id: "sub_tc_read".into(),
                        name: "workspace_read".into(),
                        arguments_json: r#"{"path":"notes.txt"}"#.into(),
                        provider_extra: None,
                    },
                ])
            } else {
                assert!(saw_recursion_block, "recursive subagent_explore must be blocked with is_error=true");
                assert!(saw_read_hit, "workspace_read inside subagent must succeed");
                ok_text("证据：notes.txt 第 2 行包含 AN0_SUBAGENT_TARGET_TOKEN。".repeat(160))
            }
        }
    });

    let sink = Arc::new(RecordingSink::new());
    let engine = NativeAgentEngine::new(
        Arc::clone(&env.tools),
        Arc::new(SkillCatalog::new(env.paths.skills_dir.clone())),
    );
    let mut tracker = RuntimeContextTracker::new();
    let initial_turns = tracker.build_initial_turns(CacheSafeContextInput {
        static_system_prompt: "Test admin agent".into(),
        user_prompt: "用子代理查一下工作区里的目标标记".into(),
        ..Default::default()
    });

    let out = engine
        .run(NativeAgentRunInput {
            initial_turns,
            user_prompt: "用子代理查一下工作区里的目标标记".into(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            max_tokens: 1024,
            approval_mode: ApprovalMode::Auto,
            interactive_approval: false,
            tool_context: env.admin_ctx(Arc::clone(&llm) as Arc<dyn LlmBackend>, "admin-1"),
            approver: None,
            progress: Some(Arc::clone(&sink) as Arc<dyn AgentProgressSink>),
            timeout_budget: None,
            stream_delta: None,
            policy_override: Some(PolicyProfile::AdminDirect),
            context_budget_hook: None,
            max_rounds_override: Some(6),
            goal_manager: None,
            stage: "main_chat".into(),
            suppress_error_details: false,
        })
        .await
        .unwrap();

    assert!(out.final_text.contains("notes.txt:2"));
    verify_tool_pairing_invariant(&out.final_messages).unwrap();
    // Verify nested subagent result was bounded <= 4000 chars
    let sub_result_text = out
        .final_messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .find_map(|p| match p {
            ContentPart::ToolResult(r) if r.tool_name == "subagent_explore" => Some(r.content.clone()),
            _ => None,
        })
        .expect("parent messages must contain subagent_explore ToolResult");
    assert!(sub_result_text.chars().count() <= SUBAGENT_MAX_RESULT_CHARS + 120);

    // Verify nested ProcessStep frames from subagent reached parent progress sink
    let steps = sink.snapshot();
    assert!(
        steps
            .iter()
            .any(|s| s.id.starts_with("subagent_") && s.status == ProcessStepStatus::Completed && !s.entries.is_empty()),
        "nested subagent ProcessStep with entries must be emitted to parent sink"
    );

    // Direct depth>=1 invocation through ToolRegistry must also be blocked
    let mut nested_ctx = env.admin_ctx(Arc::clone(&llm) as Arc<dyn LlmBackend>, "admin-1");
    nested_ctx.subagent_depth = 1;
    let rec_out = env
        .tools
        .execute(
            "subagent_explore",
            json!({"objective": "should fail at depth 1"}),
            &nested_ctx,
        )
        .await
        .unwrap();
    assert!(!rec_out.protocol.ok);
    assert!(rec_out.data.to_string().contains("SUBAGENT_RECURSION_FORBIDDEN"));
    drop(env.dir);
}

/// Acceptance #2:
/// Create `after: 1m` schedule via `schedule_create` -> trigger real read-only Agent execution
/// via `ScheduleService::tick_once` + `build_schedule_fire_callback` -> output persists to
/// `user_histories` (`source="schedule_task"`), `scheduled_tasks.receipts_json`, and `events.db`.
#[tokio::test]
async fn v3_1_schedule_create_fire_readonly_agent_persists_history_and_event() {
    let env = TestEnv::new();
    let llm = ScriptedLlm::new(|_idx, messages, opts| {
        // Read-only scheduled execution MUST NOT expose mutating tools like shell_exec
        assert!(
            !opts.tools.iter().any(|t| {
                t.pointer("/function/name").and_then(Value::as_str) == Some("shell_exec")
            }),
            "read-only scheduled run must never expose shell_exec"
        );
        let saw_sys = messages.iter().any(|m| {
            m.parts.iter().any(|p| match p {
                ContentPart::ToolResult(r) => r.tool_name == "system_info" && !r.is_error,
                _ => false,
            })
        });
        if !saw_sys {
            ok_tool_calls(vec![ToolCallBlock {
                id: "sched_sys_1".into(),
                name: "system_info".into(),
                arguments_json: r#"{"scope":"overview"}"#.into(),
                provider_extra: None,
            }])
        } else {
            ok_text("定时只读巡检完成：主机 CPU 与内存状态正常，无异常告警。")
        }
    });

    let ctx = env.admin_ctx(Arc::clone(&llm) as Arc<dyn LlmBackend>, "admin-sched");

    // 1) Create `after: 1m` schedule via `schedule_create` tool
    let created = env
        .tools
        .execute(
            "schedule_create",
            json!({
                "name": "一分钟巡检",
                "prompt": "采集主机概览并汇报状态",
                "rule_kind": "after",
                "rule_expr": "1m",
                "read_only": true
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(created.protocol.ok, "schedule_create failed: {:?}", created.data);
    let sched_id = created.data["schedule"]["schedule_id"]
        .as_str()
        .unwrap()
        .to_string();
    let next_run_ms = created.data["schedule"]["next_run_ms"].as_i64().unwrap();

    // 2) Verify `schedule_list` returns it
    let listed = env.tools.execute("schedule_list", json!({}), &ctx).await.unwrap();
    assert!(listed.protocol.ok);
    assert_eq!(listed.data["count"].as_u64(), Some(1));

    // 3) Advance clock past `next_run_ms` and tick with real `build_schedule_fire_callback`
    let fire_cb = build_schedule_fire_callback(
        ScheduleExecutionDeps {
            config_store: Arc::clone(&env.config),
            paths: env.paths.clone(),
            db: Arc::clone(&env.db),
            llm: Arc::clone(&llm) as Arc<dyn LlmBackend>,
            vector: Some(Arc::clone(&env.vector)),
            event_bus: Some(Arc::clone(&env.bus)),
            tools: Arc::clone(&env.tools),
            web_fetcher: Arc::clone(&env.web_fetcher),
            web_search: Arc::clone(&env.web_search),
            job_registry: default_schedule_job_registry(Some(Arc::clone(&env.bus))),
        },
        CancellationToken::new(),
    );
    let svc = ScheduleService::new(Arc::clone(&env.db), Some(Arc::clone(&env.bus)));
    let fired = svc.tick_once(next_run_ms + 500, Some(&fire_cb)).await.unwrap();
    assert_eq!(fired, 1);

    // 4) Verify delivery receipt persisted & one-shot disabled
    let row = env.db.get_scheduled_task(&sched_id).await.unwrap().unwrap();
    assert_eq!(row.run_count, 1);
    assert!(!row.enabled, "one-shot after schedule must disable after firing");
    assert!(row.receipts_json.contains("定时只读巡检完成"));

    // 5) Verify result persisted into admin `user_histories` with `meta.source = "schedule_task"`
    let hist = env.db.get_conversation_history("admin-sched").await.unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].meta["source"].as_str(), Some("schedule_task"));
    assert_eq!(hist[0].meta["schedule_id"].as_str(), Some(sched_id.as_str()));
    assert!(hist[0].parts.to_string().contains("定时只读巡检完成"));

    // 6) Verify scheduler event emitted into `events.db`
    let events = env.bus.query(&EventQuery::default()).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.category == "scheduler" && e.source == "schedule-service" && e.summary.contains("一分钟巡检")),
        "expected scheduler delivery event in events.db"
    );

    // 7) Verify `schedule_edit` and `schedule_delete`
    let edited = env
        .tools
        .execute(
            "schedule_edit",
            json!({
                "schedule_id": sched_id,
                "name": "改名巡检",
                "rule_kind": "every",
                "rule_expr": "10m",
                "enabled": true
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(edited.protocol.ok);
    assert_eq!(edited.data["schedule"]["name"].as_str(), Some("改名巡检"));

    let deleted = env
        .tools
        .execute("schedule_delete", json!({ "schedule_id": sched_id }), &ctx)
        .await
        .unwrap();
    assert!(deleted.protocol.ok);
    assert!(env.db.get_scheduled_task(&sched_id).await.unwrap().is_none());
}

/// Acceptance #3:
/// `EventTriageWorker` receives a high-severity `error` event -> genuinely calls at least one
/// read-only tool (`system_events_query`) -> outputs an evidence-backed root-cause report stored
/// in `events.db` without self-triggering.
#[tokio::test]
async fn v3_1_event_triage_worker_executes_readonly_tools_and_writes_evidence_report() {
    let env = TestEnv::new();

    // Emit an operational Error alert into events.db
    let alert_out = env
        .bus
        .emit(
            NewSystemEvent::new(
                EventCategory::RuntimeError,
                EventSeverity::Error,
                "db-pool",
                "SQLite 连接池超时错误 ERR_POOL_TIMEOUT",
            )
            .with_dedup_key("runtime:db_pool_timeout"),
        )
        .unwrap();

    let llm = ScriptedLlm::new(|idx, messages, opts| {
        // On non-wrap-up steps, must expose only read-only triage tools (never shell_exec or workspace_write)
        if idx == 0 {
            assert!(
                opts.tools.iter().any(|t| {
                    t.pointer("/function/name").and_then(Value::as_str)
                        == Some("system_events_query")
                }),
                "triage agent must see system_events_query"
            );
        }
        assert!(
            !opts.tools.iter().any(|t| {
                matches!(
                    t.pointer("/function/name").and_then(Value::as_str),
                    Some("shell_exec" | "workspace_write" | "workspace_patch")
                )
            }),
            "triage agent must never see mutating tools"
        );

        let saw_events_query = messages.iter().any(|m| {
            m.parts.iter().any(|p| match p {
                ContentPart::ToolResult(r) => {
                    r.tool_name == "system_events_query"
                        && !r.is_error
                        && r.content.contains("ERR_POOL_TIMEOUT")
                }
                _ => false,
            })
        });
        if !saw_events_query {
            ok_tool_calls(vec![ToolCallBlock {
                id: "triage_ev_q1".into(),
                name: "system_events_query".into(),
                arguments_json: r#"{"category":"runtime_error","since_minutes":60}"#.into(),
                provider_extra: None,
            }])
        } else {
            ok_text(
                "《根因分析与建议操作》\n1. 确定性证据：通过 system_events_query 确认事件包含 ERR_POOL_TIMEOUT。\n2. 可能根因：长事务阻塞 SQLite WAL 写入。\n3. 建议操作：管理员确认后检查慢查询与锁持有时间。",
            )
        }
    });

    let deps = TriageDeps {
        config_store: Arc::clone(&env.config),
        paths: env.paths.clone(),
        db: Arc::clone(&env.db),
        llm: Arc::clone(&llm) as Arc<dyn LlmBackend>,
        event_bus: Arc::clone(&env.bus),
        vector: Some(Arc::clone(&env.vector)),
        tools: Arc::clone(&env.tools),
        web_fetcher: Arc::clone(&env.web_fetcher),
        web_search: Arc::clone(&env.web_search),
    };

    let report = run_readonly_triage_with_tools(&deps, alert_out.event.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert!(
        report.tools_used.iter().any(|t| t == "system_events_query"),
        "triage must have called system_events_query, got: {:?}",
        report.tools_used
    );
    assert!(report.analysis.contains("确定性证据"));
    assert!(report.steps_executed <= 5);

    let all_events = env.bus.query(&EventQuery::default()).unwrap();
    let stored_report = all_events
        .iter()
        .find(|e| e.source == "event-triage")
        .expect("triage report must be stored in events.db");
    assert!(!EventTriageWorker::is_eligible_alert(stored_report));
    assert!(
        stored_report
            .payload_json
            .as_deref()
            .unwrap_or("")
            .contains("system_events_query")
    );
    assert!(!llm.stages().is_empty());
}

/// Acceptance #4:
/// Create Goal -> save checkpoint & pending TodoState -> simulate server restart (`paused(server_restarted)`)
/// -> resume via `goal_resume` inside `NativeAgentEngine` -> restores TodoState -> completes Goal!
#[tokio::test]
async fn v3_1_goal_create_restart_pause_and_resume_to_completion_e2e() {
    let env = TestEnv::new();
    let goal_mgr = Arc::new(GoalManager::new(
        Arc::clone(&env.db),
        Some(Arc::clone(&env.bus)),
    ));
    let engine = NativeAgentEngine::new(
        Arc::clone(&env.tools),
        Arc::new(SkillCatalog::new(env.paths.skills_dir.clone())),
    );

    // Round 1: Agent creates a goal and writes 2 todos (1 completed, 1 pending)
    let llm_r1 = ScriptedLlm::new(|idx, _messages, _opts| match idx {
        0 => ok_tool_calls(vec![
            ToolCallBlock {
                id: "g_create_1".into(),
                name: "goal_create".into(),
                arguments_json: json!({
                    "objective": "完成服务器健康检查与磁盘归档",
                    "max_goal_rounds": 4
                })
                .to_string(),
                provider_extra: None,
            },
            ToolCallBlock {
                id: "g_todo_1".into(),
                name: "todo_write".into(),
                arguments_json: json!({
                    "todos": [
                        { "content": "检查系统概览", "status": "completed" },
                        { "content": "归档旧日志", "status": "pending" }
                    ]
                })
                .to_string(),
                provider_extra: None,
            },
        ]),
        _ => ok_text("第一轮已完成系统检查，下一步将归档旧日志。"),
    });

    let mut tracker = RuntimeContextTracker::new();
    let turns_r1 = tracker.build_initial_turns(CacheSafeContextInput {
        static_system_prompt: "Admin agent".into(),
        user_prompt: "启动多轮目标：完成服务器健康检查与磁盘归档".into(),
        ..Default::default()
    });
    let _out1 = engine
        .run(NativeAgentRunInput {
            initial_turns: turns_r1,
            user_prompt: "启动多轮目标：完成服务器健康检查与磁盘归档".into(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            max_tokens: 1024,
            approval_mode: ApprovalMode::Auto,
            interactive_approval: false,
            tool_context: env.admin_ctx(Arc::clone(&llm_r1) as Arc<dyn LlmBackend>, "admin-goal"),
            approver: None,
            progress: None,
            timeout_budget: None,
            stream_delta: None,
            policy_override: Some(PolicyProfile::AdminDirect),
            context_budget_hook: None,
            max_rounds_override: Some(4),
            goal_manager: Some(Arc::clone(&goal_mgr)),
            stage: "goal_r1".into(),
            suppress_error_details: false,
        })
        .await
        .unwrap();

    // Verify goal was persisted with checkpoint + plan_json and paused awaiting next round
    let goals = goal_mgr.list_goals(Some("admin-goal"), None, 10).await.unwrap();
    assert_eq!(goals.len(), 1);
    let g1 = &goals[0];
    let goal_id = g1.task_id.clone();
    assert_eq!(g1.rounds_started, 1);
    assert!(g1.checkpoint_messages_json.as_deref().is_some_and(|s| s.contains("第一轮")));
    assert!(g1.plan_json.as_deref().is_some_and(|s| s.contains("归档旧日志")));

    // Simulate active goal interrupted by server restart -> `recover_on_startup` marks `paused(server_restarted)`
    let _ = goal_mgr.resume_goal(&goal_id).await.unwrap();
    let recovered = goal_mgr.recover_on_startup().await.unwrap();
    assert_eq!(recovered.len(), 1);
    let paused_row = goal_mgr.get_goal(&goal_id).await.unwrap().unwrap();
    assert_eq!(GoalPhase::parse(&paused_row.goal_phase), GoalPhase::Paused);
    assert_eq!(
        paused_row.blocked_reason_code.as_deref(),
        Some("server_restarted")
    );

    // Round 2: Agent calls `goal_resume`, marks all todos completed, finishes cleanly -> Goal transitions to `complete`!
    let goal_id_for_llm = goal_id.clone();
    let llm_r2 = ScriptedLlm::new(move |idx, messages, _opts| match idx {
        0 => ok_tool_calls(vec![ToolCallBlock {
            id: "g_resume_1".into(),
            name: "goal_resume".into(),
            arguments_json: json!({ "task_id": goal_id_for_llm }).to_string(),
            provider_extra: None,
        }]),
        1 => {
            // Confirm `goal_resume` returned persisted checkpoint & restored todo count
            let saw_restored = messages.iter().any(|m| {
                m.parts.iter().any(|p| match p {
                    ContentPart::ToolResult(r) => {
                        r.tool_name == "goal_resume" && r.content.contains("归档旧日志")
                    }
                    _ => false,
                })
            });
            assert!(saw_restored, "goal_resume must return saved checkpoint/todo plan");
            ok_tool_calls(vec![ToolCallBlock {
                id: "g_todo_done".into(),
                name: "todo_write".into(),
                arguments_json: json!({
                    "todos": [
                        { "content": "检查系统概览", "status": "completed" },
                        { "content": "归档旧日志", "status": "completed" }
                    ]
                })
                .to_string(),
                provider_extra: None,
            }])
        }
        _ => ok_text("全部检查与日志归档已完成，目标收官。"),
    });

    let turns_r2 = tracker.build_initial_turns(CacheSafeContextInput {
        static_system_prompt: "Admin agent".into(),
        user_prompt: format!("请恢复并完成目标 {goal_id}"),
        ..Default::default()
    });
    let out2 = engine
        .run(NativeAgentRunInput {
            initial_turns: turns_r2,
            user_prompt: format!("请恢复并完成目标 {goal_id}"),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            max_tokens: 1024,
            approval_mode: ApprovalMode::Auto,
            interactive_approval: false,
            tool_context: env.admin_ctx(Arc::clone(&llm_r2) as Arc<dyn LlmBackend>, "admin-goal"),
            approver: None,
            progress: None,
            timeout_budget: None,
            stream_delta: None,
            policy_override: Some(PolicyProfile::AdminDirect),
            context_budget_hook: None,
            max_rounds_override: Some(5),
            goal_manager: Some(Arc::clone(&goal_mgr)),
            stage: "goal_r2".into(),
            suppress_error_details: false,
        })
        .await
        .unwrap();
    assert!(out2.final_text.contains("目标收官"));

    let completed = goal_mgr.get_goal(&goal_id).await.unwrap().unwrap();
    assert_eq!(GoalPhase::parse(&completed.goal_phase), GoalPhase::Complete);
    assert_eq!(completed.rounds_started, 2);
}

/// Acceptance #5:
/// Chinese FTS5 (`trigram`) hits unspaced Chinese phrases ("数据库连接超时", "千禧年研讨会"),
/// covers `memory_checkpoints`, avoids matching JSON key `"text"`, deduplicates deterministically
/// in Hybrid RRF without duplicates, enforces strict user/group isolation, and feeds into
/// `build_semantic_memory_context` auto-recall.
#[tokio::test]
async fn v3_1_chinese_fts5_hybrid_rrf_permissions_and_auto_recall() {
    let env = TestEnv::new();

    // Populate Alice & Bob histories, summaries, checkpoints, and draw_only turn
    env.db
        .append_conversation_turns(
            "alice",
            vec![
                HistoryTurnInput {
                    role: "user".into(),
                    parts: json!([{"text": "昨晚排查发现生产环境的数据库连接超时是由于 WAL 锁争用导致的"}]),
                    meta: json!({"source": "mobile_chat"}),
                    date_str: Some("2027-01-02".into()),
                    created_at: None,
                },
                HistoryTurnInput {
                    role: "model".into(),
                    parts: json!([{"text": "仅绘图测试：千禧年研讨会海报背景"}]),
                    meta: json!({"source": "mobile_chat", "draw_only": true}),
                    date_str: Some("2027-01-02".into()),
                    created_at: None,
                },
            ],
        )
        .await
        .unwrap();

    env.db
        .save_checkpoint(
            "alice",
            "长期记忆锚点：用户是千禧年研讨会书记生盐诺亚的架构师，服务端口 127.0.0.1:8700。",
            "2027-01-01",
            20,
            "full",
        )
        .await
        .unwrap();

    env.db
        .append_conversation_turns(
            "bob",
            vec![HistoryTurnInput {
                role: "user".into(),
                parts: json!([{"text": "Bob私密记录：数据库连接超时密码为 SECRET_BOB_999"}]),
                meta: json!({"source": "mobile_chat"}),
                date_str: Some("2027-01-02".into()),
                created_at: None,
            }],
        )
        .await
        .unwrap();

    env.db
        .save_group_message_log(
            "9001",
            "gm-1",
            None,
            "charlie",
            "Charlie",
            "群里讨论了周末烧烤计划",
            &json!([]),
            None,
            false,
            false,
        )
        .await
        .unwrap();

    assert!(
        env.vector
            .migrate_from_sqlite(MigrationOptions::default())
            .await
            .unwrap()
            .ok
    );

    // 1) Raw FTS5 must NOT match JSON key `"text"`
    let json_noise = env
        .db
        .search_memory_fts("text", Some("alice".into()), 10)
        .await
        .unwrap();
    assert!(
        json_noise.is_empty(),
        "FTS5 must index plain readable text, never JSON key 'text'"
    );

    // 2) Unspaced Chinese phrases hit user_histories & memory_checkpoints (and exclude draw_only!)
    let db_hits = env
        .db
        .search_memory_fts("数据库连接超时", Some("alice".into()), 10)
        .await
        .unwrap();
    assert_eq!(db_hits.len(), 1);
    assert_eq!(db_hits[0].source, "user_history");
    assert!(db_hits[0].text.contains("WAL 锁争用"));

    let ckpt_hits = env
        .db
        .search_memory_fts("千禧年研讨会", Some("alice".into()), 10)
        .await
        .unwrap();
    assert_eq!(ckpt_hits.len(), 1, "draw_only must be excluded; checkpoint must match");
    assert_eq!(ckpt_hits[0].source, "memory_checkpoint");

    // 2-char Chinese query fallback works too
    let short_hits = env
        .db
        .search_memory_fts("诺亚", Some("alice".into()), 10)
        .await
        .unwrap();
    assert!(!short_hits.is_empty());

    // 3) Hybrid RRF via `memory_search` tool: no duplicates, strict user & group isolation!
    let dummy_llm = ScriptedLlm::new(|_, _, _| ok_text("ok"));
    let mut alice_master_ctx = env.admin_ctx(Arc::clone(&dummy_llm) as Arc<dyn LlmBackend>, "alice");
    alice_master_ctx.group_id = Some("9001".into());
    alice_master_ctx.platform = "qq_one_bot".into();

    // Master `scope = all` MUST NOT leak Bob's private `SECRET_BOB_999`!
    let all_out = env
        .tools
        .execute(
            "memory_search",
            json!({ "query": "数据库连接超时", "scope": "all", "limit": 8 }),
            &alice_master_ctx,
        )
        .await
        .unwrap();
    assert!(all_out.protocol.ok);
    let all_hits = all_out.data["hits"].as_array().unwrap();
    assert!(
        !all_hits
            .iter()
            .any(|h| h["text"].as_str().unwrap_or("").contains("SECRET_BOB_999")),
        "scope='all' without requested_user_id must NEVER leak Bob's private history!"
    );
    // Alice's row matched by both Vector and FTS5 must be fused into ONE single hybrid_rrf entry (no duplicates!)
    let alice_db_matches: Vec<&Value> = all_hits
        .iter()
        .filter(|h| h["text"].as_str().unwrap_or("").contains("WAL 锁争用"))
        .collect();
    assert_eq!(
        alice_db_matches.len(),
        1,
        "Vector + FTS5 match on same (source_table, row_id) must dedup into 1 entry"
    );
    assert_eq!(
        alice_db_matches[0]["metadata"]["retrieval"].as_str(),
        Some("hybrid_rrf")
    );

    // Group-only scope (`current_group`) MUST NOT mix in Alice's private history!
    let grp_out = env
        .tools
        .execute(
            "memory_search",
            json!({ "query": "数据库连接超时", "scope": "current_group", "limit": 8 }),
            &alice_master_ctx,
        )
        .await
        .unwrap();
    assert!(grp_out.protocol.ok);
    let grp_hits = grp_out.data["hits"].as_array().unwrap();
    assert!(
        !grp_hits
            .iter()
            .any(|h| h["text"].as_str().unwrap_or("").contains("WAL 锁争用")),
        "group-only scope must never mix private personal history via FTS5"
    );

    // 4) Auto-recall (`build_semantic_memory_context`) includes Hybrid RRF FTS5 hits (even for natural-language Chinese prompts)
    let auto_ctx = env
        .vector
        .build_semantic_memory_context(
            "帮我回忆一下上次数据库连接超时和千禧年研讨会的记录",
            SearchPermissionFilter {
                actor_user_id: "alice".into(),
                is_master: true,
                allow_cross_group: false,
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        auto_ctx.formatted.contains("WAL 锁争用"),
        "auto-recall must surface exact Chinese FTS5 hit: {}",
        auto_ctx.formatted
    );
    assert!(!auto_ctx.formatted.contains("SECRET_BOB_999"));
}

/// Acceptance #6:
/// Full `episodic_lessons` lifecycle: `lesson_propose` -> NOT recalled before approval ->
/// `lesson_review(approve)` -> auto-injected into `RuntimeContextTracker` `<system-reminder>` ->
/// `hit_count` increments -> `lesson_review(retire)` stops recall.
#[tokio::test]
async fn v3_1_episodic_lessons_propose_approve_inject_hit_count_and_retire_e2e() {
    let env = TestEnv::new();
    let dummy_llm = ScriptedLlm::new(|_, _, _| ok_text("ok"));
    let ctx = env.admin_ctx(Arc::clone(&dummy_llm) as Arc<dyn LlmBackend>, "admin-1");

    // 1) Propose a new lesson
    let prop = env
        .tools
        .execute(
            "lesson_propose",
            json!({
                "domain": "ops",
                "trigger_pattern": "SELinux, an0-server, 权限拒绝",
                "lesson_text": "在 Fedora-Yui 上部署新二进制后必须执行 restorecon 修复 SELinux 上下文。"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(prop.protocol.ok);
    let lesson_id = prop.data["id"].as_i64().unwrap();
    assert_eq!(prop.data["status"].as_str(), Some("proposed"));

    // 2) Before approval, recall MUST return empty!
    let pre = env
        .db
        .recall_approved_episodic_lessons(None, "an0-server 启动出现权限拒绝", 3)
        .await
        .unwrap();
    assert!(pre.is_empty(), "proposed lesson must NEVER be auto-recalled before approval");

    // 3) Admin approves via `lesson_review`
    let rev = env
        .tools
        .execute(
            "lesson_review",
            json!({ "id": lesson_id, "decision": "approve" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(rev.protocol.ok);
    assert_eq!(rev.data["status"].as_str(), Some("approved"));

    // 4) Recall matches and injects into `RuntimeContextTracker` dynamic `<system-reminder>`
    let recalled = env
        .db
        .recall_approved_episodic_lessons(None, "an0-server 启动出现权限拒绝", 3)
        .await
        .unwrap();
    assert_eq!(recalled.len(), 1);
    assert_eq!(recalled[0].id, lesson_id);

    let formatted_lessons: Vec<String> = recalled
        .iter()
        .map(|l| format!("#{} [{}] {}", l.id, l.domain, l.lesson_text))
        .collect();
    let mut tracker = RuntimeContextTracker::new();
    let turns = tracker.build_initial_turns(CacheSafeContextInput {
        static_system_prompt: "Static prompt".into(),
        episodic_lessons: formatted_lessons,
        user_prompt: "an0-server 启动出现权限拒绝怎么修？".into(),
        ..Default::default()
    });
    // System turn stays cache-safe (no lesson injected in static system turn)
    assert!(!format!("{:?}", turns[0]).contains("restorecon"));
    // Final user turn `<system-reminder>` contains the approved lesson!
    let last_body = format!("{:?}", turns.last().unwrap());
    assert!(last_body.contains("已批准的历史经验教训"));
    assert!(last_body.contains("restorecon"));

    // 5) Verify `hit_count` incremented via `lesson_list`
    let listed = env
        .tools
        .execute("lesson_list", json!({ "status": "approved" }), &ctx)
        .await
        .unwrap();
    assert!(listed.protocol.ok);
    let items = listed.data["lessons"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["hit_count"].as_i64(), Some(1));

    // 6) Retire lesson -> no longer recalled
    let retired = env
        .tools
        .execute(
            "lesson_review",
            json!({ "id": lesson_id, "decision": "retire" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(retired.protocol.ok);
    let after_retire = env
        .db
        .recall_approved_episodic_lessons(None, "an0-server 启动出现权限拒绝", 3)
        .await
        .unwrap();
    assert!(after_retire.is_empty());
}
