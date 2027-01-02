//! Stage D.2 / Phase V3-1: Read-Only Exploratory Subagent (`subagent_explore`).
//!
//! Runs a bounded, isolated-context read-only exploration loop for admin main agents,
//! returning a concise summary (<= 4,000 chars) + file/line references to keep the
//! parent context window clean.
//!
//! Hard safety invariants:
//! - Strictly read-only tool whitelist + `ShellSandboxMode::ReadOnly`
//! - `max_depth = 1` (recursive `subagent_explore` calls are physically forbidden via BOTH
//!   `ToolContext.subagent_depth` and a dedicated read-only child `ToolRegistry`)
//! - Bounded concurrency via shared `tokio::sync::Semaphore` (default max 2, config-driven)
//! - Shares parent `CancellationToken` (cascading cancellation without breaking tool pairing)
//! - Emits nested `ProcessStep` progress updates via `ToolContext.progress_callback`
//! - Defaults to `ModelGroup::Flash`

use std::sync::Arc;
use std::time::Instant;

use an0_config::{ModelGroup, ShellSandboxMode};
use an0_llm::{ChatTurn, ContentPart, LlmBackend, LlmRequestOptions, ToolResultBlock};
use an0_protocol::{ProcessStep, ProcessStepEntry, ProcessStepKind, ProcessStepStatus};
use an0_tools::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult, ToolRegistry, ToolRisk};
use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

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
    "code_intel",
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

/// Build an isolated `ToolRegistry` containing ONLY `SUBAGENT_READ_ONLY_TOOLS`.
/// Physically prevents child subagents from invoking mutating tools or recursing.
pub fn build_subagent_readonly_registry(source: &ToolRegistry) -> Arc<ToolRegistry> {
    let mut ro = ToolRegistry::new();
    for &name in SUBAGENT_READ_ONLY_TOOLS {
        if let Some(tool) = source.get(name) {
            ro.register(Arc::clone(tool));
        }
    }
    Arc::new(ro)
}

pub struct SubagentExplorer {
    llm_override: Option<Arc<dyn LlmBackend>>,
    tools: Arc<ToolRegistry>,
    concurrency: Arc<Semaphore>,
}

impl SubagentExplorer {
    /// Create a `SubagentExplorer` with an explicit `LlmBackend` override.
    pub fn new(
        llm: Arc<dyn LlmBackend>,
        tools: Arc<ToolRegistry>,
        max_concurrency: usize,
    ) -> Self {
        Self {
            llm_override: Some(llm),
            tools: build_subagent_readonly_registry(&tools),
            concurrency: Arc::new(Semaphore::new(max_concurrency.clamp(1, 8))),
        }
    }

    /// Create a `SubagentExplorer` that reuses `base_ctx.llm` per invocation (inherits
    /// `TrackedLlmBackend` submission tracking & telemetry cleanly).
    pub fn from_tools(tools: Arc<ToolRegistry>, max_concurrency: usize) -> Self {
        Self {
            llm_override: None,
            tools: build_subagent_readonly_registry(&tools),
            concurrency: Arc::new(Semaphore::new(max_concurrency.clamp(1, 8))),
        }
    }

