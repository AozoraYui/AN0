#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::sync::{Arc, Mutex};

use an0_agent::*;
use an0_config::{ConfigStore, ModelGroup, RuntimePaths};
use an0_llm::{
    ChatTurn, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse, ModelPoolView,
    ModelTestOutcome, ModelTestTarget, QuickIntentOptions,
};
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_protocol::ProcessStep;
use an0_storage::{An0Db, HistoryTurnInput};
use an0_tools::{
    ChannelMask, MOBILE_ADMIN_DELEGATED_TOOLS, SkillCatalog, ToolContext, build_core_tool_registry,
};
use an0_vector::{DeterministicHashEmbedder, VectorMemoryEngine, VectorStore};
use async_trait::async_trait;
use dashmap::DashMap;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct StageLlm {
    by_stage: Mutex<BTreeMap<String, VecDeque<String>>>,
    fallback: String,
}

impl StageLlm {
    fn new(routes: Vec<(&str, &str)>, fallback: &str) -> Self {
        let mut map: BTreeMap<String, VecDeque<String>> = BTreeMap::new();
        for (stage, resp) in routes {
            map.entry(stage.to_string())
                .or_default()
                .push_back(resp.to_string());
        }
        Self {
            by_stage: Mutex::new(map),
            fallback: fallback.to_string(),
        }
    }
}

#[async_trait]
impl LlmBackend for StageLlm {
    async fn make_request(
        &self,
        _turns: &[ChatTurn],
        opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        let next = self
            .by_stage
            .lock()
            .unwrap()
            .get_mut(&opts.stage)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| self.fallback.clone());
        Ok(LlmResponse {
            data: next,
            model_id: "scripted".into(),
            provider_id: "mock".into(),
            finish_reason: Some("stop".into()),
            usage: None,
            elapsed_ms: 1,
            ..Default::default()
        })
    }

    async fn quick_intent_request(
        &self,
        _turns: &[ChatTurn],
        opts: &QuickIntentOptions,
        _validator: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
    ) -> Result<Option<LlmResponse>, LlmError> {
        let next = self
            .by_stage
            .lock()
            .unwrap()
            .get_mut(&opts.stage)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| self.fallback.clone());
        Ok(Some(LlmResponse {
            data: next,
            model_id: "scripted".into(),
            provider_id: "mock".into(),
            finish_reason: Some("stop".into()),
            usage: None,
            elapsed_ms: 1,
            ..Default::default()
        }))
    }

    fn has_intent_models(&self) -> bool {
        true
    }
    fn has_multimodal_intent_model(&self) -> bool {
        true
    }
    fn model_pool_view(&self) -> ModelPoolView {
        ModelPoolView {
            default_group: ModelGroup::Flash,
            available_chat: vec![ModelGroup::Flash],
            available_draw: vec![ModelGroup::Flash],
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
        _reference: &str,
        _request_type: Option<LlmRequestType>,
        _prompt: Option<&str>,
        _timeout_ms: Option<u64>,
        _cancel: CancellationToken,
        _persist_now: bool,
    ) -> ModelTestOutcome {
        unreachable!()
    }
}

struct AutoApprover {
    approve: bool,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl ApprovalRequester for AutoApprover {
    async fn request_approval(
        &self,
        tool_name: &str,
        _args: &Value,
        _eval: &ApprovalEvaluation,
        _round: usize,
        _call_index: usize,
    ) -> ApprovalDecision {
        self.seen.lock().unwrap().push(tool_name.to_string());
        ApprovalDecision {
            approved: self.approve,
            decision: if self.approve { "approve" } else { "reject" }.into(),
            approval_id: Some("appr-1".into()),
            wait_ms: Some(1),
            error: (!self.approve).then(|| "管理员已拒绝执行该操作。".into()),
        }
    }
}

struct StepCollector(Mutex<Vec<ProcessStep>>);
impl AgentProgressSink for StepCollector {
    fn emit(&self, step: ProcessStep) {
        self.0.lock().unwrap().push(step);
    }
}

struct LowBudgetReader;
impl TimeoutBudgetReader for LowBudgetReader {
    fn total_budget_ms(&self) -> u64 {
        600_000
    }
    fn remaining_ms(&self) -> Option<u64> {
        Some(60_000) // <= 120s reserve -> triggers notice_time_wrap!
    }
}

fn make_env(llm: Arc<dyn LlmBackend>) -> (TempDir, ToolContext, Arc<VectorMemoryEngine>) {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("config_template")).unwrap();
    fs::create_dir_all(root.join("config")).unwrap();
    fs::create_dir_all(root.join("data/database")).unwrap();

