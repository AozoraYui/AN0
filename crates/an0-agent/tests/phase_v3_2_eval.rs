//! Phase V3-2 Cross-Crate End-to-End Integration & Acceptance Suite.
//!
//! Verifies:
//! 1. Policy & approval gates for `code_intel`, `workspace_undo`, and `apply_patch` (`dry_run`).
//! 2. `NativeAgentEngine` turn performing `workspace_read` -> `apply_patch` (Unified Diff) ->
//!    `workspace_verify` populates `NativeAgentRunOutput.workspace_changes` (with `diff_preview`)
//!    and `checkpoint_turn_id`, and a subsequent turn invoking `workspace_undo({ turn_id })`
//!    cleanly restores the file on disk.
//! 3. `ServerFrame::ChatDone` optional `workspace_changes` / `deliverables` / `checkpoint_turn_id`
//!    preserves 100% wire compatibility for legacy `AN0-APP v0.9.x` clients when `None` and
//!    round-trips cleanly when `Some`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use an0_agent::{
    ApprovalDecision, ApprovalEvaluation, ApprovalMode, ApprovalRequester, NativeAgentEngine,
    NativeAgentRunInput, PolicyProfile, evaluate_tool_approval,
};
use an0_config::{ConfigStore, ModelGroup, RuntimePaths};
use an0_llm::{
    ChatTurn, LlmBackend, LlmError, LlmRequestOptions, LlmResponse, ModelPoolView,
    ModelTestOutcome, ModelTestTarget, QuickIntentOptions, ToolCallBlock,
};
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_protocol::{DeliverableSummary, ServerFrame, WorkspaceChangeSummary};
use an0_storage::An0Db;
use an0_tools::{
    ActiveGoalState, ActiveWorktreeState, ChannelMask, DeliverablesTracker, JobRegistry,
    LspManager, ObservedStateGate, SkillCatalog, TodoState, ToolContext, TurnCheckpointStore,
    build_core_tool_registry,
};
use async_trait::async_trait;
use dashmap::DashMap;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

type ScriptHandler =
    Box<dyn Fn(usize, &[ChatTurn], &LlmRequestOptions) -> Result<LlmResponse, LlmError> + Send + Sync>;

struct ScriptedLlm {
    calls: AtomicUsize,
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
            handler: Box::new(f),
        })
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
        _request_type: Option<an0_llm::LlmRequestType>,
        _prompt: Option<&str>,
        _timeout_ms: Option<u64>,
        _cancel: CancellationToken,
        _persist_now: bool,
    ) -> ModelTestOutcome {
        unreachable!()
    }
}

struct RecordingApprover {
    requested_tools: Mutex<Vec<String>>,
    decision: ApprovalDecision,
}

#[async_trait]
impl ApprovalRequester for RecordingApprover {
    async fn request_approval(
        &self,
        tool: &str,
        _args: &Value,
        _eval: &ApprovalEvaluation,
        _round: usize,
        _call_index: usize,
    ) -> ApprovalDecision {
        self.requested_tools.lock().unwrap().push(tool.to_string());
        self.decision.clone()
    }
}

fn make_admin_ctx(
    dir: &TempDir,
    llm: Arc<dyn LlmBackend>,
    checkpoint_store: Arc<TurnCheckpointStore>,
    request_id: &str,
) -> ToolContext {
    let root = dir.path().to_path_buf();
    let mut paths = RuntimePaths::from_root(root.clone());
    paths.config_template_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    let cfg = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let db = Arc::new(An0Db::open(paths.data_dir.join("database/an0.db")).unwrap());
    let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    ToolContext {
        paths,
        config: cfg,
        db,
        event_bus: None,
        llm,
        vector: None,
        web_fetcher: Arc::new(WebFetchClient::new(browser)),
        web_search: Arc::new(WebSearchClient::new()),
        image_deliverer: None,
        last_resolved_paths: Arc::new(DashMap::new()),
        platform: "mobile_client".into(),
        channel_mask: ChannelMask::MOBILE,
        user_id: "admin-1".into(),
        group_id: None,
        is_master: true,
        mobile_admin: true,
        content_safety_admin: true,
        enforce_tool_scope: false,
        authorized_tool_names: HashSet::new(),
        authorized_master_tool_names: HashSet::new(),
        user_message: "edit and undo".into(),
        original_user_message: "edit and undo".into(),
        request_id: request_id.into(),
        stage: "mobile_chat_native".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: false,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: vec![root],
        allowed_read_only_roots: Vec::new(),
        observed_state: Arc::new(ObservedStateGate::new()),
        spill_store: None,
        todo_state: TodoState::new(),
        todo_step_counter: Arc::new(AtomicUsize::new(0)),
        job_registry: Arc::new(JobRegistry::default()),
        sandbox_mode_override: None,
        deliverables: DeliverablesTracker::new(),
        active_worktree: ActiveWorktreeState::new(),
        active_goal: ActiveGoalState::new(),
        checkpoint_store: Some(checkpoint_store),
        lsp_manager: Some(Arc::new(LspManager::default())),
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
    }
}