    /// Execute a bounded read-only exploration subagent.
    pub async fn explore(
        &self,
        req: SubagentExploreRequest,
        base_ctx: &ToolContext,
        cancel: CancellationToken,
    ) -> Result<SubagentExploreOutput, String> {
        let effective_depth = req.depth.max(base_ctx.subagent_depth);
        if effective_depth >= 1 {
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

        let started = Instant::now();
        let run_step_id = format!("subagent_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let short_obj: String = objective.chars().take(64).collect();
        let mut trace_entries: Vec<ProcessStepEntry> = Vec::new();
        let emit_sub_step = |status: ProcessStepStatus,
                             summary: Option<String>,
                             entries: &[ProcessStepEntry],
                             elapsed_ms: Option<u64>| {
            base_ctx.emit_progress(ProcessStep {
                id: run_step_id.clone(),
                kind: ProcessStepKind::Tool,
                status,
                round: None,
                tool: Some("subagent_explore".into()),
                title: format!("只读子代理探索 · {short_obj}"),
                summary,
                detail: None,
                entries: entries.to_vec(),
                args_preview: Some(short_obj.clone()),
                result_preview: None,
                elapsed_ms,
                approval_status: None,
                approval_risk: None,
                approval_wait_ms: None,
                approval_id: None,
                ts_ms: Some(Utc::now().timestamp_millis()),
            });
        };
        emit_sub_step(
            ProcessStepStatus::Running,
            Some("正在启动隔离只读上下文（SandboxMode::ReadOnly）".into()),
            &trace_entries,
            None,
        );

        let max_steps = req
            .max_steps
            .unwrap_or(SUBAGENT_DEFAULT_MAX_STEPS)
            .clamp(1, SUBAGENT_HARD_MAX_STEPS);

        // Enforce ReadOnly sandbox, depth=1 recursion barrier & read-only tool scope in child context
        let mut child_ctx = base_ctx.clone();
        child_ctx.sandbox_mode_override = Some(ShellSandboxMode::ReadOnly);
        child_ctx.enforce_tool_scope = true;
        child_ctx.authorized_tool_names = SUBAGENT_READ_ONLY_TOOLS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        child_ctx.authorized_master_tool_names = child_ctx.authorized_tool_names.clone();
        child_ctx.subagent_depth = effective_depth.saturating_add(1);
        child_ctx.checkpoint_store = None;
        child_ctx.progress_callback = None;
        child_ctx.cancel = cancel.clone();

        let llm: Arc<dyn LlmBackend> = self
            .llm_override
            .as_ref()
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::clone(&base_ctx.llm));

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
        let mut was_cancelled = false;

        for step in 1..=max_steps {
            if cancel.is_cancelled() {
                was_cancelled = true;
                break;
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
            let resp = match llm.make_request(&messages, &opts).await {
                Ok(r) => r,
                Err(an0_llm::LlmError::Cancelled) => {
                    was_cancelled = true;
                    break;
                }
                Err(e) => {
                    emit_sub_step(
                        ProcessStepStatus::Failed,
                        Some(format!("子代理 LLM 调用失败: {e}")),
                        &trace_entries,
                        Some(started.elapsed().as_millis() as u64),
                    );
                    return Err(format!("subagent LLM 调用失败: {e}"));
                }
            };

            if resp.tool_calls.is_empty() {
                final_text = resp.data.trim().to_string();
                break;
            }

            messages.push(ChatTurn::assistant_with_tool_calls(
                (!resp.data.trim().is_empty()).then(|| resp.data.clone()),
                resp.tool_calls.clone(),
                resp.reasoning_content.clone(),
            ));

            // Always pair EVERY tool_call with a matching tool_result even on mid-batch cancellation
            // so `verify_tool_pairing_invariant(&messages)` never breaks.
            for tc in &resp.tool_calls {
                if cancel.is_cancelled() {
                    was_cancelled = true;
                    messages.push(ChatTurn::tool_result(ToolResultBlock {
                        tool_call_id: tc.id.clone(),
                        tool_name: tc.name.clone(),
                        content: json!({ "ok": false, "cancelled": true, "error": "子代理已随父任务取消" })
                            .to_string(),
                        is_error: true,
                    }));
                    continue;
                }

                let (result_text, is_error, brief_summary) =
                    if !SUBAGENT_READ_ONLY_TOOLS.contains(&tc.name.as_str()) {
                        let msg = format!("只读子代理禁止调用工具 {}", tc.name);
                        (
                            json!({
                                "ok": false,
                                "code": "SUBAGENT_TOOL_FORBIDDEN",
                                "error": msg,
                            })
                            .to_string(),
                            true,
                            format!("已拦截非只读工具 {}", tc.name),
                        )
                    } else {
                        let args: Value =
                            serde_json::from_str(&tc.arguments_json).unwrap_or_else(|_| json!({}));
                        match self.tools.execute(&tc.name, args, &child_ctx).await {
                            Ok(out) => {
                                let ok = out.success && out.protocol.ok;
                                let summary = if ok {
                                    out.protocol.summary.clone()
                                } else {
                                    out.error
                                        .clone()
                                        .unwrap_or_else(|| out.protocol.summary.clone())
                                };
                                (
                                    serde_json::to_string(&out.data).unwrap_or_default(),
                                    !ok,
                                    summary,
                                )
                            }
                            Err(ToolError::Cancelled) => {
                                was_cancelled = true;
                                (
                                    json!({ "ok": false, "cancelled": true, "error": "已取消" })
                                        .to_string(),
                                    true,
                                    "已取消".to_string(),
                                )
                            }
                            Err(ToolError::Failed(err)) => (
                                json!({ "ok": false, "error": err }).to_string(),
                                true,
                                err,
                            ),
                        }
                    };

                let bounded: String = result_text.chars().take(6_000).collect();
                messages.push(ChatTurn::tool_result(ToolResultBlock {
                    tool_call_id: tc.id.clone(),
                    tool_name: tc.name.clone(),
                    content: bounded,
                    is_error,
                }));

                if trace_entries.len() < 12 {
                    trace_entries.push(ProcessStepEntry {
                        label: Some(format!("子步 {step} · {}", tc.name)),
                        content: brief_summary.chars().take(160).collect(),
                        mono: false,
                    });
                }
            }

            if was_cancelled {
                break;
            }
            emit_sub_step(
                ProcessStepStatus::Running,
                Some(format!("已完成第 {step}/{max_steps} 步只读探索")),
                &trace_entries,
                Some(started.elapsed().as_millis() as u64),
            );
        }

        let elapsed_ms = started.elapsed().as_millis() as u64;
        if was_cancelled {
            emit_sub_step(
                ProcessStepStatus::Rejected,
                Some(format!("子代理探索已随父任务取消（执行 {steps_used} 步）")),
                &trace_entries,
                Some(elapsed_ms),
            );
            return Ok(SubagentExploreOutput {
                ok: false,
                summary: "子代理探索已随父任务取消。".to_string(),
                steps_used,
                sandbox_mode: ShellSandboxMode::ReadOnly.as_str().to_string(),
                cancelled: true,
            });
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

        if trace_entries.len() < 14 {
            trace_entries.push(ProcessStepEntry {
                label: Some(format!("探索结论（共 {steps_used} 步）")),
                content: summary.chars().take(240).collect(),
                mono: false,
            });
        }
        emit_sub_step(
            ProcessStepStatus::Completed,
            Some(format!(
                "完成只读探索（{steps_used} 步 · {} 字结论）",
                summary.chars().count()
            )),
            &trace_entries,
            Some(elapsed_ms),
        );

        Ok(SubagentExploreOutput {
            ok: true,
            summary,
            steps_used,
            sandbox_mode: ShellSandboxMode::ReadOnly.as_str().to_string(),
            cancelled: false,
        })
    }
}

/// Native `Tool` wrapper exposing `subagent_explore` to admin main agents.
pub struct SubagentExploreTool {
    explorer: Arc<SubagentExplorer>,
}

impl SubagentExploreTool {
    pub fn new(explorer: Arc<SubagentExplorer>) -> Self {
        Self { explorer }
    }

    pub fn from_registry(source_registry: &ToolRegistry, max_concurrency: usize) -> Self {
        let ro = build_subagent_readonly_registry(source_registry);
        Self {
            explorer: Arc::new(SubagentExplorer::from_tools(ro, max_concurrency)),
        }
    }
}

/// Register `subagent_explore` into an admin `ToolRegistry` using an isolated read-only snapshot
/// of its read-only tools (zero `Arc` cycle, physically incapable of recursion or writes).
pub fn register_subagent_explore_tool(registry: &mut ToolRegistry, max_concurrency: usize) {
    let tool = SubagentExploreTool::from_registry(registry, max_concurrency);
    registry.register(Arc::new(tool));
}

#[async_trait]
impl Tool for SubagentExploreTool {
    fn name(&self) -> &str {
        "subagent_explore"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn default_risk(&self, _args: &Value) -> ToolRisk {
        ToolRisk::Low
    }

    fn description(&self) -> &str {
        "启动一个隔离上下文的只读探索子代理（SandboxMode::ReadOnly，最大深度 1），用于并行翻查代码、日志、事件与记忆并返回不超过 4000 字的精炼结论与行号引用。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "subagent_explore",
                "description": "委派只读探索子代理独立调研代码库/系统事件/记忆，返回精炼结论（<=4000 字）与关键文件路径行号，避免污染主上下文。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "objective": {
                            "type": "string",
                            "description": "清晰具体的只读调研目标（例如：定位某功能入口、排查日志错误链）"
                        },
                        "scope_hint": {
                            "type": "string",
                            "description": "可选，建议优先关注的目录或模块范围（如 crates/an0-agent）"
                        },
                        "max_steps": {
                            "type": "integer",
                            "description": "可选，子代理最大探索步数（1-12），默认 6"
                        }
                    },
                    "required": ["objective"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        if !ctx.config.get().models.features.agent_subagent_enabled {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "只读探索子代理未启用（agent_subagent_enabled = false）。"
            })));
        }
        if ctx.subagent_depth >= 1 {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "code": "SUBAGENT_RECURSION_FORBIDDEN",
                "error": "subagent_explore 禁止递归调用 (max_depth = 1)"
            })));
        }
        let objective = args
            .get("objective")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if objective.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少探索目标 objective。",
                "recoverable": true
            })));
        }
        let scope_hint = args
            .get("scope_hint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let max_steps = args
            .get("max_steps")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, SUBAGENT_HARD_MAX_STEPS));

        let req = SubagentExploreRequest {
            objective,
            scope_hint,
            max_steps,
            depth: ctx.subagent_depth,
        };
        match self.explorer.explore(req, ctx, ctx.cancel.clone()).await {
            Ok(out) => {
                if out.cancelled {
                    return Err(ToolError::Cancelled);
                }
                Ok(ToolRawResult::Json(json!({
                    "ok": out.ok,
                    "verified": out.ok,
                    "steps_used": out.steps_used,
                    "sandbox_mode": out.sandbox_mode,
                    "cancelled": out.cancelled,
                    "summary": out.summary,
                })))
            }
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": err,
                "recoverable": false,
            }))),
        }
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) == Some(true) {
            let steps = v.get("steps_used").and_then(Value::as_u64).unwrap_or(0);
            let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
            format!("【子代理只读探索结论（{steps} 步 · read_only）】\n{summary}")
        } else {
            format!(
                "【子代理探索失败】{}",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            )
        }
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
    use an0_tools::{
        ActiveGoalState, ChannelMask, DeliverablesTracker, JobRegistry, ObservedStateGate,
        TodoState,
    };
    use async_trait::async_trait;
    use dashmap::DashMap;
    use std::collections::{BTreeMap, HashSet};
    use std::sync::Mutex;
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
                let saw_blocked_err = messages.iter().any(|m| {
                    m.parts.iter().any(|p| match p {
                        ContentPart::ToolResult(r) => {
                            r.content.contains("SUBAGENT_TOOL_FORBIDDEN") && r.is_error
                        }
                        _ => false,
                    })
                });
                assert!(
                    saw_blocked_err,
                    "shell_exec must be rejected with is_error=true in subagent_explore"
                );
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

    fn make_test_ctx(dir: &TempDir, llm: Arc<dyn LlmBackend>) -> ToolContext {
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
        ToolContext {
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
            max_generated_image_bytes: 16 * 1024 * 1024,
            cancel: CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn subagent_enforces_no_recursion_readonly_progress_and_concise_summary() {
        let dir = TempDir::new().unwrap();
        let llm: Arc<dyn LlmBackend> = Arc::new(ScriptedSubagentLlm {
            calls: AtomicUsize::new(0),
        });
        let tools = Arc::new(an0_tools::build_core_tool_registry());
        let explorer = SubagentExplorer::new(Arc::clone(&llm), tools, 2);
        let mut ctx = make_test_ctx(&dir, llm);
        let captured_steps: Arc<Mutex<Vec<ProcessStep>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured_steps);
        ctx.progress_callback = Some(Arc::new(move |s| {
            cap_clone.lock().unwrap().push(s);
        }));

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

        // Normal depth = 0 blocks shell_exec (with is_error=true), emits progress steps, and caps summary <= 4000 chars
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

        {
            let steps = captured_steps.lock().unwrap();
            assert!(
                steps.len() >= 2,
                "must emit running + completed nested progress steps"
            );
            assert_eq!(steps.last().unwrap().status, ProcessStepStatus::Completed);
            assert_eq!(
                steps.last().unwrap().tool.as_deref(),
                Some("subagent_explore")
            );
        }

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
