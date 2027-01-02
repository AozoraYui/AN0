#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_agent::{
    AgentProgressSink, ApprovalDecision, ApprovalEvaluation, ApprovalMode, ApprovalRequester,
    CacheSafeContextInput, NativeAgentEngine, NativeAgentRunInput, PolicyProfile,
    RuntimeContextTracker, TimeoutBudgetReader,
};
use an0_config::{ConfigStore, ModelGroup, RuntimePaths};
use an0_llm::{
    ChatTurn, ContentPart, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse,
    ModelPoolView, ModelTestOutcome, ModelTestTarget, QuickIntentOptions, StreamDeltaSink,
    ToolCallBlock,
};
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_protocol::ProcessStep;
use an0_storage::An0Db;
use an0_tools::{ChannelMask, SkillCatalog, ToolContext, build_core_tool_registry};
use async_trait::async_trait;
use dashmap::DashMap;
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Deserialize)]
struct ReplayFixture {
    name: String,
    #[serde(default)]
    #[allow(dead_code)]
    description: String,
    user_prompt: String,
    #[serde(default = "default_true")]
    is_admin: bool,
    #[serde(default = "default_platform")]
    platform: String,
    #[serde(default = "default_approval_mode")]
    approval_mode: String,
    #[serde(default)]
    approval_decision: Option<String>,
    #[serde(default)]
    approval_wait_ms: Option<u64>,
    #[serde(default)]
    remaining_budget_ms: Option<u64>,
    #[serde(default)]
    workspace_files: HashMap<String, String>,
    scripted_steps: Vec<ScriptedStep>,
    assertions: ReplayAssertions,
}

fn default_true() -> bool {
    true
}
fn default_platform() -> String {
    "mobile_client".into()
}
fn default_approval_mode() -> String {
    "ask".into()
}

#[derive(Debug, Deserialize)]
struct ScriptedStep {
    #[serde(default)]
    text: String,
    #[serde(default)]
    stream_chunks: Vec<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ScriptedToolCall>,
}

#[derive(Debug, Deserialize)]
struct ScriptedToolCall {
    id: String,
    name: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Debug, Deserialize, Default)]
struct ReplayAssertions {
    expected_llm_calls: Option<usize>,
    expected_successful_tools: Option<usize>,
    expected_incomplete_outcomes: Option<bool>,
    expected_status: Option<String>,
    expected_policy: Option<String>,
    #[serde(default)]
    final_text_contains: Vec<String>,
    #[serde(default)]
    stream_contains: Vec<String>,
    #[serde(default)]
    expected_tool_result_order: Vec<String>,
    #[serde(default)]
    assert_tools_not_exposed: Vec<String>,
    #[serde(default)]
    assert_first_call_tools_empty: bool,
    #[serde(default)]
    verify_prefix_stability: bool,
}

#[derive(Debug, Clone)]
struct RecordedRequest {
    turns: Vec<ChatTurn>,
    tool_names: Vec<String>,
}

struct ScriptedLlmBackend {
    steps: Mutex<VecDeque<ScriptedStep>>,
    recorded: Mutex<Vec<RecordedRequest>>,
}

impl ScriptedLlmBackend {
    fn new(steps: Vec<ScriptedStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            recorded: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

#[async_trait]
impl LlmBackend for ScriptedLlmBackend {
    async fn make_request(
        &self,
        turns: &[ChatTurn],
        opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        let tool_names: Vec<String> = opts
            .tools
            .iter()
            .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
            .map(ToString::to_string)
            .collect();
        self.recorded.lock().unwrap().push(RecordedRequest {
            turns: turns.to_vec(),
            tool_names,
        });

        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ScriptedStep {
                text: "默认收口回复。".into(),
                stream_chunks: Vec::new(),
                reasoning_content: None,
                tool_calls: Vec::new(),
            });

        if let Some(ref sink) = opts.stream_delta {
            if !step.stream_chunks.is_empty() {
                for ch in &step.stream_chunks {
                    sink.emit(ch);
                }
            } else if !step.text.is_empty() {
                sink.emit(&step.text);
            }
        }

        let tool_calls: Vec<ToolCallBlock> = step
            .tool_calls
            .into_iter()
            .map(|tc| ToolCallBlock {
                id: tc.id,
                name: tc.name,
                arguments_json: if tc.arguments.is_null() {
                    "{}".into()
                } else {
                    tc.arguments.to_string()
                },
                provider_extra: None,
            })
            .collect();

        Ok(LlmResponse {
            data: step.text,
            model_id: "scripted-native".into(),
            provider_id: "replay".into(),
            finish_reason: Some(if tool_calls.is_empty() {
                "stop".into()
            } else {
                "tool_calls".into()
            }),
            usage: None,
            elapsed_ms: 1,
            tool_calls,
            reasoning_content: step.reasoning_content,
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
        ModelTestOutcome {
            success: true,
            cancelled: false,
            ambiguous: false,
            error: None,
            provider: Some("replay".into()),
            provider_id: Some("replay".into()),
            model_id: Some("scripted-native".into()),
            model_key: Some("scripted-native".into()),
            alias: Some("scripted".into()),
            request_type: "chat".into(),
            elapsed_ms: 1,
            multimodal: false,
            data: Some("ok".into()),
            usage: None,
            candidates: Vec::new(),
        }
    }
}

struct ScriptedApprover {
    decision: String,
    wait_ms: u64,
    invocations: Mutex<Vec<String>>,
}

#[async_trait]
impl ApprovalRequester for ScriptedApprover {
    async fn request_approval(
        &self,
        tool_name: &str,
        _args: &Value,
        _eval: &ApprovalEvaluation,
        _round: usize,
        _call_index: usize,
    ) -> ApprovalDecision {
        self.invocations.lock().unwrap().push(tool_name.to_string());
        if self.wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.wait_ms)).await;
        }
        let approved = self.decision == "approve";
        ApprovalDecision {
            approved,
            decision: self.decision.clone(),
            approval_id: Some("apr_replay_1".into()),
            wait_ms: Some(self.wait_ms),
            error: (!approved).then(|| format!("管理员已决定: {}", self.decision)),
        }
    }
}