#[test]
fn approval_policy_and_visibility_for_code_intel_workspace_undo_and_dry_run_patch() {
    let reg = build_core_tool_registry();
    let dir = TempDir::new().unwrap();
    let ckpt = Arc::new(TurnCheckpointStore::from_data_dir(dir.path()));
    let llm = ScriptedLlm::new(|_, _, _| Ok(LlmResponse::default()));

    // Admin sees both `code_intel` and `workspace_undo`; non-admin sees neither.
    let admin_ctx = make_admin_ctx(&dir, llm.clone(), ckpt.clone(), "t-vis");
    let cfg = admin_ctx.config.get();
    let admin_tools = PolicyProfile::AdminDirect.visible_tools(&reg, &cfg, &admin_ctx, false);
    assert!(admin_tools.iter().any(|t| t == "code_intel"));
    assert!(admin_tools.iter().any(|t| t == "workspace_undo"));

    let mut user_ctx = make_admin_ctx(&dir, llm, ckpt, "t-vis-u");
    user_ctx.is_master = false;
    user_ctx.mobile_admin = false;
    let user_tools = PolicyProfile::StrictChannel.visible_tools(&reg, &cfg, &user_ctx, false);
    assert!(!user_tools.iter().any(|t| t == "code_intel"));
    assert!(!user_tools.iter().any(|t| t == "workspace_undo"));

    let empty_origins: Vec<String> = Vec::new();
    let empty_approved: HashSet<String> = HashSet::new();

    // Approval rules in `ask` mode:
    let ev_ci = evaluate_tool_approval(
        "code_intel",
        &json!({ "action": "diagnostics", "path": "src/lib.rs" }),
        ApprovalMode::Ask,
        "check diagnostics",
        &empty_origins,
        &empty_approved,
        &admin_ctx.paths,
    );
    assert!(!ev_ci.needs_approval, "read-only code_intel must not require approval");

    let ev_undo_list = evaluate_tool_approval(
        "workspace_undo",
        &json!({ "list_only": true }),
        ApprovalMode::Ask,
        "list checkpoints",
        &empty_origins,
        &empty_approved,
        &admin_ctx.paths,
    );
    assert!(!ev_undo_list.needs_approval);

    let ev_undo_dry = evaluate_tool_approval(
        "workspace_undo",
        &json!({ "dry_run": true }),
        ApprovalMode::Ask,
        "dry run undo",
        &empty_origins,
        &empty_approved,
        &admin_ctx.paths,
    );
    assert!(!ev_undo_dry.needs_approval);

    let ev_undo_real = evaluate_tool_approval(
        "workspace_undo",
        &json!({ "turn_id": "turn-42" }),
        ApprovalMode::Ask,
        "undo last edit",
        &empty_origins,
        &empty_approved,
        &admin_ctx.paths,
    );
    assert!(ev_undo_real.needs_approval, "real workspace_undo must require approval in ask mode");

    let ev_patch_dry = evaluate_tool_approval(
        "apply_patch",
        &json!({ "patch": "--- a/a.rs\n+++ b/a.rs\n", "dry_run": true }),
        ApprovalMode::Ask,
        "preview patch",
        &empty_origins,
        &empty_approved,
        &admin_ctx.paths,
    );
    assert!(!ev_patch_dry.needs_approval, "apply_patch dry_run is read-only");

    // In `auto` mode: real workspace_undo requires approval, while dry_run / list_only / code_intel do not.
    let ev_auto_undo = evaluate_tool_approval(
        "workspace_undo",
        &json!({}),
        ApprovalMode::Auto,
        "undo last edit",
        &empty_origins,
        &empty_approved,
        &admin_ctx.paths,
    );
    assert!(ev_auto_undo.needs_approval, "real workspace_undo must require approval in auto mode");
    let ev_auto_patch_dry = evaluate_tool_approval(
        "apply_patch",
        &json!({ "patch": "--- a/a.rs\n+++ b/a.rs\n", "dry_run": true }),
        ApprovalMode::Auto,
        "preview patch",
        &empty_origins,
        &empty_approved,
        &admin_ctx.paths,
    );
    assert!(!ev_auto_patch_dry.needs_approval, "apply_patch dry_run must not require approval in auto mode");
}

