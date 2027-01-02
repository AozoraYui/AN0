//! Stage D.2: Read-Only Exploratory Subagent (`subagent_explore`).
//!
//! Runs a bounded, isolated-context read-only exploration loop for admin main agents,
//! returning a concise summary (<= 4,000 chars) + file/line references to keep the
//! parent context window clean.
//!
//! Hard safety invariants:
//! - Strictly read-only tool whitelist + `ShellSandboxMode::ReadOnly`
//! - `max_depth = 1` (recursive `subagent_explore` calls are explicitly forbidden)
//! - Bounded concurrency via shared `tokio::sync::Semaphore` (default max 2)
//! - Shares parent `CancellationToken` (cascading cancellation)
//! - Defaults to `ModelGroup::Flash`

use std::sync::Arc;

use an0_config::{ModelGroup, ShellSandboxMode};
use an0_llm::{ChatTurn, ContentPart, LlmBackend, LlmRequestOptions, ToolResultBlock};
use an0_tools::ToolRegistry;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

pub const SUBAGENT_MAX_RESULT_CHARS: usize = 4_000;
pub const SUBAGENT_DEFAULT_MAX_STEPS: usize = 6;
pub const SUBAGENT_HARD_MAX_STEPS: usize = 12;

/// Strictly read-only tools visible inside `subagent_explore`.
/// Notice `subagent_explore` itself is NEVER included (`max_depth = 1`).
pub const SUBAGENT_READ_ONLY_TOOLS: &[&str] = &[
    "workspace_list",
    "workspace_survey",
    "workspace_search",
    "workspace_read",
    "system_info",
    "system_events_query",
    "memory_search",
    "skill_read",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentExploreRequest {
    pub objective: String,
    #[serde(default)]
    pub scope_hint: Option<String>,
    #[serde(default)]
    pub max_steps: Option<usize>,
    /// Current nesting depth (parent = 0; child = 1). Any `depth >= 1` is rejected.
    #[serde(default)]
    pub depth: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentExploreOutput {
    pub ok: bool,
    pub summary: String,
    pub steps_used: usize,
    pub sandbox_mode: String,
    pub cancelled: bool,
}

pub struct SubagentExplorer {
    llm: Arc<dyn LlmBackend>,
    tools: Arc<ToolRegistry>,
    concurrency: Arc<Semaphore>,
}

impl SubagentExplorer {
    pub fn new(
        llm: Arc<dyn LlmBackend>,
        tools: Arc<ToolRegistry>,
        max_concurrency: usize,
    ) -> Self {
        Self {
            llm,
            tools,
            concurrency: Arc::new(Semaphore::new(max_concurrency.clamp(1, 8))),
        }
    }

    /// Execute a bounded read-only exploration subagent.
    pub async fn explore(
        &self,
        req: SubagentExploreRequest,
        base_ctx: &an0_tools::ToolContext,
        cancel: CancellationToken,
    ) -> Result<SubagentExploreOutput, String> {
        if req.depth >= 1 {
            return Err("subagent_explore 禁止递归调用 (max_depth = 1)".to_string());
        }
        let objective = req.objective.trim();
        if objective.is_empty() {
            return Err("subagent_explore 缺少 objective".to_string());
        }

        // Acquire bounded concurrency permit, respecting parent cancellation
        let _permit = tokio::select! {
            _ = cancel.cancelled() => {
                return Ok(SubagentExploreOutput {
                    ok: false,
                    summary: "子代理探索已随父任务取消。".to_string(),
                    steps_used: 0,
                    sandbox_mode: ShellSandboxMode::ReadOnly.as_str().to_string(),
                    cancelled: true,
                });
            }
            acquired = self.concurrency.acquire() => {
                acquired.map_err(|_| "subagent 并发信号量已关闭".to_string())?
            }
        };

        let max_steps = req
            .max_steps
            .unwrap_or(SUBAGENT_DEFAULT_MAX_STEPS)
            .clamp(1, SUBAGENT_HARD_MAX_STEPS);

        // Enforce ReadOnly sandbox & read-only tool scope in child context
        let mut child_ctx = base_ctx.clone();
        child_ctx.sandbox_mode_override = Some(ShellSandboxMode::ReadOnly);
        child_ctx.enforce_tool_scope = true;
        child_ctx.authorized_tool_names = SUBAGENT_READ_ONLY_TOOLS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        child_ctx.authorized_master_tool_names = child_ctx.authorized_tool_names.clone();
        child_ctx.cancel = cancel.clone();

        let tool_schemas: Vec<Value> = SUBAGENT_READ_ONLY_TOOLS
            .iter()
            .filter_map(|name| self.tools.get(name))
            .map(|t| t.function_schema())
            .collect();

        let scope_note = req
            .scope_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("\n范围提示：{s}"))
            .unwrap_or_default();

        let mut messages = vec![
            ChatTurn::new(
                "system",
                vec![ContentPart::Text(
                    "你是 AN0 只读代码/日志探索子代理（SandboxMode::ReadOnly）。\n\
                     你只能使用只读工具检索代码、配置和系统信息，严禁尝试修改文件或递归调用子代理。\n\
                     完成后请输出精炼结论（不超过 4000 字），必须附带关键文件路径与行号引用。"
                        .to_string(),
                )],
            ),
            ChatTurn::user(format!("探索目标：{objective}{scope_note}")),
        ];

        let mut steps_used = 0usize;
        let mut final_text = String::new();

        for step in 1..=max_steps {
            if cancel.is_cancelled() {
                return Ok(SubagentExploreOutput {
                    ok: false,
                    summary: "子代理探索已随父任务取消。".to_string(),
                    steps_used,
                    sandbox_mode: ShellSandboxMode::ReadOnly.as_str().to_string(),
                    cancelled: true,
                });
            }
            steps_used = step;
            let is_last = step == max_steps;
            let opts = LlmRequestOptions {
                stage: format!("subagent_explore_s{step}"),
                model_group: ModelGroup::Flash,
                tools: if is_last { Vec::new() } else { tool_schemas.clone() },
                cancel: cancel.clone(),
                ..Default::default()
            };
            let resp = self
                .llm
                .make_request(&messages, &opts)
                .await
                .map_err(|e| format!("subagent LLM 调用失败: {e}"))?;

            if resp.tool_calls.is_empty() {
                final_text = resp.data.trim().to_string();
                break;
            }

            messages.push(ChatTurn::assistant_with_tool_calls(
                (!resp.data.trim().is_empty()).then(|| resp.data.clone()),
                resp.tool_calls.clone(),
                resp.reasoning_content.clone(),
            ));

            for tc in &resp.tool_calls {
                if cancel.is_cancelled() {
                    break;
                }
                let result_text = if !SUBAGENT_READ_ONLY_TOOLS.contains(&tc.name.as_str()) {
                    json!({
                        "ok": false,
                        "code": "SUBAGENT_TOOL_FORBIDDEN",
                        "error": format!("只读子代理禁止调用工具 {}", tc.name),
                    })
                    .to_string()
                } else {
                    let args: Value =
                        serde_json::from_str(&tc.arguments_json).unwrap_or_else(|_| json!({}));
                    match self.tools.execute(&tc.name, args, &child_ctx).await {
                        Ok(out) => serde_json::to_string(&out.data).unwrap_or_default(),
                        Err(err) => json!({ "ok": false, "error": err.to_string() }).to_string(),
                    }
                };
                let bounded: String = result_text.chars().take(6_000).collect();
                messages.push(ChatTurn::tool_result(ToolResultBlock {
                    tool_call_id: tc.id.clone(),
                    tool_name: tc.name.clone(),
                    content: bounded,
                    is_error: false,
                }));
            }
        }

        let summary: String = if final_text.chars().count() > SUBAGENT_MAX_RESULT_CHARS {
            let truncated: String = final_text
                .chars()
                .take(SUBAGENT_MAX_RESULT_CHARS - 20)
                .collect();
            format!("{truncated}\n…[已截断至 4000 字]")
        } else if final_text.is_empty() {
            "子代理达到最大步数但未生成结论。".to_string()
        } else {
            final_text
        };

        Ok(SubagentExploreOutput {
            ok: true,
            summary,
            steps_used,
            sandbox_mode: ShellSandboxMode::ReadOnly.as_str().to_string(),
            cancelled: false,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use an0_config::{ConfigStore, RuntimePaths};
    use an0_llm::{
        LlmError, LlmResponse, ModelPoolView, ModelTestOutcome, ModelTestTarget,
        QuickIntentOptions, ToolCallBlock,
    };
    use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
    use an0_storage::An0Db;
    use an0_tools::{ChannelMask, DeliverablesTracker, JobRegistry, ObservedStateGate, TodoState};
    use async_trait::async_trait;
    use dashmap::DashMap;
    use std::collections::{BTreeMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    struct ScriptedSubagentLlm {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LlmBackend for ScriptedSubagentLlm {
        async fn make_request(
            &self,
            messages: &[ChatTurn],
            _options: &LlmRequestOptions,
        ) -> Result<LlmResponse, LlmError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(LlmResponse {
                    data: String::new(),
                    model_id: "flash-stub".into(),
                    provider_id: "stub".into(),
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                    tool_calls: vec![ToolCallBlock {
                        id: "tc-1".into(),
                        name: "shell_exec".into(),
                        arguments_json: r#"{"command":"rm -rf /tmp/x"}"#.into(),
                        provider_extra: None,
                    }],
                    reasoning_content: None,
                    elapsed_ms: 5,
                })
            } else {
                let saw_blocked = messages.iter().any(|m| {
                    m.parts.iter().any(|p| match p {
                        ContentPart::ToolResult(r) => {
                            r.content.contains("SUBAGENT_TOOL_FORBIDDEN")
                        }
                        _ => false,
                    })
                });
                assert!(saw_blocked, "shell_exec must be rejected in subagent_explore");
                Ok(LlmResponse {
                    data: "探索完成：核心入口位于 crates/an0-server/src/main.rs:170。".repeat(200),
                    model_id: "flash-stub".into(),
                    provider_id: "stub".into(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                    tool_calls: vec![],
                    reasoning_content: None,
                    elapsed_ms: 5,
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

    fn make_test_ctx(dir: &TempDir, llm: Arc<dyn LlmBackend>) -> an0_tools::ToolContext {
        let paths = RuntimePaths::from_root(dir.path());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::write(
            paths.config_file("models_config.yaml"),
            "providers:\n  - id: mock\n    name: Mock\n    base_url: http://127.0.0.1:9999/v1\n    api_key: test\nmodels:\n  - id: mock-flash\n    alias: flash\n    provider: mock\nmodel_groups:\n  flash:\n    chat_models: [mock-flash]\n    draw_models: []\n",
        )
        .unwrap();
        let config = Arc::new(ConfigStore::load(paths.clone()).unwrap());
        let db = Arc::new(An0Db::open(dir.path().join("an0.db")).unwrap());
        let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
        an0_tools::ToolContext {
            config,
            paths,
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
            user_message: String::new(),
            original_user_message: String::new(),
            request_id: "req-sub".into(),
            stage: "test".into(),
            agent_task_id: String::new(),
            confirmed_pending_action: false,
            skip_directory_safety: false,
            approved_private_origins: Vec::new(),
            allow_private_network: false,
            allowed_workspace_roots: vec![dir.path().to_path_buf()],
            allowed_read_only_roots: Vec::new(),
            observed_state: Arc::new(ObservedStateGate::new()),
            spill_store: None,
            todo_state: TodoState::new(),
            todo_step_counter: Arc::new(AtomicUsize::new(0)),
            job_registry: Arc::new(JobRegistry::new(an0_tools::DEFAULT_JOB_RING_BUFFER_BYTES, None)),
            sandbox_mode_override: None,
            deliverables: DeliverablesTracker::new(),
            active_worktree: an0_tools::ActiveWorktreeState::new(),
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

    #[tokio::test]
    async fn subagent_enforces_no_recursion_readonly_and_concise_summary() {
        let dir = TempDir::new().unwrap();
        let llm: Arc<dyn LlmBackend> = Arc::new(ScriptedSubagentLlm {
            calls: AtomicUsize::new(0),
        });
        let tools = Arc::new(an0_tools::build_core_tool_registry());
        let explorer = SubagentExplorer::new(Arc::clone(&llm), tools, 2);
        let ctx = make_test_ctx(&dir, llm);

        // Depth >= 1 must be rejected immediately
        let rec_err = explorer
            .explore(
                SubagentExploreRequest {
                    objective: "nested".into(),
                    scope_hint: None,
                    max_steps: Some(3),
                    depth: 1,
                },
                &ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(rec_err.contains("max_depth"));

        // Normal depth = 0 blocks shell_exec and caps summary to <= 4000 chars
        let out = explorer
            .explore(
                SubagentExploreRequest {
                    objective: "查找服务端入口".into(),
                    scope_hint: Some("crates/an0-server".into()),
                    max_steps: Some(4),
                    depth: 0,
                },
                &ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(out.ok);
        assert_eq!(out.sandbox_mode, "read_only");
        assert!(out.summary.chars().count() <= SUBAGENT_MAX_RESULT_CHARS);
        assert_eq!(out.steps_used, 2);

        // Parent cancellation cascades immediately
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let out_cancel = explorer
            .explore(
                SubagentExploreRequest {
                    objective: "cancelled".into(),
                    scope_hint: None,
                    max_steps: Some(4),
                    depth: 0,
                },
                &ctx,
                cancelled,
            )
            .await
            .unwrap();
        assert!(out_cancel.cancelled);
    }
}