    let models_yaml = r#"
providers:
  - id: mock
    name: Mock
    base_url: http://127.0.0.1:9999/v1
    api_key: test-key
models:
  - id: m1
    provider: mock
    alias: m1
model_groups:
  flash:
    chat_models: [m1]
    draw_models: []
---
enable_web_search: true
enable_web_fetch: true
enable_shell_exec: true
enable_shell_session: true
enable_ai_draw: true
vector_memory:
  enabled: true
agent_loop_max_rounds: 6
agent_max_tool_calls: 16
"#;
    fs::write(root.join("config/models_config.yaml"), models_yaml).unwrap();
    for tpl in [
        "access_control.yaml",
        "ai_name.yaml",
        "ai_prompt.yaml",
        "draw_presets.yaml",
        "mobile_ws.yaml",
        "trusted_groups.yaml",
    ] {
        fs::write(root.join("config_template").join(tpl), "").unwrap();
    }
    fs::write(root.join("config_template/disabled_models.json"), "[]").unwrap();
    fs::write(root.join("config_template/model_status.json"), "{}").unwrap();
    fs::write(root.join("config_template/models_config.yaml"), models_yaml).unwrap();

    let paths = RuntimePaths::from_root(root);
    let config = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let db = Arc::new(An0Db::open(paths.an0_db_file()).unwrap());
    let vstore = Arc::new(VectorStore::open(paths.vectors_db_file()).unwrap());
    let vector = Arc::new(VectorMemoryEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        vstore,
        Some(Arc::new(DeterministicHashEmbedder::new("test-hash", 64))),
    ));
    let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    let web_fetcher = Arc::new(WebFetchClient::new(browser));
    let web_search = Arc::new(WebSearchClient::new());

    let ctx = ToolContext {
        paths: paths.clone(),
        config,
        db,
        event_bus: None,
        llm,
        vector: Some(Arc::clone(&vector)),
        web_fetcher,
        web_search,
        image_deliverer: None,
        last_resolved_paths: Arc::new(DashMap::new()),
        platform: "mobile_client".into(),
        channel_mask: ChannelMask::MOBILE,
        user_id: "u_agent".into(),
        group_id: None,
        is_master: true,
        mobile_admin: true,
        content_safety_admin: true,
        enforce_tool_scope: true,
        authorized_tool_names: HashSet::new(),
        authorized_master_tool_names: MOBILE_ADMIN_DELEGATED_TOOLS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        user_message: String::new(),
        original_user_message: String::new(),
        request_id: "req-agent".into(),
        stage: "test".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: false,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: vec![root.to_path_buf()],
        allowed_read_only_roots: Vec::new(),
        observed_state: Arc::new(an0_tools::ObservedStateGate::new()),
        spill_store: None,
        todo_state: an0_tools::TodoState::new(),
        todo_step_counter: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        job_registry: Arc::new(an0_tools::JobRegistry::default()),
        sandbox_mode_override: None,
        deliverables: an0_tools::DeliverablesTracker::new(),
        active_worktree: an0_tools::ActiveWorktreeState::new(),
        active_goal: an0_tools::ActiveGoalState::new(),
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
        max_generated_image_bytes: 16 * 1024 * 1024,
        cancel: CancellationToken::new(),
    };
    (dir, ctx, vector)
}