#[tokio::test]
async fn native_engine_turn_records_diff_preview_checkpoint_and_next_turn_undoes_it() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("app.txt");
    fs::write(&target, "alpha\nbeta\ngamma\n").unwrap();

    let reg = Arc::new(build_core_tool_registry());
    let skills = Arc::new(SkillCatalog::new(dir.path().join("skills")));
    let engine = NativeAgentEngine::new(reg, skills);
    let ckpt = Arc::new(TurnCheckpointStore::from_data_dir(&dir.path().join("data")));

    // --- Turn 1: workspace_read -> apply_patch (Unified Diff) -> workspace_verify -> wrap-up ---
    let target_s = target.to_string_lossy().to_string();
    let llm_t1 = ScriptedLlm::new(move |step, _msgs, _opts| {
        if step == 0 {
            Ok(LlmResponse {
                tool_calls: vec![ToolCallBlock {
                    id: "tc_read".into(),
                    name: "workspace_read".into(),
                    arguments_json: json!({ "path": target_s }).to_string(),
                    provider_extra: None,
                }],
                ..Default::default()
            })
        } else if step == 1 {
            let patch = "--- a/app.txt\n+++ b/app.txt\n@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA_V2\n gamma\n";
            Ok(LlmResponse {
                tool_calls: vec![ToolCallBlock {
                    id: "tc_patch".into(),
                    name: "apply_patch".into(),
                    arguments_json: json!({ "patch": patch }).to_string(),
                    provider_extra: None,
                }],
                ..Default::default()
            })
        } else if step == 2 {
            Ok(LlmResponse {
                tool_calls: vec![ToolCallBlock {
                    id: "tc_verify".into(),
                    name: "workspace_verify".into(),
                    arguments_json: json!({ "path": target_s }).to_string(),
                    provider_extra: None,
                }],
                ..Default::default()
            })
        } else {
            Ok(LlmResponse {
                data: "已完成 app.txt 的更新并验证通过。".into(),
                finish_reason: Some("stop".into()),
                ..Default::default()
            })
        }
    });

    let ctx_t1 = make_admin_ctx(&dir, llm_t1, Arc::clone(&ckpt), "turn-edit-1");
    let out1 = engine
        .run(NativeAgentRunInput {
            initial_turns: vec![ChatTurn::user("把 beta 改成 BETA_V2")],
            user_prompt: "把 beta 改成 BETA_V2".into(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            max_tokens: 1024,
            approval_mode: ApprovalMode::FullAccess,
            interactive_approval: false,
            tool_context: ctx_t1,
            approver: None,
            progress: None,
            timeout_budget: None,
            stream_delta: None,
            policy_override: Some(PolicyProfile::AdminDirect),
            context_budget_hook: None,
            max_rounds_override: Some(6),
            goal_manager: None,
            stage: "test_t1".into(),
            suppress_error_details: false,
        })
        .await
        .unwrap();

    assert_eq!(fs::read_to_string(&target).unwrap(), "alpha\nBETA_V2\ngamma\n");
    assert_eq!(out1.workspace_changes.len(), 1);
    assert_eq!(out1.workspace_changes[0].kind, "modified");
    let diff = out1.workspace_changes[0].diff_preview.as_deref().unwrap_or("");
    assert!(diff.contains("-beta") && diff.contains("+BETA_V2"), "unexpected diff: {diff}");
    let turn_id = out1
        .checkpoint_turn_id
        .clone()
        .expect("checkpoint_turn_id must be populated");
    assert_eq!(turn_id, "turn-edit-1");

    // --- Turn 2: interactive approval + workspace_undo({ turn_id }) ---
    let approver = Arc::new(RecordingApprover {
        requested_tools: Mutex::new(Vec::new()),
        decision: ApprovalDecision {
            approved: true,
            decision: "approved".into(),
            approval_id: Some("appr-undo-1".into()),
            wait_ms: Some(12),
            error: None,
        },
    });
    let tid_for_llm = turn_id.clone();
    let llm_t2 = ScriptedLlm::new(move |step, _msgs, _opts| {
        if step == 0 {
            Ok(LlmResponse {
                tool_calls: vec![ToolCallBlock {
                    id: "tc_undo".into(),
                    name: "workspace_undo".into(),
                    arguments_json: json!({ "turn_id": tid_for_llm }).to_string(),
                    provider_extra: None,
                }],
                ..Default::default()
            })
        } else {
            Ok(LlmResponse {
                data: "已撤销上一轮修改。".into(),
                finish_reason: Some("stop".into()),
                ..Default::default()
            })
        }
    });

    let ctx_t2 = make_admin_ctx(&dir, llm_t2, Arc::clone(&ckpt), "turn-undo-2");
    let out2 = engine
        .run(NativeAgentRunInput {
            initial_turns: vec![ChatTurn::user("撤销刚才的修改")],
            user_prompt: "撤销刚才的修改".into(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            max_tokens: 1024,
            approval_mode: ApprovalMode::Ask,
            interactive_approval: true,
            tool_context: ctx_t2,
            approver: Some(approver.clone()),
            progress: None,
            timeout_budget: None,
            stream_delta: None,
            policy_override: Some(PolicyProfile::AdminDirect),
            context_budget_hook: None,
            max_rounds_override: Some(4),
            goal_manager: None,
            stage: "test_t2".into(),
            suppress_error_details: false,
        })
        .await
        .unwrap();

    assert!(out2.final_text.contains("已撤销"));
    assert_eq!(
        approver.requested_tools.lock().unwrap().as_slice(),
        &["workspace_undo"]
    );
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "alpha\nbeta\ngamma\n",
        "workspace_undo must restore original file content"
    );
    assert!(!ckpt.has_active_turn("mobile_client:admin-1", "turn-edit-1"));
}