struct FixedBudget {
    remaining: u64,
}

impl TimeoutBudgetReader for FixedBudget {
    fn total_budget_ms(&self) -> u64 {
        600_000
    }
    fn remaining_ms(&self) -> Option<u64> {
        Some(self.remaining)
    }
}

struct RecordingProgress {
    steps: Mutex<Vec<ProcessStep>>,
}

impl AgentProgressSink for RecordingProgress {
    fn emit(&self, step: ProcessStep) {
        self.steps.lock().unwrap().push(step);
    }
}

fn minimal_models_yaml() -> &'static str {
    r#"
providers:
  - id: p1
    name: ReplayP1
    base_url: "http://127.0.0.1:1/v1"
    api_key: "sk-replay"
models:
  - id: m1
    provider: p1
    supports_native_tools: true
model_groups:
  flash:
    chat_models: [m1]
---
enable_shell_exec: true
enable_web_search: true
enable_web_fetch: true
enable_ai_draw: false
agent_engine_mode: native
agent_admin_unrestricted_readonly: true
agent_cache_safe_prompt: true
"#
}

async fn run_fixture(path: &Path) {
    let raw = fs::read_to_string(path).unwrap();
    let fixture: ReplayFixture = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse fixture {}: {e}", path.display()));

    let tmp = TempDir::new().unwrap();
    let paths = RuntimePaths::from_root(tmp.path());
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::create_dir_all(&paths.data_dir).unwrap();
    fs::create_dir_all(&paths.skills_dir).unwrap();
    fs::write(paths.config_file("models_config.yaml"), minimal_models_yaml()).unwrap();

    // Seed workspace files inside tmp root
    for (rel, content) in &fixture.workspace_files {
        let full = tmp.path().join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, content).unwrap();
    }

    let config_store = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let db = Arc::new(An0Db::open(paths.data_dir.join("an0.db")).unwrap());
    let llm = Arc::new(ScriptedLlmBackend::new(fixture.scripted_steps));
    let registry = Arc::new(build_core_tool_registry());
    let skills = Arc::new(SkillCatalog::new(paths.skills_dir.clone()));
    let engine = NativeAgentEngine::new(Arc::clone(&registry), skills);

    let browser_pool = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    let web_fetcher = Arc::new(WebFetchClient::new(browser_pool));
    let web_search = Arc::new(WebSearchClient::new());

    let tool_ctx = ToolContext {
        paths: paths.clone(),
        config: Arc::clone(&config_store),
        db,
        event_bus: None,
        llm: Arc::clone(&llm) as Arc<dyn LlmBackend>,
        vector: None,
        web_fetcher,
        web_search,
        image_deliverer: None,
        last_resolved_paths: Arc::new(DashMap::new()),
        platform: fixture.platform.clone(),
        channel_mask: ChannelMask::MOBILE,
        user_id: "replay_user".into(),
        group_id: None,
        is_master: fixture.is_admin,
        mobile_admin: fixture.is_admin,
        content_safety_admin: fixture.is_admin,
        enforce_tool_scope: false,
        authorized_tool_names: HashSet::new(),
        authorized_master_tool_names: HashSet::new(),
        user_message: fixture.user_prompt.clone(),
        original_user_message: fixture.user_prompt.clone(),
        request_id: format!("req_{}", fixture.name),
        stage: "replay".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: false,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: vec![tmp.path().to_path_buf()],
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
        allowed_model_groups: Some(vec![ModelGroup::Flash]),
        allowed_draw_model_groups: None,
        max_generated_image_bytes: 10 * 1024 * 1024,
        cancel: CancellationToken::new(),
    };

    let mut ctx_tracker = RuntimeContextTracker::new();
    let initial_turns = ctx_tracker.build_initial_turns(CacheSafeContextInput {
        persona_turns: vec![ChatTurn::system("Replay persona primer")],
        static_system_prompt: "Replay static system prompt".into(),
        checkpoint: "checkpoint-stable".into(),
        profile: "profile-stable".into(),
        profile_max_chars: 2000,
        history_turns: vec![ChatTurn::user("prev q"), ChatTurn::model("prev a")],
        server_time_minute: "2027-01-01 21:00 (UTC+8)".into(),
        account_summary: "当前账号：replay".into(),
        approval_mode: fixture.approval_mode.clone(),
        compact_skill_catalog: String::new(),
        unread_events_digest: None,
        episodic_lessons: Vec::new(),
        semantic_memory: None,
        user_prompt: fixture.user_prompt.clone(),
        inline_images: Vec::new(),
    });
    let frozen_len = ctx_tracker.frozen_prefix_len();

    let streamed = Arc::new(Mutex::new(String::new()));
    let streamed_cb = Arc::clone(&streamed);
    let progress = Arc::new(RecordingProgress {
        steps: Mutex::new(Vec::new()),
    });

    let approver: Option<Arc<dyn ApprovalRequester>> = fixture.approval_decision.map(|dec| {
        Arc::new(ScriptedApprover {
            decision: dec,
            wait_ms: fixture.approval_wait_ms.unwrap_or(0),
            invocations: Mutex::new(Vec::new()),
        }) as Arc<dyn ApprovalRequester>
    });

    let timeout_budget: Option<Arc<dyn TimeoutBudgetReader>> = fixture
        .remaining_budget_ms
        .map(|rem| Arc::new(FixedBudget { remaining: rem }) as Arc<dyn TimeoutBudgetReader>);

    let out = engine
        .run(NativeAgentRunInput {
            initial_turns,
            user_prompt: fixture.user_prompt.clone(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            max_tokens: 2048,
            approval_mode: ApprovalMode::parse(&fixture.approval_mode),
            interactive_approval: fixture.is_admin,
            tool_context: tool_ctx,
            approver,
            progress: Some(progress),
            timeout_budget,
            stream_delta: Some(StreamDeltaSink::new(move |d| {
                streamed_cb.lock().unwrap().push_str(d);
            })),
            policy_override: None,
            context_budget_hook: None,
            max_rounds_override: None,
            goal_manager: None,
            stage: format!("replay_{}", fixture.name),
            suppress_error_details: false,
        })
        .await
        .unwrap_or_else(|e| panic!("fixture {} failed: {e}", fixture.name));

    let recorded = llm.recorded();
    let a = &fixture.assertions;

    if let Some(exp_calls) = a.expected_llm_calls {
        assert_eq!(
            out.llm_calls, exp_calls,
            "[{}] llm_calls mismatch (recorded={})",
            fixture.name,
            recorded.len()
        );
    }
    if let Some(exp_tools) = a.expected_successful_tools {
        assert_eq!(
            out.successful_tool_count, exp_tools,
            "[{}] successful_tool_count mismatch; outcomes={:?}",
            fixture.name, out.outcomes
        );
    }
    if let Some(exp_inc) = a.expected_incomplete_outcomes {
        assert_eq!(
            out.has_incomplete_outcomes, exp_inc,
            "[{}] has_incomplete_outcomes mismatch",
            fixture.name
        );
    }
    if let Some(ref exp_status) = a.expected_status {
        assert_eq!(
            &out.final_status, exp_status,
            "[{}] final_status mismatch",
            fixture.name
        );
    }
    if let Some(ref exp_policy) = a.expected_policy {
        let actual = match out.policy_profile {
            PolicyProfile::AdminDirect => "admin_direct",
            PolicyProfile::StrictChannel => "strict_channel",
        };
        assert_eq!(actual, exp_policy, "[{}] policy_profile mismatch", fixture.name);
    }
    for needle in &a.final_text_contains {
        assert!(
            out.final_text.contains(needle),
            "[{}] final_text missing {:?}; got: {:?}",
            fixture.name,
            needle,
            out.final_text
        );
    }
    let stream_text = streamed.lock().unwrap().clone();
    for needle in &a.stream_contains {
        assert!(
            stream_text.contains(needle),
            "[{}] streamed text missing {:?}; got: {:?}",
            fixture.name,
            needle,
            stream_text
        );
    }
    if a.assert_first_call_tools_empty {
        assert!(
            recorded[0].tool_names.is_empty(),
            "[{}] expected first call tools to be empty (budget wrap-up), got {:?}",
            fixture.name,
            recorded[0].tool_names
        );
    }
    for forbidden in &a.assert_tools_not_exposed {
        for (i, req) in recorded.iter().enumerate() {
            assert!(
                !req.tool_names.contains(forbidden),
                "[{}] forbidden tool {forbidden} exposed on call #{i}: {:?}",
                fixture.name,
                req.tool_names
            );
        }
    }
    if !a.expected_tool_result_order.is_empty() {
        let actual_ids: Vec<String> = out
            .final_messages
            .iter()
            .flat_map(|t| t.parts.iter())
            .filter_map(|p| match p {
                ContentPart::ToolResult(tr) => Some(tr.tool_call_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            actual_ids, a.expected_tool_result_order,
            "[{}] tool_result ordering mismatch",
            fixture.name
        );
    }

    // Cache-Safe prefix byte-for-byte stability assertion across Step 1 -> Step 2 -> Step N
    if a.verify_prefix_stability && recorded.len() >= 2 {
        let prefix_step1 = serde_json::to_vec(&recorded[0].turns[..frozen_len]).unwrap();
        for (step_idx, req) in recorded.iter().enumerate().skip(1) {
            let prefix_step_n = serde_json::to_vec(&req.turns[..frozen_len]).unwrap();
            assert_eq!(
                prefix_step1,
                prefix_step_n,
                "[{}] Cache-Safe prefix mutated at LLM call #{}",
                fixture.name,
                step_idx + 1
            );
        }
    }
}

#[tokio::test]
async fn keyless_session_replay_all_fixtures() {
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/replay/fixtures");
    let mut entries: Vec<_> = fs::read_dir(&fixtures_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    entries.sort();
    assert!(
        entries.len() >= 8,
        "expected at least 8 replay fixtures, found {}",
        entries.len()
    );
    for path in entries {
        run_fixture(&path).await;
    }
}

#[tokio::test]
async fn stage_c_context_overflow_self_healing_retries_step_transparently() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct OverflowOnceLlm {
        chat_calls: AtomicUsize,
        compact_calls: AtomicUsize,
    }

    #[async_trait]
    impl LlmBackend for OverflowOnceLlm {
        async fn make_request(
            &self,
            turns: &[ChatTurn],
            opts: &LlmRequestOptions,
        ) -> Result<LlmResponse, LlmError> {
            if opts.stage.contains("_compact") {
                self.compact_calls.fetch_add(1, Ordering::AcqRel);
                return Ok(LlmResponse {
                    data: "前序步骤已读取大文件并完成初步定位。".into(),
                    model_id: "flash-compactor".into(),
                    provider_id: "mock".into(),
                    finish_reason: Some("stop".into()),
                    ..Default::default()
                });
            }
            let n = self.chat_calls.fetch_add(1, Ordering::AcqRel) + 1;
            match n {
                1..=3 => Ok(LlmResponse {
                    data: String::new(),
                    model_id: "pro-mock".into(),
                    provider_id: "mock".into(),
                    finish_reason: Some("tool_calls".into()),
                    tool_calls: vec![ToolCallBlock {
                        id: format!("call_ov_{n}"),
                        name: "workspace_read".into(),
                        arguments_json: r#"{"path":"big.txt"}"#.into(),
                        provider_extra: None,
                    }],
                    ..Default::default()
                }),
                4 => Err(LlmError::RequestFailed(
                    "HTTP 400: context_length_exceeded: prompt is too long".into(),
                )),
                _ => {
                    // Verify tool-pairing invariant holds after self-healing compaction!
                    an0_agent::verify_tool_pairing_invariant(turns).unwrap();
                    Ok(LlmResponse {
                        data: "上下文溢出后已自动剪枝并平衡压缩，顺利完成最终回复。".into(),
                        model_id: "pro-mock".into(),
                        provider_id: "mock".into(),
                        finish_reason: Some("stop".into()),
                        ..Default::default()
                    })
                }
            }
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
                default_group: ModelGroup::Pro,
                available_chat: vec![ModelGroup::Flash, ModelGroup::Pro],
                available_draw: Vec::new(),
                supports_gif_output: BTreeMap::new(),
            }
        }
        fn model_group_status_snapshot(&self) -> Value {
            Value::Null
        }
        fn list_model_test_targets(&self) -> Vec<ModelTestTarget> {
            Vec::new()
        }
        async fn test_model(
            &self,
            _: &str,
            _: Option<LlmRequestType>,
            _: Option<&str>,
            _: Option<u64>,
            _: CancellationToken,
            _: bool,
        ) -> ModelTestOutcome {
            unreachable!()
        }
    }

    let tmp = TempDir::new().unwrap();
    let mut paths = RuntimePaths::from_root(tmp.path());
    paths.config_template_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::create_dir_all(&paths.workspace_dir).unwrap();
    fs::write(
        paths.workspace_dir.join("big.txt"),
        format!("HEAD_INFO\n{}\nTAIL_INFO\n", "line_payload_0123456789\n".repeat(220)),
    )
    .unwrap();
    fs::write(
        paths.config_file("models_config.yaml"),
        r#"
providers:
  - id: p1
    name: Mock
    base_url: "http://127.0.0.1:1/v1"
    api_key: "sk-test"
models:
  - id: pro-mock
    provider: p1
  - id: flash-compactor
    provider: p1
model_groups:
  flash:
    chat_models: [flash-compactor]
  pro:
    chat_models: [pro-mock]
---
enable_shell_exec: true
"#,
    )
    .unwrap();

    let config = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let db = Arc::new(An0Db::open(paths.data_dir.join("an0.db")).unwrap());
    let llm = Arc::new(OverflowOnceLlm {
        chat_calls: AtomicUsize::new(0),
        compact_calls: AtomicUsize::new(0),
    });
    let browser_pool = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    let ctx = ToolContext {
        paths: paths.clone(),
        config,
        db,
        event_bus: None,
        llm: llm.clone(),
        vector: None,
        web_fetcher: Arc::new(WebFetchClient::new(browser_pool)),
        web_search: Arc::new(WebSearchClient::new()),
        image_deliverer: None,
        last_resolved_paths: Arc::new(DashMap::new()),
        platform: "mobile_client".into(),
        channel_mask: ChannelMask::MOBILE,
        user_id: "admin_ov".into(),
        group_id: None,
        is_master: true,
        mobile_admin: true,
        content_safety_admin: true,
        enforce_tool_scope: false,
        authorized_tool_names: HashSet::new(),
        authorized_master_tool_names: HashSet::new(),
        user_message: "读取 big.txt 并总结".into(),
        original_user_message: "读取 big.txt 并总结".into(),
        request_id: "req_ov_1".into(),
        stage: "native_ov".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: false,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: vec![paths.workspace_dir.clone()],
        allowed_read_only_roots: Vec::new(),
        observed_state: Arc::new(an0_tools::ObservedStateGate::new()),
        spill_store: None,
        todo_state: an0_tools::TodoState::new(),
        todo_step_counter: Arc::new(AtomicUsize::new(0)),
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
        model_group: ModelGroup::Pro,
        draw_model_group: None,
        allowed_model_groups: None,
        allowed_draw_model_groups: None,
        max_generated_image_bytes: 16 * 1024 * 1024,
        cancel: CancellationToken::new(),
    };

    let mut tracker = RuntimeContextTracker::new();
    let initial_turns = tracker.build_initial_turns(CacheSafeContextInput {
        static_system_prompt: "Static prompt".into(),
        user_prompt: "读取 big.txt 并总结".into(),
        ..Default::default()
    });

    let engine = NativeAgentEngine::new(
        Arc::new(build_core_tool_registry()),
        Arc::new(SkillCatalog::new(paths.skills_dir.clone())),
    );
    let out = engine
        .run(NativeAgentRunInput {
            initial_turns,
            user_prompt: "读取 big.txt 并总结".into(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Pro,
            max_tokens: 2048,
            approval_mode: ApprovalMode::Auto,
            interactive_approval: false,
            tool_context: ctx,
            approver: None,
            progress: None,
            timeout_budget: None,
            stream_delta: None,
            policy_override: Some(PolicyProfile::AdminDirect),
            context_budget_hook: None,
            max_rounds_override: None,
            goal_manager: None,
            stage: "native_ov".into(),
            suppress_error_details: false,
        })
        .await
        .unwrap();

    assert!(out.final_text.contains("自动剪枝并平衡压缩"));
    assert_eq!(llm.compact_calls.load(Ordering::Acquire), 1);
    assert_eq!(llm.chat_calls.load(Ordering::Acquire), 5);
    an0_agent::verify_tool_pairing_invariant(&out.final_messages).unwrap();
}

/// Phase V3-0 Regression #1: Multi-tool step where call 0 fails pre-flight (malformed JSON)
/// while call 1 enters `execute_tool_batch` MUST NOT panic on `ordered[out.index]` and MUST
/// preserve strict `[0, 1]` tool_result ordering.
#[tokio::test]
async fn phase_v3_0_partial_preflight_block_does_not_panic_and_preserves_order() {
    struct TwoCallPartialFailLlm {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl LlmBackend for TwoCallPartialFailLlm {
        async fn make_request(
            &self,
            turns: &[ChatTurn],
            _opts: &LlmRequestOptions,
        ) -> Result<LlmResponse, LlmError> {
            let n = self.calls.fetch_add(1, Ordering::AcqRel);
            if n == 0 {
                Ok(LlmResponse {
                    data: String::new(),
                    model_id: "m1".into(),
                    provider_id: "p1".into(),
                    tool_calls: vec![
                        ToolCallBlock {
                            id: "tc_bad_0".into(),
                            name: "workspace_read".into(),
                            arguments_json: "{malformed_json".into(),
                            provider_extra: None,
                        },
                        ToolCallBlock {
                            id: "tc_good_1".into(),
                            name: "workspace_read".into(),
                            arguments_json: r#"{"path":"hello.txt"}"#.into(),
                            provider_extra: None,
                        },
                    ],
                    ..Default::default()
                })
            } else {
                // Verify both tool_result blocks arrived in strict [0, 1] order
                let trs: Vec<(&str, bool, &str)> = turns
                    .iter()
                    .flat_map(|t| t.parts.iter())
                    .filter_map(|p| match p {
                        an0_llm::ContentPart::ToolResult(tr) => {
                            Some((tr.tool_call_id.as_str(), tr.is_error, tr.content.as_str()))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(trs.len(), 2);
                assert_eq!(trs[0].0, "tc_bad_0");
                assert!(trs[0].1);
                assert_eq!(trs[1].0, "tc_good_1");
                assert!(!trs[1].1);
                assert!(trs[1].2.contains("HELLO_FROM_FILE"));
                Ok(LlmResponse {
                    data: "读取完成：HELLO_FROM_FILE".into(),
                    model_id: "m1".into(),
                    provider_id: "p1".into(),
                    ..Default::default()
                })
            }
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
        fn model_group_status_snapshot(&self) -> Value { json!({}) }
        fn list_model_test_targets(&self) -> Vec<ModelTestTarget> { Vec::new() }
        async fn test_model(
            &self,
            r: &str,
            _: Option<LlmRequestType>,
            _: Option<&str>,
            _: Option<u64>,
            _: CancellationToken,
            _: bool,
        ) -> ModelTestOutcome {
            ModelTestOutcome {
                success: true,
                cancelled: false,
                ambiguous: false,
                error: None,
                provider: None,
                provider_id: None,
                model_id: Some(r.into()),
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

    let tmp = TempDir::new().unwrap();
    let paths = RuntimePaths::from_root(tmp.path());
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::create_dir_all(&paths.data_dir).unwrap();
    fs::create_dir_all(&paths.skills_dir).unwrap();
    fs::write(paths.config_file("models_config.yaml"), minimal_models_yaml()).unwrap();
    fs::write(paths.workspace_dir.join("hello.txt"), "HELLO_FROM_FILE\n").unwrap();

    let cfg_store = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let db = Arc::new(An0Db::open(paths.data_dir.join("an0.db")).unwrap());
    let llm = Arc::new(TwoCallPartialFailLlm { calls: AtomicUsize::new(0) });
    let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    let ctx = ToolContext {
        paths: paths.clone(),
        config: cfg_store,
        db,
        event_bus: None,
        llm: llm.clone(),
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
        user_message: "读 hello.txt".into(),
        original_user_message: "读 hello.txt".into(),
        request_id: "req-v3-batch".into(),
        stage: "native_v3_batch".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: false,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: vec![paths.workspace_dir.clone()],
        allowed_read_only_roots: Vec::new(),
        observed_state: Arc::new(an0_tools::ObservedStateGate::new()),
        spill_store: None,
        todo_state: an0_tools::TodoState::new(),
        todo_step_counter: Arc::new(AtomicUsize::new(0)),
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
    let mut tracker = RuntimeContextTracker::new();
    let initial_turns = tracker.build_initial_turns(CacheSafeContextInput {
        static_system_prompt: "Static".into(),
        user_prompt: "读 hello.txt".into(),
        ..Default::default()
    });
    let engine = NativeAgentEngine::new(
        Arc::new(build_core_tool_registry()),
        Arc::new(SkillCatalog::new(paths.skills_dir.clone())),
    );
    let out = engine
        .run(NativeAgentRunInput {
            initial_turns,
            user_prompt: "读 hello.txt".into(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            max_tokens: 1024,
            approval_mode: ApprovalMode::Auto,
            interactive_approval: false,
            tool_context: ctx,
            approver: None,
            progress: None,
            timeout_budget: None,
            stream_delta: None,
            policy_override: Some(PolicyProfile::AdminDirect),
            context_budget_hook: None,
            max_rounds_override: None,
            goal_manager: None,
            stage: "v3_batch".into(),
            suppress_error_details: true,
        })
        .await
        .unwrap();
    assert!(out.final_text.contains("HELLO_FROM_FILE"));
    an0_agent::verify_tool_pairing_invariant(&out.final_messages).unwrap();
}

/// Phase V3-0 Regression #2: Real `AiClient` with `suppress_error_details: true` MUST return
/// structured `LlmError::ContextLengthExceeded` without cooling down the model pool, allowing
/// `NativeAgentEngine` to prune/compact and transparently retry on the same healthy model.
#[tokio::test]
async fn phase_v3_0_overflow_self_healing_works_with_real_aiclient_and_suppress_error_details() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hit_counter = Arc::new(AtomicUsize::new(0));
    let hit_c = Arc::clone(&hit_counter);

    let srv = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let hc = Arc::clone(&hit_c);
            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 65536];
                let _ = sock.read(&mut req_buf).await;
                let step = hc.fetch_add(1, Ordering::AcqRel);
                let (status_line, body) = match step {
                    0 => (
                        "HTTP/1.1 200 OK",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call_read_1",
                                        "type": "function",
                                        "function": {
                                            "name": "workspace_read",
                                            "arguments": "{\"path\":\"big_v3.txt\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        })
                        .to_string(),
                    ),
                    1 => (
                        "HTTP/1.1 200 OK",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call_read_2",
                                        "type": "function",
                                        "function": {
                                            "name": "workspace_read",
                                            "arguments": "{\"path\":\"big_v3.txt\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        })
                        .to_string(),
                    ),
                    2 => (
                        "HTTP/1.1 400 Bad Request",
                        json!({
                            "error": {
                                "message": "This model's maximum context length is 8192 tokens (context_length_exceeded)."
                            }
                        })
                        .to_string(),
                    ),
                    3 => (
                        // Compactor summary call (or direct retry if pruning alone sufficed)
                        "HTTP/1.1 200 OK",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "自愈重试成功：已读完 big_v3.txt。"
                                },
                                "finish_reason": "stop"
                            }]
                        })
                        .to_string(),
                    ),
                    _ => (
                        "HTTP/1.1 200 OK",
                        json!({
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "自愈重试成功：已读完 big_v3.txt。"
                                },
                                "finish_reason": "stop"
                            }]
                        })
                        .to_string(),
                    ),
                };
                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let paths = RuntimePaths::from_root(tmp.path());
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::create_dir_all(&paths.data_dir).unwrap();
    fs::create_dir_all(&paths.skills_dir).unwrap();
    let yaml = format!(
        r#"
providers:
  - id: local
    name: LocalMock
    base_url: "http://127.0.0.1:{}/v1"
    api_key: "sk-local"
models:
  - id: m-flash
    provider: local
    supports_native_tools: true
model_groups:
  flash:
    chat_models: [m-flash]
---
agent_engine_mode: native
agent_context_soft_limit_tokens: 200000
agent_prune_keep_recent_steps: 2
agent_prune_tool_result_chars: 1500
"#,
        addr.port()
    );
    fs::write(paths.config_file("models_config.yaml"), yaml).unwrap();
    fs::write(paths.workspace_dir.join("big_v3.txt"), "X".repeat(6_000)).unwrap();

    let cfg_store = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let db = Arc::new(An0Db::open(paths.data_dir.join("an0.db")).unwrap());
    let real_llm: Arc<dyn LlmBackend> = Arc::new(an0_llm::AiClient::new(Arc::clone(&cfg_store)).unwrap());
    let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    let ctx = ToolContext {
        paths: paths.clone(),
        config: cfg_store,
        db,
        event_bus: None,
        llm: Arc::clone(&real_llm),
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
        user_message: "读 big_v3.txt".into(),
        original_user_message: "读 big_v3.txt".into(),
        request_id: "req-v3-ov".into(),
        stage: "mobile_chat_native".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: false,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: vec![paths.workspace_dir.clone()],
        allowed_read_only_roots: Vec::new(),
        observed_state: Arc::new(an0_tools::ObservedStateGate::new()),
        spill_store: None,
        todo_state: an0_tools::TodoState::new(),
        todo_step_counter: Arc::new(AtomicUsize::new(0)),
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
    let mut tracker = RuntimeContextTracker::new();
    let initial_turns = tracker.build_initial_turns(CacheSafeContextInput {
        static_system_prompt: "Static".into(),
        user_prompt: "读 big_v3.txt".into(),
        ..Default::default()
    });
    let engine = NativeAgentEngine::new(
        Arc::new(build_core_tool_registry()),
        Arc::new(SkillCatalog::new(paths.skills_dir.clone())),
    );
    let out = engine
        .run(NativeAgentRunInput {
            initial_turns,
            user_prompt: "读 big_v3.txt".into(),
            has_images: false,
            allow_draw: false,
            model_group: ModelGroup::Flash,
            max_tokens: 1024,
            approval_mode: ApprovalMode::Auto,
            interactive_approval: false,
            tool_context: ctx,
            approver: None,
            progress: None,
            timeout_budget: None,
            stream_delta: None,
            policy_override: Some(PolicyProfile::AdminDirect),
            context_budget_hook: None,
            max_rounds_override: None,
            goal_manager: None,
            stage: "mobile_chat_native".into(),
            // CRITICAL: production Mobile WS always passes `suppress_error_details: true`!
            suppress_error_details: true,
        })
        .await
        .unwrap();
    srv.abort();
    assert!(out.final_text.contains("自愈重试成功"));
    an0_agent::verify_tool_pairing_invariant(&out.final_messages).unwrap();
}

/// Phase V3-0 Regression #3: Mobile admin visibility covers Stage C/D tools + dynamic `mcp__*`
/// AND enforces approval gating for non-read-only MCP, `job_kill`, and destructive `exit_worktree`.
#[test]
fn phase_v3_0_mobile_admin_sees_stage_cd_and_mcp_tools_with_approval_gating() {
    let tmp = TempDir::new().unwrap();
    let paths = RuntimePaths::from_root(tmp.path());
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::write(
        paths.config_file("models_config.yaml"),
        format!("{}\nagent_mcp_enabled: true\n", minimal_models_yaml()),
    )
    .unwrap();
    let cfg_store = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let cfg = cfg_store.get();

    let mut reg = build_core_tool_registry();
    let srv = Arc::new(an0_tools::McpServerConfig {
        name: "demo".into(),
        transport: an0_tools::McpTransport::Stdio,
        command: Some("/bin/true".into()),
        args: Vec::new(),
        url: None,
        env: HashMap::new(),
        timeout_ms: 5000,
        read_only_tools: vec!["lookup".into()],
        enabled: true,
    });
    reg.register(Arc::new(an0_tools::McpToolAdapter::new(
        Arc::clone(&srv),
        an0_tools::McpDiscoveredTool {
            name: "lookup".into(),
            description: "ro".into(),
            input_schema: json!({"type": "object"}),
        },
    )));
    reg.register(Arc::new(an0_tools::McpToolAdapter::new(
        Arc::clone(&srv),
        an0_tools::McpDiscoveredTool {
            name: "mutate".into(),
            description: "rw".into(),
            input_schema: json!({"type": "object"}),
        },
    )));

    let admin_tools = an0_agent::enabled_tools_for_mobile(&cfg, &reg, true, false);
    for expected in [
        "job_list",
        "job_output",
        "job_kill",
        "present_file",
        "enter_worktree",
        "exit_worktree",
        "memory_search",
        "mcp__demo__lookup",
        "mcp__demo__mutate",
    ] {
        assert!(
            admin_tools.iter().any(|t| t == expected),
            "mobile admin must see {expected}"
        );
    }

    let user_tools = an0_agent::enabled_tools_for_mobile(&cfg, &reg, false, false);
    for forbidden in [
        "job_list",
        "job_kill",
        "present_file",
        "enter_worktree",
        "mcp__demo__lookup",
        "mcp__demo__mutate",
    ] {
        assert!(
            !user_tools.iter().any(|t| t == forbidden),
            "non-admin must NOT see {forbidden}"
        );
    }

    // Approval gating in Auto mode:
    let ro_risk = reg.get("mcp__demo__lookup").unwrap().default_risk(&json!({}));
    let rw_risk = reg.get("mcp__demo__mutate").unwrap().default_risk(&json!({}));
    let empty_set = HashSet::new();
    let ro_eval = an0_agent::approval::evaluate_tool_approval_with_risk_override(
        "mcp__demo__lookup",
        &json!({}),
        Some(ro_risk),
        ApprovalMode::Auto,
        "",
        &[],
        &empty_set,
        &paths,
    );
    assert!(!ro_eval.needs_approval);
    let rw_eval = an0_agent::approval::evaluate_tool_approval_with_risk_override(
        "mcp__demo__mutate",
        &json!({}),
        Some(rw_risk),
        ApprovalMode::Auto,
        "",
        &[],
        &empty_set,
        &paths,
    );
    assert!(rw_eval.needs_approval);

    let kill_eval = an0_agent::evaluate_tool_approval(
        "job_kill",
        &json!({"job_id": "shell-1"}),
        ApprovalMode::Auto,
        "",
        &[],
        &empty_set,
        &paths,
    );
    assert!(kill_eval.needs_approval);

    let wt_force_eval = an0_agent::evaluate_tool_approval(
        "exit_worktree",
        &json!({"name": "wt1", "force": true}),
        ApprovalMode::Auto,
        "",
        &[],
        &empty_set,
        &paths,
    );
    assert!(wt_force_eval.needs_approval);
    assert_eq!(wt_force_eval.risk, an0_tools::ToolRisk::High);

    // Config manage approval preview reads `action` properly
    let (title, _, _) = an0_agent::build_approval_preview(
        "config_manage",
        &json!({"action": "update", "path": "models_config.yaml"}),
        "",
        &paths,
    );
    assert_eq!(title, "修改配置文件");
}