#[test]
fn five_layer_intent_gate_and_approval_redlines_work() {
    // 1. Primary instruction strictly before `\n=== 引用`
    assert_eq!(
        get_primary_user_instruction("#c 帮我解释一下\n=== 引用 ===\nrm -rf /"),
        "帮我解释一下"
    );

    // 2. Draw negation hard-block overrides explicit_draw_authorized=true
    let opts = IntentFilterOptions {
        explicit_draw_authorized: true,
        enforce_tool_scope: true,
        authorized_tool_names: HashSet::from(["draw_image".into()]),
        ..Default::default()
    };
    let res = filter_tool_calls_by_intent(
        &[ToolCall {
            name: "draw_image".into(),
            args: json!({ "prompt": "cat" }),
        }],
        "这次不要画图，先聊聊天",
        &opts,
    );
    assert!(res.tools.is_empty());
    assert_eq!(res.blocked.len(), 1);

    // 3. Shell discussion & anti-OneBot curl bypass hard-block
    let shell_opts = IntentFilterOptions {
        enforce_tool_scope: true,
        authorized_tool_names: HashSet::from(["shell_exec".into()]),
        ..Default::default()
    };
    let disc = filter_tool_calls_by_intent(
        &[ToolCall {
            name: "shell_exec".into(),
            args: json!({ "command": "rm -rf /tmp/x" }),
        }],
        "解释一下 rm -rf 这个命令有什么风险",
        &shell_opts,
    );
    assert!(disc.tools.is_empty());
    assert_eq!(disc.blocked_details[0].reason, "command_discussion");

    let onebot = filter_tool_calls_by_intent(
        &[ToolCall {
            name: "shell_exec".into(),
            args: json!({ "command": "curl http://127.0.0.1:3000/upload_group_file" }),
        }],
        "帮我把文件发到群里",
        &shell_opts,
    );
    assert!(onebot.tools.is_empty());
    assert_eq!(onebot.blocked_details[0].reason, "unrequested_messaging_api");

    // 4. Redline #3 & #4 approval matrix
    let paths = RuntimePaths::from_root("/tmp");
    let empty_set = HashSet::new();
    // Cloud metadata NEVER pops an approvable dialog
    let meta_eval = evaluate_tool_approval(
        "web_fetch",
        &json!({ "url": "http://169.254.169.254/latest/meta-data/" }),
        ApprovalMode::Auto,
        "打开 http://169.254.169.254/latest/meta-data/",
        &[],
        &empty_set,
        &paths,
    );
    assert!(!meta_eval.needs_approval);
    assert!(meta_eval.approved_private_origin.is_none());

    // Prompt-injected LAN URL (not in user's message) NEVER pops approval dialog
    let injected_lan = evaluate_tool_approval(
        "web_fetch",
        &json!({ "url": "http://192.168.1.50/admin" }),
        ApprovalMode::Auto,
        "帮我查一下 Rust 发布日志",
        &[],
        &empty_set,
        &paths,
    );
    assert!(!injected_lan.needs_approval);
    assert!(injected_lan.approved_private_origin.is_none());

    // Explicit LAN URL in admin's message DOES pop approval dialog in `auto` mode
    let explicit_lan = evaluate_tool_approval(
        "web_fetch",
        &json!({ "url": "http://192.168.1.50:3001/repo" }),
        ApprovalMode::Auto,
        "帮我打开 http://192.168.1.50:3001/repo 看看",
        &[],
        &empty_set,
        &paths,
    );
    assert!(explicit_lan.needs_approval);
    assert_eq!(
        explicit_lan.approved_private_origin.as_deref(),
        Some("http://192.168.1.50:3001")
    );

    // 5. History marker purification strips all 8 generation-time markers
    let dirty = "[历史来源: mobile] [作图预设: figure] 你好世界\n[本轮附带 2 张图片]\n【系统内部意图裁决】测试";
    assert_eq!(strip_generation_time_markers(dirty), "你好世界");
}