#[test]
fn chat_done_optional_v3_2_fields_omit_when_none_and_roundtrip_when_some() {
    let legacy_frame = ServerFrame::ChatDone {
        request_id: "req-legacy".into(),
        text: "hi".into(),
        format: "markdown".into(),
        saved: true,
        draw_only: None,
        draw_preset: None,
        date: "2027-01-03".into(),
        created_at_ms: 1_798_900_000_000,
        truncated: None,
        user_images: None,
        assistant_images: None,
        process_steps: None,
        model_id: None,
        elapsed_ms: 120,
        usage: None,
        workspace_changes: None,
        deliverables: None,
        checkpoint_turn_id: None,
    };
    let legacy_json = serde_json::to_value(&legacy_frame).unwrap();
    let obj = legacy_json.as_object().unwrap();
    assert!(!obj.contains_key("workspace_changes"));
    assert!(!obj.contains_key("deliverables"));
    assert!(!obj.contains_key("checkpoint_turn_id"));

    let rich_frame = ServerFrame::ChatDone {
        request_id: "req-rich".into(),
        text: "done".into(),
        format: "markdown".into(),
        saved: true,
        draw_only: None,
        draw_preset: None,
        date: "2027-01-03".into(),
        created_at_ms: 1_798_900_000_000,
        truncated: None,
        user_images: None,
        assistant_images: None,
        process_steps: None,
        model_id: None,
        elapsed_ms: 350,
        usage: None,
        workspace_changes: Some(vec![WorkspaceChangeSummary {
            path: "src/lib.rs".into(),
            kind: "modified".into(),
            added_lines: 3,
            deleted_lines: 1,
            tool: "apply_patch".into(),
            diff_preview: Some("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-a\n+b\n".into()),
        }]),
        deliverables: Some(vec![DeliverableSummary {
            path: "report.md".into(),
            title: "Report".into(),
            description: "Summary".into(),
            size_bytes: 128,
        }]),
        checkpoint_turn_id: Some("turn-edit-1".into()),
    };
    let encoded = serde_json::to_string(&rich_frame).unwrap();
    let decoded: ServerFrame = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, rich_frame);
}