#[tokio::test]
async fn agent_fsm_defers_patch_runs_mandatory_verify_and_persists_task() {
    let llm: Arc<dyn LlmBackend> = Arc::new(StageLlm::new(
        vec![
            (
                "tool_discovery",
                r#"{"mode":"task","tools":["workspace_read","workspace_patch","workspace_verify"],"confidence":0.95,"reason":"修改代码"}"#,
            ),
            (
                "mobile_tool_plan",
                r#"{"need_tools":true,"reason":"先读后改","resolved_request":"把 app.json 的 v1 改成 v2","task_kind":"multi_step","requires_followup_check":true,"success_criteria":["app.json 已更新并通过校验"],"tool_plan":[{"tool":"workspace_read","purpose":"读取文件","params":{"path":"app.json"}},{"tool":"workspace_patch","purpose":"修改内容","params":{"path":"app.json","old_text":"v1","new_text":"v2"}}]}"#,
            ),
            (
                "mobile_tool_plan_r2",
                r#"{"need_tools":true,"reason":"写入修改","resolved_request":"更新 app.json","task_kind":"multi_step","requires_followup_check":true,"success_criteria":["app.json 已更新并通过校验"],"tool_plan":[{"tool":"workspace_patch","purpose":"替换 v1 为 v2","params":{"path":"app.json","old_text":"v1","new_text":"v2"}}]}"#,
            ),
            (
                "agent_verifier_r1",
                r#"{"verdict":"passed","completion_status":"ready","summary":"已读取","last_observation":"内容是 v1","satisfied_criteria":["已读"],"unsatisfied_criteria":["尚未写入 v2"],"contradictions":[],"next_hint":"执行 workspace_patch"}"#,
            ),
        ],
        r#"{"need_tools":false,"tool_plan":[]}"#,
    ));

    // Also directly verify adversarial downgrade (`unsatisfied_criteria` / `contradictions` -> `continue`)
    let fake_obs = vec![RoundObservation {
        round: 1,
        tool: "system_info".into(),
        args: json!({}),
        status: "ok".into(),
        data: json!({ "ok": true }),
        protocol: an0_tools::normalize_tool_result("system_info", &json!({ "ok": true }), 1, 1),
        text: "host=an0".into(),
    }];
    let adv_ver = verify_agent_round(
        llm.as_ref(),
        ModelGroup::Flash,
        "检查并修改",
        "",
        1,
        &fake_obs,
        &json!({ "task_kind": "multi_step", "success_criteria": ["尚未写入 v2"] }),
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        adv_ver.completion_status, "continue",
        "adversarial verifier MUST downgrade ready -> continue when unsatisfied_criteria is non-empty"
    );

    let (dir, ctx, _vec) = make_env(llm);
    fs::write(dir.path().join("app.json"), "{\n  \"version\": \"v1\"\n}\n").unwrap();

    let reg = Arc::new(build_core_tool_registry());
    let skills = Arc::new(SkillCatalog::new(dir.path().join("skills")));
    let engine = AgentEngine::new(reg, skills);
    let approver = Arc::new(AutoApprover {
        approve: true,
        seen: Mutex::new(Vec::new()),
    });
    let steps = Arc::new(StepCollector(Mutex::new(Vec::new())));

    let out = engine
        .run(AgentRunInput {
            text: "帮我把 app.json 里的 v1 修改成 v2".into(),
            history_summary: String::new(),
            memory_summary: String::new(),
            user_profile_text: String::new(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            approval_mode: ApprovalMode::Auto,
            interactive_approval: true,
            tool_context: ctx.clone(),
            approver: Some(approver.clone()),
            progress: Some(steps.clone()),
            timeout_budget: None,
        })
        .await
        .unwrap();

    // Verify file was patched, interactive approval was requested for workspace_patch, and auto workspace_verify ran!
    assert!(fs::read_to_string(dir.path().join("app.json")).unwrap().contains("v2"));
    assert_eq!(approver.seen.lock().unwrap().as_slice(), &["workspace_patch"]);
    assert!(
        out.outcomes
            .iter()
            .any(|o| o.name == "workspace_verify" && o.status == "succeeded"),
        "mandatory workspace_verify must auto-run after workspace_patch: {:?}",
        out.outcomes
    );
    assert_eq!(out.final_status, "completed");
    assert!(!out.pending_mandatory_verification);
    assert!(out.state_history.iter().any(|s| s == "executing_r3"));
}

#[tokio::test]
async fn agent_fsm_wraps_up_on_120s_time_budget_and_summarizer_chunks_128_turns() {
    let llm: Arc<dyn LlmBackend> = Arc::new(StageLlm::new(
        vec![
            (
                "tool_discovery",
                r#"{"mode":"task","tools":["system_info","shell_exec"],"confidence":0.95,"reason":"查系统"}"#,
            ),
            (
                "mobile_tool_plan",
                r#"{"need_tools":true,"reason":"查系统","resolved_request":"检查服务器状态","task_kind":"multi_step","requires_followup_check":true,"success_criteria":["读取系统与日志"],"tool_plan":[{"tool":"system_info","purpose":"查系统状态","params":{}}]}"#,
            ),
            (
                "agent_verifier_r1",
                r#"{"verdict":"incomplete","completion_status":"continue","summary":"已查系统","last_observation":"已获取系统信息","satisfied_criteria":[],"unsatisfied_criteria":["未查日志"],"contradictions":[],"next_hint":"继续查日志"}"#,
            ),
        ],
        "分段总结与档案合并内容：用户由依偏好 Rust 后端架构。",
    ));
    let (dir, ctx, vec_eng) = make_env(Arc::clone(&llm));
    let reg = Arc::new(build_core_tool_registry());
    let skills = Arc::new(SkillCatalog::new(dir.path().join("skills")));
    let engine = AgentEngine::new(reg, skills);
    let steps = Arc::new(StepCollector(Mutex::new(Vec::new())));

    let out = engine
        .run(AgentRunInput {
            text: "查一下服务器状态".into(),
            history_summary: String::new(),
            memory_summary: String::new(),
            user_profile_text: String::new(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            approval_mode: ApprovalMode::Auto,
            interactive_approval: false,
            tool_context: ctx.clone(),
            approver: None,
            progress: Some(steps.clone()),
            timeout_budget: Some(Arc::new(LowBudgetReader)),
        })
        .await
        .unwrap();

    assert!(
        out.state_history
            .iter()
            .any(|s| s == "wrapping_up:time_budget"),
        "expected time_budget wrap-up, got {:?}",
        out.state_history
    );
    assert!(
        steps
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.id.starts_with("notice_time_wrap_")),
        "expected notice_time_wrap process step"
    );

    // Seed 135 turns (> 128 chunk size) and verify both incremental summary & chunked full checkpoint!
    let mut bulk = Vec::new();
    for i in 0..135 {
        bulk.push(HistoryTurnInput {
            role: if i % 2 == 0 { "user" } else { "model" }.into(),
            parts: json!([{ "text": format!("第 {i} 轮对话：探讨 Rust 架构重构细节") }]),
            meta: json!({ "user_id": "u_sum", "nickname": "由依" }),
            date_str: Some("2027-01-01".into()),
            created_at: None,
        });
    }
    for chunk in bulk.chunks(30) {
        ctx.db
            .append_conversation_turns("u_sum", chunk.to_vec())
            .await
            .unwrap();
    }

    let inc_ok = create_incremental_checkpoint(
        &ctx.db,
        llm.as_ref(),
        Some(vec_eng.as_ref()),
        &ctx.config,
        "u_sum",
        "2027-01-01",
        ModelGroup::Flash,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(inc_ok);
    assert!(ctx.db.get_latest_summary_cache("u_sum").await.unwrap().is_some());

    let full_ok = create_full_checkpoint(
        &ctx.db,
        llm.as_ref(),
        Some(vec_eng.as_ref()),
        &ctx.config,
        "u_sum",
        "2027-01-01",
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(full_ok);
    let cp = ctx
        .db
        .get_latest_checkpoint("u_sum", Some("full"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cp.0, "2027-01-01");
    assert!(!cp.1.is_empty());
    assert!(ctx.db.get_user_profile("u_sum").await.unwrap().is_some());
}

#[test]
fn stage_a_12k_truncation_blindness_is_fixed_for_latest_round_and_tail_errors() {
    // Reproduce the legacy 12K head-truncation blindness bug:
    // Round 1 produced 15K chars of logs, Round 2 produced an error at the very tail of 10K chars.
    // Under the old `truncate_chars(accumulated_obs, 12_000)`, Round 2 was 100% invisible!
    let r1_text = format!("ROUND1_HEADER\n{}\nROUND1_END", "a".repeat(15_000));
    let r2_text = format!(
        "ROUND2_BUILD_LOG\n{}\nerror[E0425]: cannot find value `missing_sym` in this scope",
        "b".repeat(10_000)
    );
    let history = vec![
        RoundObservation {
            round: 1,
            tool: "workspace_read".into(),
            args: json!({ "path": "src/main.rs" }),
            status: "ok".into(),
            data: json!({ "ok": true }),
            protocol: an0_tools::normalize_tool_result(
                "workspace_read",
                &json!({ "ok": true, "summary": "已读取 src/main.rs 第 1-160 行" }),
                10,
                1,
            ),
            text: r1_text,
        },
        RoundObservation {
            round: 2,
            tool: "shell_exec".into(),
            args: json!({ "command": "cargo check" }),
            status: "tool_failed".into(),
            data: json!({ "ok": false }),
            protocol: an0_tools::normalize_tool_result(
                "shell_exec",
                &json!({ "ok": false, "error": "cargo check failed" }),
                25,
                1,
            ),
            text: r2_text,
        },
    ];

    let view = an0_agent::format_observations_for_planner(&history, 3, 12_000);
    assert!(view.chars().count() <= 12_500);
    // Round 2 head AND tail compiler error MUST both survive for Round 3 planner!
    assert!(view.contains("ROUND2_BUILD_LOG"));
    assert!(view.contains("error[E0425]: cannot find value `missing_sym`"));
    // Round 1 compact summary must also survive
    assert!(view.contains("已读取 src/main.rs"));
}
