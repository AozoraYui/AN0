use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use an0_config::ModelGroup;
use an0_llm::{
    ChatTurn, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse, StreamDeltaSink,
    ToolCallBlock, ToolChoice, ToolResultBlock, has_leaked_tool_call_protocol,
    sanitize_model_output,
};
use an0_net::{
    WebEvidenceState, WebResearchRequirements, build_web_research_requirements,
    update_web_evidence_state,
};
use an0_protocol::{
    ApprovalRisk, ApprovalStatus, ProcessStep, ProcessStepEntry, ProcessStepKind,
    ProcessStepStatus,
};
use an0_tools::{
    PresentedDeliverable, SkillCatalog, ToolContext, ToolError, ToolRegistry, ToolRisk,
    WorkspaceFileChange, head_tail_truncate,
};
use chrono::Utc;
use serde_json::{Value, json};
use tracing::{debug, info};

use crate::approval::{
    ApprovalMode, ApprovalRequester, evaluate_tool_approval_with_risk_override,
};
use crate::batch::{BatchToolCall, execute_tool_batch};
use crate::context::RuntimeContextTracker;
use crate::context_window::{
    BalancedStepCompactor, ContextWindowConfig, TokenEstimator, ToolResultPruner,
    is_context_overflow_error,
};
use crate::engine::{
    AgentProgressSink, FINAL_REPLY_RESERVE_MS, MAX_TOOL_RESULT_CHARS, TimeoutBudgetReader,
};
use crate::goal::{GoalManager, GoalPhase};
use crate::guards::{RepeatGuardAction, RepeatToolReminder};
use crate::intent::ToolCall;
use crate::policy::{PolicyDecision, PolicyProfile};
use crate::runtime::{
    OutcomeLedger, RoundObservation, ToolOutcomeEntry, agent_tool_call_key,
    find_pending_workspace_verification,
};

/// Optional context-budget hook (Stage C will plug `ToolResultPruner` + balanced compaction here).
pub type ContextBudgetHook = Arc<dyn Fn(&mut Vec<ChatTurn>, usize) + Send + Sync>;

pub struct NativeAgentRunInput {
    /// Initial cache-safe turns assembled by `RuntimeContextTracker`.
    pub initial_turns: Vec<ChatTurn>,
    /// Primary user prompt (used for policy checks and web evidence requirements).
    pub user_prompt: String,
    pub has_images: bool,
    pub allow_draw: bool,
    pub model_group: ModelGroup,
    pub max_tokens: u32,
    pub approval_mode: ApprovalMode,
    pub interactive_approval: bool,
    pub tool_context: ToolContext,
    pub approver: Option<Arc<dyn ApprovalRequester>>,
    pub progress: Option<Arc<dyn AgentProgressSink>>,
    pub timeout_budget: Option<Arc<dyn TimeoutBudgetReader>>,
    pub stream_delta: Option<StreamDeltaSink>,
    /// Optional explicit policy override; when `None`, resolved automatically via `PolicyProfile::resolve`.
    pub policy_override: Option<PolicyProfile>,
    /// Optional Stage C context pruner/compactor hook invoked before each LLM step.
    pub context_budget_hook: Option<ContextBudgetHook>,
    /// Optional explicit cap on ReAct steps (used by bounded autonomous runs like Triage=5 / Schedule=6).
    pub max_rounds_override: Option<usize>,
    /// Optional `GoalManager` for persisting multi-round Goal checkpoints & `TodoState` snapshots.
    pub goal_manager: Option<Arc<GoalManager>>,
    pub stage: String,
    pub suppress_error_details: bool,
}

#[derive(Debug, Clone)]
pub struct NativeAgentRunOutput {
    /// Clean final assistant response text (from the final wrap-up step).
    pub final_text: String,
    /// Last LLM response metadata (model_id, provider_id, finish_reason, usage).
    pub last_response: Option<LlmResponse>,
    /// Ordered tool execution ledger entries across all steps.
    pub outcomes: Vec<ToolOutcomeEntry>,
    pub successful_tool_count: usize,
    pub has_incomplete_outcomes: bool,
    pub has_successful_profile_update: bool,
    pub pending_mandatory_verification: bool,
    pub web_research_used: bool,
    pub web_evidence_state: WebEvidenceState,
    pub web_research_requirements: WebResearchRequirements,
    pub steps_executed: usize,
    pub llm_calls: usize,
    pub policy_profile: PolicyProfile,
    pub final_status: String,
    /// End-of-turn workspace file changes tracked across `workspace_patch`/`workspace_write`/`apply_patch`.
    pub workspace_changes: Vec<WorkspaceFileChange>,
    /// Deliverables explicitly declared via `present_file`.
    pub presented_deliverables: Vec<PresentedDeliverable>,
    /// Turn checkpoint ID recorded on disk when workspace files were mutated in this turn
    /// (suitable for `workspace_undo({ turn_id })`).
    pub checkpoint_turn_id: Option<String>,
    /// Full message transcript (useful for replay assertions & debugging).
    pub final_messages: Vec<ChatTurn>,
}

pub struct NativeAgentEngine {
    registry: Arc<ToolRegistry>,
    skills: Arc<SkillCatalog>,
}

fn map_protocol_risk(risk: ToolRisk) -> ApprovalRisk {
    match risk {
        ToolRisk::Low => ApprovalRisk::Low,
        ToolRisk::Medium => ApprovalRisk::Medium,
        ToolRisk::High => ApprovalRisk::High,
    }
}

#[allow(clippy::too_many_arguments)]
fn mk_step(
    id: impl Into<String>,
    kind: ProcessStepKind,
    status: ProcessStepStatus,
    round: Option<u32>,
    tool: Option<String>,
    title: impl Into<String>,
    summary: Option<String>,
    entries: Vec<ProcessStepEntry>,
    elapsed_ms: Option<u64>,
) -> ProcessStep {
    ProcessStep {
        id: id.into(),
        kind,
        status,
        round,
        tool,
        title: title.into(),
        summary,
        detail: None,
        entries,
        args_preview: None,
        result_preview: None,
        elapsed_ms,
        approval_status: None,
        approval_risk: None,
        approval_wait_ms: None,
        approval_id: None,
        ts_ms: Some(Utc::now().timestamp_millis()),
    }
}

fn format_tool_args_preview(args: &Value) -> String {
    let raw = args.to_string();
    if raw.chars().count() <= 240 {
        raw
    } else {
        format!("{}...", raw.chars().take(240).collect::<String>())
    }
}

fn parse_tool_arguments(raw_json: &str) -> Result<Value, String> {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => Ok(Value::Object(map)),
        Ok(other) => Err(format!(
            "工具参数必须是 JSON 对象，实际收到: {}",
            other.to_string().chars().take(200).collect::<String>()
        )),
        Err(err) => Err(format!(
            "工具参数 JSON 解析失败: {err}（原始片段：{}）",
            trimmed.chars().take(200).collect::<String>()
        )),
    }
}

impl NativeAgentEngine {
    pub fn new(registry: Arc<ToolRegistry>, skills: Arc<SkillCatalog>) -> Self {
        Self { registry, skills }
    }

    pub fn registry(&self) -> &Arc<ToolRegistry> {
        &self.registry
    }

    pub fn skills(&self) -> &Arc<SkillCatalog> {
        &self.skills
    }

    fn emit(sink: &Option<Arc<dyn AgentProgressSink>>, step: ProcessStep) {
        if let Some(s) = sink {
            s.emit(step);
        }
    }

    /// Run a single-loop Native Function Calling ReAct session.
    pub async fn run(&self, input: NativeAgentRunInput) -> Result<NativeAgentRunOutput, LlmError> {
        let cfg = input.tool_context.config.get();
        let f = &cfg.models.features;
        let cfg_max_rounds = if f.agent_loop_max_rounds == 0 {
            12
        } else {
            f.agent_loop_max_rounds
        };
        let max_rounds = input
            .max_rounds_override
            .map(|n| n.clamp(1, 64))
            .unwrap_or(cfg_max_rounds);
        let max_tool_calls = if f.agent_max_tool_calls == 0 {
            64
        } else {
            f.agent_max_tool_calls
        };
        let max_parallel = f.agent_max_parallel_tool_calls.clamp(1, 16);
        let inline_max_chars = f.agent_spill_inline_chars.clamp(2_000, MAX_TOOL_RESULT_CHARS);

        let policy = input.policy_override.unwrap_or_else(|| {
            PolicyProfile::resolve(&input.tool_context, f.agent_admin_unrestricted_readonly)
        });
        let visible_tool_names = policy.visible_tools(
            &self.registry,
            &cfg,
            &input.tool_context,
            input.allow_draw,
        );
        let allowed_set: HashSet<String> = visible_tool_names.iter().cloned().collect();
        let tool_schemas = self.registry.get_function_schemas_for(&visible_tool_names);

        let mut ctx = input.tool_context;
        // Bridge live progress sink into ToolContext so nested tools (e.g. `subagent_explore`)
        // emit structured `ProcessStep` updates directly to the parent progress stream.
        if ctx.progress_callback.is_none()
            && let Some(ref sink) = input.progress
        {
            let sink_c = Arc::clone(sink);
            ctx.progress_callback = Some(Arc::new(move |step| sink_c.emit(step)));
        }

        // Initialize session-scoped SpillStore so oversized tool results spill safely.
        if ctx.spill_store.is_none() {
            let store = an0_tools::SpillStore::from_data_dir(
                &ctx.paths.data_dir,
                f.agent_spill_max_age_hours,
            );
            let scope_id = if ctx.request_id.trim().is_empty() {
                "native-session"
            } else {
                ctx.request_id.trim()
            };
            if let Ok(session_dir) = store.ensure_session_dir(&ctx.user_id, scope_id) {
                ctx.allowed_read_only_roots.push(session_dir);
            }
            ctx.spill_store = Some(Arc::new(store));
        }

        // Configure server-side tool scope for ToolRegistry::execute defense-in-depth.
        ctx.enforce_tool_scope = true;
        ctx.authorized_tool_names = allowed_set.clone();
        if ctx.is_mobile() && ctx.mobile_admin {
            ctx.authorized_master_tool_names = allowed_set.clone();
        }

        let mut messages = input.initial_turns;
        let goal_manager = input.goal_manager.clone();
        let mut pre_bound_goal_advanced = false;
        if let (Some(goal_id), Some(gm)) = (ctx.active_goal.current(), goal_manager.as_ref())
            && let Ok(Some(goal_row)) = gm.get_goal(&goal_id).await
            && GoalPhase::parse(&goal_row.goal_phase) == GoalPhase::Active
        {
            if let Some(ref plan_raw) = goal_row.plan_json
                && ctx.todo_state.snapshot().0.is_empty()
            {
                let _ = ctx.todo_state.restore_from_plan_json(plan_raw);
            }
            if let Ok(advanced) = gm.begin_next_round(&goal_row, None).await {
                pre_bound_goal_advanced = true;
                if GoalPhase::parse(&advanced.goal_phase) == GoalPhase::Blocked {
                    let msg = advanced
                        .blocked_reason_message
                        .unwrap_or_else(|| "达到 Goal 最大轮次上限，已安全中止".into());
                    return Ok(NativeAgentRunOutput {
                        final_text: format!("目标 `{}` 已达到最大轮次上限并安全中止：{msg}", advanced.task_id),
                        last_response: None,
                        outcomes: Vec::new(),
                        successful_tool_count: 0,
                        has_incomplete_outcomes: true,
                        has_successful_profile_update: false,
                        pending_mandatory_verification: false,
                        web_research_used: false,
                        web_evidence_state: WebEvidenceState::default(),
                        web_research_requirements: build_web_research_requirements(&input.user_prompt),
                        steps_executed: 0,
                        llm_calls: 0,
                        policy_profile: policy,
                        final_status: "blocked_max_goal_rounds".into(),
                        workspace_changes: Vec::new(),
                        presented_deliverables: Vec::new(),
                        checkpoint_turn_id: None,
                        final_messages: messages,
                    });
                }
            }
        }
        let frozen_prefix_len = messages.len();
        let ctx_window_cfg = ContextWindowConfig {
            soft_limit_tokens: f.agent_context_soft_limit_tokens,
            keep_recent_steps: f.agent_prune_keep_recent_steps,
            prune_tool_result_chars: f.agent_prune_tool_result_chars,
            max_overflow_retries: 2,
            compactor_model_group: f.agent_verifier_model_group.unwrap_or(ModelGroup::Flash),
        };
        let mut overflow_retries_used = 0usize;
        let mut ledger = OutcomeLedger::default();
        let mut observations: Vec<RoundObservation> = Vec::new();
        let mut seen_tool_calls: HashSet<String> = HashSet::new();
        let mut repeat_guard = RepeatToolReminder::new(
            f.agent_repeat_warn_threshold,
            f.agent_repeat_abort_threshold,
        );
        let web_requirements = build_web_research_requirements(&input.user_prompt);
        let mut web_state = WebEvidenceState::default();
        let mut web_research_used = false;
        let mut total_tool_calls = 0usize;
        let mut llm_calls = 0usize;
        let mut steps_executed = 0usize;
        let mut auto_verify_runs = 0usize;
        const MAX_AUTO_VERIFY_RUNS: usize = 4;
        let mut last_response: Option<LlmResponse> = None;
        let mut final_text = String::new();
        let mut final_status = "completed".to_string();
        let mut force_wrap_up = false;

        info!(
            stage = %input.stage,
            policy = ?policy,
            visible_tools = visible_tool_names.len(),
            max_rounds,
            "starting native ReAct loop"
        );

        for step in 1..=max_rounds {
            if ctx.cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            steps_executed = step;
            ctx.todo_step_counter.store(step, Ordering::Relaxed);

            // Check final-reply time budget reserve (aligned with legacy: min(120s, total / 4)).
            let budget_low = input.timeout_budget.as_ref().is_some_and(|b| {
                let total_ms = b.total_budget_ms();
                let reserve_ms = if total_ms > 0 {
                    FINAL_REPLY_RESERVE_MS.min(total_ms / 4)
                } else {
                    FINAL_REPLY_RESERVE_MS
                };
                b.remaining_ms().is_some_and(|rem| rem <= reserve_ms)
            });
            if budget_low && !force_wrap_up {
                force_wrap_up = true;
                if let Some(rem_turn) = RuntimeContextTracker::format_step_reminder(&[
                    "剩余时间预算不足（已进入 120s 收口保留区），本步已停止开放新工具调用。请基于已获取的客观证据直接输出清晰、完整的最终答复。".to_string(),
                ]) {
                    messages.push(rem_turn);
                }
            }

            // Last round or tool-call cap reached -> force wrap-up with empty tools.
            let is_wrap_up_step = force_wrap_up
                || step == max_rounds
                || total_tool_calls >= max_tool_calls
                || tool_schemas.is_empty();

            if let Some(ref hook) = input.context_budget_hook {
                hook(&mut messages, step);
            }

            // Stage C.1: Pre-flight deterministic pruning + balanced compaction when over soft token budget.
            let est_tokens = TokenEstimator::estimate_messages_tokens(&messages);
            if est_tokens > ctx_window_cfg.soft_limit_tokens {
                let prune_rep = ToolResultPruner::prune(
                    &mut messages,
                    frozen_prefix_len,
                    ctx_window_cfg.keep_recent_steps,
                    ctx_window_cfg.prune_tool_result_chars,
                );
                if prune_rep.pruned_count > 0 {
                    info!(
                        step,
                        pruned = prune_rep.pruned_count,
                        chars_saved = prune_rep.chars_saved,
                        tokens_before = prune_rep.tokens_before,
                        tokens_after = prune_rep.tokens_after,
                        "Stage C.1 deterministic ToolResultPruner trimmed old tool results"
                    );
                }
                if prune_rep.tokens_after > ctx_window_cfg.soft_limit_tokens {
                    let cmp_rep = BalancedStepCompactor::compact(
                        &mut messages,
                        frozen_prefix_len,
                        ctx_window_cfg.keep_recent_steps,
                        ctx.llm.as_ref(),
                        ctx_window_cfg.compactor_model_group,
                        &format!("{}_s{step}", input.stage),
                        ctx.cancel.clone(),
                    )
                    .await;
                    if cmp_rep.compacted {
                        info!(
                            step,
                            steps_compacted = cmp_rep.steps_compacted,
                            used_llm = cmp_rep.used_llm_summary,
                            tokens_before = cmp_rep.tokens_before,
                            tokens_after = cmp_rep.tokens_after,
                            "Stage C.1 BalancedStepCompactor compacted earlier atomic steps"
                        );
                    }
                }
            }

            let req_tools = if is_wrap_up_step {
                Vec::new()
            } else {
                tool_schemas.clone()
            };
            let tool_choice = (!req_tools.is_empty()).then_some(ToolChoice::Auto);
            let parallel_tool_calls = (!req_tools.is_empty()).then_some(true);

            let resp = loop {
                let req_opts = LlmRequestOptions {
                    request_type: LlmRequestType::Chat,
                    model_group: input.model_group,
                    max_tokens: input.max_tokens,
                    stage: format!("{}_s{step}", input.stage),
                    request_id: Some(ctx.request_id.clone()),
                    suppress_error_details: input.suppress_error_details,
                    stream_delta: input.stream_delta.clone(),
                    tools: req_tools.clone(),
                    tool_choice: tool_choice.clone(),
                    parallel_tool_calls,
                    cancel: ctx.cancel.clone(),
                    ..Default::default()
                };
                match ctx.llm.make_request(&messages, &req_opts).await {
                    Ok(r) => break r,
                    Err(err)
                        if is_context_overflow_error(&err)
                            && overflow_retries_used < ctx_window_cfg.max_overflow_retries =>
                    {
                        overflow_retries_used += 1;
                        let prune_rep = ToolResultPruner::prune(
                            &mut messages,
                            frozen_prefix_len,
                            ctx_window_cfg.keep_recent_steps.min(1),
                            ctx_window_cfg.prune_tool_result_chars.min(1_500),
                        );
                        let cmp_rep = BalancedStepCompactor::compact(
                            &mut messages,
                            frozen_prefix_len,
                            ctx_window_cfg.keep_recent_steps.min(1),
                            ctx.llm.as_ref(),
                            ctx_window_cfg.compactor_model_group,
                            &format!("{}_s{step}_overflow{overflow_retries_used}", input.stage),
                            ctx.cancel.clone(),
                        )
                        .await;
                        if prune_rep.pruned_count == 0 && !cmp_rep.compacted {
                            return Err(err);
                        }
                        info!(
                            step,
                            attempt = overflow_retries_used,
                            pruned = prune_rep.pruned_count,
                            compacted_steps = cmp_rep.steps_compacted,
                            "Stage C.1 context overflow self-healing succeeded; retrying step transparently"
                        );
                    }
                    Err(err) => return Err(err),
                }
            };
            llm_calls += 1;

            let assistant_text = resp.data.clone();
            let tool_calls = resp.tool_calls.clone();
            let reasoning_content = resp.reasoning_content.clone();
            last_response = Some(resp);

            // Append assistant turn preserving tool_calls + reasoning_content + provider_extra
            // for same-turn continuity.
            messages.push(ChatTurn::assistant_with_tool_calls(
                (!assistant_text.is_empty()).then_some(assistant_text.clone()),
                tool_calls.clone(),
                reasoning_content,
            ));

            // Case 1: Model emitted no tool calls -> check mandatory workspace_verify (supports multi-file edits), then finish.
            if tool_calls.is_empty() {
                let pending_verify =
                    find_pending_workspace_verification(&observations, &seen_tool_calls);
                if let Some(pending) = pending_verify
                    && auto_verify_runs < MAX_AUTO_VERIFY_RUNS
                    && !is_wrap_up_step
                    && !budget_low
                    && allowed_set.contains("workspace_verify")
                    && step < max_rounds
                {
                    auto_verify_runs += 1;
                    let verify_call = pending.call.clone();
                    let verify_path = verify_call
                        .args
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    seen_tool_calls.insert(agent_tool_call_key(&verify_call));
                    let v_step_id = format!("native_auto_verify_s{step}");
                    Self::emit(
                        &input.progress,
                        mk_step(
                            &v_step_id,
                            ProcessStepKind::Tool,
                            ProcessStepStatus::Running,
                            Some(step as u32),
                            Some("workspace_verify".into()),
                            "自动校验工作区改动",
                            Some(format!("校验 {verify_path}")),
                            Vec::new(),
                            None,
                        ),
                    );
                    let v_started = Instant::now();
                    let v_res = self
                        .registry
                        .execute("workspace_verify", verify_call.args.clone(), &ctx)
                        .await;
                    let v_ms = v_started.elapsed().as_millis() as u64;
                    let (v_ok, v_summary, v_content) = match v_res {
                        Ok(out) => {
                            let ok = out.success && out.protocol.ok;
                            let s = out.protocol.summary.clone();
                            let c = head_tail_truncate(
                                &out.formatted,
                                inline_max_chars,
                                "\n...[已截断]...\n",
                            );
                            observations.push(RoundObservation {
                                round: step,
                                tool: "workspace_verify".into(),
                                args: verify_call.args.clone(),
                                status: if ok { "ok".into() } else { "tool_failed".into() },
                                protocol: out.protocol.clone(),
                                text: out.formatted.clone(),
                                data: out.data.clone(),
                            });
                            (ok, s, c)
                        }
                        Err(e) => (
                            false,
                            format!("校验异常: {e}"),
                            format!("workspace_verify error: {e}"),
                        ),
                    };
                    ledger.record(
                        &verify_call,
                        if v_ok { "succeeded" } else { "failed" },
                        &v_summary,
                    );
                    Self::emit(
                        &input.progress,
                        mk_step(
                            &v_step_id,
                            ProcessStepKind::Tool,
                            if v_ok {
                                ProcessStepStatus::Completed
                            } else {
                                ProcessStepStatus::Failed
                            },
                            Some(step as u32),
                            Some("workspace_verify".into()),
                            if v_ok {
                                "自动校验通过"
                            } else {
                                "自动校验发现问题"
                            },
                            Some(v_summary.clone()),
                            Vec::new(),
                            Some(v_ms),
                        ),
                    );
                    if let Some(ref sink) = input.stream_delta
                        && !assistant_text.trim().is_empty()
                    {
                        sink.emit("\n\n");
                    }
                    if let Some(rem) = RuntimeContextTracker::format_step_reminder(&[format!(
                        "服务端在收口前已自动对已修改文件 `{}` 执行 `workspace_verify`（结果：{}）：\n{}\n请根据校验结果决定是否需要修复，或给出最终总结。",
                        verify_path,
                        if v_ok { "通过" } else { "失败/告警" },
                        v_content
                    )]) {
                        messages.push(rem);
                    }
                    continue;
                }

                // Lightweight output check (empty or leaked tool protocol).
                let sanitized = sanitize_model_output(&assistant_text, true);
                if (sanitized.trim().is_empty() || has_leaked_tool_call_protocol(&sanitized, false))
                    && step < max_rounds
                    && !force_wrap_up
                {
                    force_wrap_up = true;
                    if let Some(rem) = RuntimeContextTracker::format_step_reminder(&[
                        "上一条回复为空或包含内部工具协议文本，请直接输出面向用户的清晰最终答复，不要输出工具调用 JSON 或内部标签。".to_string(),
                    ]) {
                        messages.push(rem);
                    }
                    continue;
                }

                final_text = sanitized;
                if budget_low {
                    final_status = "wrapped_up_budget".to_string();
                } else if force_wrap_up && final_status == "completed" {
                    final_status = "wrapped_up".to_string();
                }
                break;
            }

            // Case 2: Model emitted native tool_calls.
            // If assistant also streamed transition text alongside tool_calls, emit "\n\n" separator
            // so AN0-APP's live stream draft stays readable while final chat.done.text remains clean.
            if !assistant_text.trim().is_empty()
                && let Some(ref sink) = input.stream_delta
            {
                sink.emit("\n\n");
            }

            let plan_names: Vec<&str> = tool_calls.iter().map(|tc| tc.name.as_str()).collect();
            let mut plan_entries = vec![ProcessStepEntry {
                label: Some("计划调用".into()),
                content: plan_names.join(", "),
                mono: true,
            }];
            if !assistant_text.trim().is_empty() {
                plan_entries.push(ProcessStepEntry {
                    label: Some("过渡说明".into()),
                    content: assistant_text.trim().chars().take(400).collect(),
                    mono: false,
                });
            }
            Self::emit(
                &input.progress,
                mk_step(
                    format!("native_plan_s{step}"),
                    ProcessStepKind::Plan,
                    ProcessStepStatus::Completed,
                    Some(step as u32),
                    None,
                    format!("第 {step} 步 · 调用 {} 个工具", tool_calls.len()),
                    Some(plan_names.join(", ")),
                    plan_entries,
                    None,
                ),
            );

            // Pre-flight each tool call: parse JSON args -> policy guard -> repeat guard -> approval.
            #[derive(Clone, Default)]
            struct StepApprovalMeta {
                status: Option<ApprovalStatus>,
                risk: Option<ApprovalRisk>,
                wait_ms: Option<u64>,
                approval_id: Option<String>,
                args_preview: Option<String>,
            }
            let mut pre_results: HashMap<usize, ToolResultBlock> = HashMap::new();
            let mut batch_calls: Vec<BatchToolCall> = Vec::new();
            let mut call_meta: HashMap<usize, (ToolCallBlock, Value, StepApprovalMeta)> =
                HashMap::new();
            let mut step_reminders: Vec<String> = Vec::new();
            let mut hit_hard_abort = false;
            let mut approved_private_origins_added: Vec<String> = Vec::new();

            for (idx, tc) in tool_calls.iter().enumerate() {
                if total_tool_calls >= max_tool_calls {
                    pre_results.insert(
                        idx,
                        ToolResultBlock {
                            tool_call_id: tc.id.clone(),
                            tool_name: tc.name.clone(),
                            content: format!(
                                "已达到本轮最大工具调用次数上限（{max_tool_calls}），请基于已有结果直接收口回复。"
                            ),
                            is_error: true,
                        },
                    );
                    force_wrap_up = true;
                    continue;
                }

                // 1. Parse JSON arguments; malformed JSON becomes a diagnostic tool error so model self-heals.
                let parsed_args = match parse_tool_arguments(&tc.arguments_json) {
                    Ok(v) => v,
                    Err(err_msg) => {
                        let invalid_call = ToolCall {
                            name: tc.name.clone(),
                            args: json!({}),
                        };
                        ledger.record(&invalid_call, "failed", &err_msg);
                        pre_results.insert(
                            idx,
                            ToolResultBlock {
                                tool_call_id: tc.id.clone(),
                                tool_name: tc.name.clone(),
                                content: err_msg,
                                is_error: true,
                            },
                        );
                        continue;
                    }
                };

                // 2. PolicyProfile evaluation
                let call_obj = ToolCall {
                    name: tc.name.clone(),
                    args: parsed_args.clone(),
                };
                if let PolicyDecision::Block { status, reason } = policy.evaluate_tool_call(
                    &call_obj,
                    &input.user_prompt,
                    input.has_images,
                    &self.registry,
                    &ctx,
                    input.allow_draw,
                    &allowed_set,
                ) {
                    ledger.record(&call_obj, "blocked", &reason);
                    Self::emit(
                        &input.progress,
                        mk_step(
                            format!("native_tool_s{step}_{idx}"),
                            ProcessStepKind::Tool,
                            ProcessStepStatus::Rejected,
                            Some(step as u32),
                            Some(tc.name.clone()),
                            format!("策略拦截：{}", tc.name),
                            Some(reason.clone()),
                            Vec::new(),
                            None,
                        ),
                    );
                    pre_results.insert(
                        idx,
                        ToolResultBlock {
                            tool_call_id: tc.id.clone(),
                            tool_name: tc.name.clone(),
                            content: format!("策略拦截 ({status}): {reason}"),
                            is_error: true,
                        },
                    );
                    continue;
                }

                // 3. RepeatToolReminder check
                match repeat_guard.record(&tc.name, &parsed_args) {
                    RepeatGuardAction::Allow => {}
                    RepeatGuardAction::GentleReminder(msg)
                    | RepeatGuardAction::DetailedWarning(msg) => {
                        step_reminders.push(msg);
                    }
                    RepeatGuardAction::HardAbort(msg) => {
                        step_reminders.push(msg.clone());
                        hit_hard_abort = true;
                        force_wrap_up = true;
                        final_status = "aborted_repeat_loop".to_string();
                        ledger.record(&call_obj, "blocked", "重复调用熔断");
                        pre_results.insert(
                            idx,
                            ToolResultBlock {
                                tool_call_id: tc.id.clone(),
                                tool_name: tc.name.clone(),
                                content: msg,
                                is_error: true,
                            },
                        );
                        continue;
                    }
                }

                // 4. Interactive approval evaluation (respects tool-declared `default_risk`, e.g. read-only MCP whitelist)
                let turn_approved_set: HashSet<String> =
                    ctx.approved_private_origins.iter().cloned().collect();
                let declared_risk = self
                    .registry
                    .get(&tc.name)
                    .map(|t| t.default_risk(&parsed_args));
                let eval = evaluate_tool_approval_with_risk_override(
                    &tc.name,
                    &parsed_args,
                    declared_risk,
                    input.approval_mode,
                    &input.user_prompt,
                    &cfg.models.features.web_fetch_allowed_private_origins,
                    &turn_approved_set,
                    &ctx.paths,
                );
                let mut force_exclusive = !self
                    .registry
                    .get(&tc.name)
                    .is_some_and(|t| t.is_concurrency_safe(&parsed_args));

                let mut apr_meta = StepApprovalMeta {
                    args_preview: Some(eval.preview.clone()),
                    ..Default::default()
                };
                if eval.needs_approval {
                    force_exclusive = true;
                    let step_id = format!("native_tool_s{step}_{idx}");
                    let mut waiting = mk_step(
                        &step_id,
                        ProcessStepKind::Tool,
                        ProcessStepStatus::WaitingApproval,
                        Some(step as u32),
                        Some(tc.name.clone()),
                        format!("等待审批：{}", eval.title),
                        Some(eval.reason.clone()),
                        Vec::new(),
                        None,
                    );
                    waiting.approval_status = Some(ApprovalStatus::Pending);
                    waiting.approval_risk = Some(map_protocol_risk(eval.risk));
                    waiting.args_preview = Some(eval.preview.clone());
                    Self::emit(&input.progress, waiting);

                    let decision = if input.interactive_approval
                        && let Some(ref approver) = input.approver
                    {
                        approver
                            .request_approval(&tc.name, &parsed_args, &eval, step, idx)
                            .await
                    } else {
                        crate::approval::ApprovalDecision {
                            approved: false,
                            decision: "no_approver".into(),
                            approval_id: None,
                            wait_ms: Some(0),
                            error: Some("当前会话不支持交互式审批，已拒绝该高风险操作。".into()),
                        }
                    };

                    if ctx.cancel.is_cancelled() || decision.decision == "cancelled" {
                        return Err(LlmError::Cancelled);
                    }

                    let proto_status = if decision.approved {
                        ApprovalStatus::Approved
                    } else if decision.decision == "timeout" {
                        ApprovalStatus::Timeout
                    } else {
                        ApprovalStatus::Rejected
                    };
                    let proto_risk = map_protocol_risk(eval.risk);

                    apr_meta.status = Some(proto_status);
                    apr_meta.risk = Some(proto_risk);
                    apr_meta.wait_ms = decision.wait_ms;
                    apr_meta.approval_id = decision.approval_id.clone();

                    if !decision.approved {
                        let mut resolved = mk_step(
                            &step_id,
                            ProcessStepKind::Tool,
                            if decision.decision == "timeout" {
                                ProcessStepStatus::Timeout
                            } else {
                                ProcessStepStatus::Rejected
                            },
                            Some(step as u32),
                            Some(tc.name.clone()),
                            format!("未批准：{}", eval.title),
                            decision.error.clone().or_else(|| Some(decision.decision.clone())),
                            Vec::new(),
                            decision.wait_ms,
                        );
                        resolved.approval_status = Some(proto_status);
                        resolved.approval_risk = Some(proto_risk);
                        resolved.approval_wait_ms = decision.wait_ms;
                        resolved.approval_id = decision.approval_id.clone();
                        resolved.args_preview = Some(eval.preview.clone());
                        Self::emit(&input.progress, resolved);

                        let err_txt = decision
                            .error
                            .unwrap_or_else(|| format!("审批未通过（{}）", decision.decision));
                        ledger.record(&call_obj, "blocked", &err_txt);
                        step_reminders.push(format!(
                            "管理员未批准 `{}`（原因：{}），请勿重复请求相同被拒操作，应告知用户或改用更安全的方案。",
                            tc.name, err_txt
                        ));
                        pre_results.insert(
                            idx,
                            ToolResultBlock {
                                tool_call_id: tc.id.clone(),
                                tool_name: tc.name.clone(),
                                content: format!("审批未通过: {err_txt}"),
                                is_error: true,
                            },
                        );
                        continue;
                    }

                    if let Some(origin) = eval.approved_private_origin {
                        approved_private_origins_added.push(origin);
                    }
                }

                total_tool_calls += 1;
                seen_tool_calls.insert(agent_tool_call_key(&call_obj));
                call_meta.insert(idx, (tc.clone(), parsed_args.clone(), apr_meta));
                batch_calls.push(BatchToolCall {
                    index: idx,
                    tool_name: tc.name.clone(),
                    args: parsed_args,
                    force_exclusive,
                });
            }

            if !approved_private_origins_added.is_empty() {
                for origin in approved_private_origins_added {
                    if !ctx.approved_private_origins.contains(&origin) {
                        ctx.approved_private_origins.push(origin);
                    }
                }
            }

            // Execute approved batch via parallel pool + exclusive barrier
            if !batch_calls.is_empty() {
                let apr_lookup: Arc<HashMap<usize, StepApprovalMeta>> = Arc::new(
                    call_meta
                        .iter()
                        .map(|(&idx, (_, _, meta))| (idx, meta.clone()))
                        .collect(),
                );
                let apr_for_start = Arc::clone(&apr_lookup);
                let apr_for_done = Arc::clone(&apr_lookup);
                let progress_start = input.progress.clone();
                let progress_done = input.progress.clone();
                let outcomes = execute_tool_batch(
                    Arc::clone(&self.registry),
                    &ctx,
                    batch_calls,
                    max_parallel,
                    move |call| {
                        let mut st = mk_step(
                            format!("native_tool_s{step}_{}", call.index),
                            ProcessStepKind::Tool,
                            ProcessStepStatus::Running,
                            Some(step as u32),
                            Some(call.tool_name.clone()),
                            format!("正在执行 {}", call.tool_name),
                            None,
                            Vec::new(),
                            None,
                        );
                        if let Some(meta) = apr_for_start.get(&call.index) {
                            st.approval_status = meta.status;
                            st.approval_risk = meta.risk;
                            st.approval_wait_ms = meta.wait_ms;
                            st.approval_id = meta.approval_id.clone();
                            st.args_preview = meta
                                .args_preview
                                .clone()
                                .or_else(|| Some(format_tool_args_preview(&call.args)));
                        } else {
                            st.args_preview = Some(format_tool_args_preview(&call.args));
                        }
                        Self::emit(&progress_start, st);
                    },
                    move |out| {
                        let (status, summary, preview, elapsed_ms) = match &out.result {
                            Ok(res) => (
                                if res.success && res.protocol.ok {
                                    ProcessStepStatus::Completed
                                } else {
                                    ProcessStepStatus::Failed
                                },
                                res.protocol.summary.clone(),
                                res.formatted.clone(),
                                Some(res.protocol.metrics.elapsed_ms),
                            ),
                            Err(ToolError::Cancelled) => (
                                ProcessStepStatus::Rejected,
                                "已取消".into(),
                                "已取消".into(),
                                None,
                            ),
                            Err(ToolError::Failed(e)) => {
                                (ProcessStepStatus::Failed, e.clone(), e.clone(), None)
                            }
                        };
                        let mut st = mk_step(
                            format!("native_tool_s{step}_{}", out.index),
                            ProcessStepKind::Tool,
                            status,
                            Some(step as u32),
                            Some(out.tool_name.clone()),
                            format!("完成 {}", out.tool_name),
                            Some(summary),
                            Vec::new(),
                            elapsed_ms,
                        );
                        if let Some(meta) = apr_for_done.get(&out.index) {
                            st.approval_status = meta.status;
                            st.approval_risk = meta.risk;
                            st.approval_wait_ms = meta.wait_ms;
                            st.approval_id = meta.approval_id.clone();
                            st.args_preview = meta.args_preview.clone();
                        }
                        st.result_preview = Some(preview);
                        Self::emit(&progress_done, st);
                    },
                )
                .await;

                for out in outcomes {
                    let Some((tc, args, _)) = call_meta.get(&out.index) else {
                        continue;
                    };
                    let call_obj = ToolCall {
                        name: tc.name.clone(),
                        args: args.clone(),
                    };
                    match out.result {
                        Ok(exec_out) => {
                            let ok = exec_out.success && exec_out.protocol.ok;
                            let is_err = !ok;
                            if matches!(tc.name.as_str(), "web_search" | "web_fetch") {
                                web_research_used = true;
                                web_state =
                                    update_web_evidence_state(&web_state, &tc.name, &exec_out.data);
                            }
                            observations.push(RoundObservation {
                                round: step,
                                tool: tc.name.clone(),
                                args: args.clone(),
                                status: if ok { "ok".into() } else { "tool_failed".into() },
                                protocol: exec_out.protocol.clone(),
                                text: exec_out.formatted.clone(),
                                data: exec_out.data.clone(),
                            });
                            ledger.record(
                                &call_obj,
                                if ok { "succeeded" } else { "failed" },
                                &exec_out.protocol.summary,
                            );
                            let bounded = head_tail_truncate(
                                &exec_out.formatted,
                                inline_max_chars,
                                "\n...[已截断]...\n",
                            );
                            if tc.name == "todo_write" && ok {
                                Self::emit(
                                    &input.progress,
                                    mk_step(
                                        format!("native_todo_s{step}_{}", out.index),
                                        ProcessStepKind::Notice,
                                        ProcessStepStatus::Info,
                                        Some(step as u32),
                                        Some("todo_write".into()),
                                        format!(
                                            "任务清单 · {}",
                                            ctx.todo_state.format_summary()
                                        ),
                                        Some(exec_out.protocol.summary.clone()),
                                        Vec::new(),
                                        None,
                                    ),
                                );
                            }
                            pre_results.insert(
                                out.index,
                                ToolResultBlock {
                                    tool_call_id: tc.id.clone(),
                                    tool_name: tc.name.clone(),
                                    content: bounded,
                                    is_error: is_err,
                                },
                            );
                        }
                        Err(ToolError::Cancelled) => {
                            return Err(LlmError::Cancelled);
                        }
                        Err(ToolError::Failed(err_msg)) => {
                            ledger.record(&call_obj, "failed", &err_msg);
                            pre_results.insert(
                                out.index,
                                ToolResultBlock {
                                    tool_call_id: tc.id.clone(),
                                    tool_name: tc.name.clone(),
                                    content: format!("工具执行错误: {err_msg}"),
                                    is_error: true,
                                },
                            );
                        }
                    }
                }
            }

            // Append ToolResult messages in strict model tool_calls order (0..tool_calls.len()).
            for idx in 0..tool_calls.len() {
                if let Some(block) = pre_results.remove(&idx) {
                    messages.push(ChatTurn::tool_result(block));
                }
            }

            // Check stale Todo reminder
            if let Some(stale) = ctx
                .todo_state
                .stale_reminder(step, f.agent_todo_reminder_steps)
            {
                step_reminders.push(stale);
            }

            if let Some(rem_turn) = RuntimeContextTracker::format_step_reminder(&step_reminders) {
                messages.push(rem_turn);
            }

            if hit_hard_abort {
                debug!(step, "repeat hard abort triggered; next step will wrap up without tools");
            }
        }

        let outcomes = ledger.values();
        let successful_tool_count = outcomes
            .iter()
            .filter(|o| o.status == "succeeded")
            .count();
        let has_incomplete_outcomes = ledger.has_incomplete();
        let has_successful_profile_update = outcomes
            .iter()
            .any(|o| o.name == "user_profile_update" && o.status == "succeeded");
        let pending_mandatory_verification =
            find_pending_workspace_verification(&observations, &seen_tool_calls).is_some();

        // Stage C.4: Emit end-of-turn workspace changes & deliverables summary step if any files changed/presented.
        let workspace_changes = ctx.deliverables.changes();
        let presented_deliverables = ctx.deliverables.presented();
        if let Some(deliv_summary) = ctx.deliverables.format_summary() {
            let mut entries: Vec<ProcessStepEntry> = workspace_changes
                .iter()
                .map(|c| ProcessStepEntry {
                    label: Some(format!("{} (+{} -{})", c.kind, c.added_lines, c.deleted_lines)),
                    content: c.path.clone(),
                    mono: true,
                })
                .collect();
            for d in &presented_deliverables {
                entries.push(ProcessStepEntry {
                    label: Some(format!("交付物 · {}", d.title)),
                    content: if d.description.is_empty() {
                        format!("{} ({} B)", d.path, d.size_bytes)
                    } else {
                        format!("{} ({} B) — {}", d.path, d.size_bytes, d.description)
                    },
                    mono: false,
                });
            }
            Self::emit(
                &input.progress,
                mk_step(
                    "native_workspace_changes",
                    ProcessStepKind::Observer,
                    ProcessStepStatus::Completed,
                    Some(steps_executed as u32),
                    None,
                    "本轮工作区改动与交付物汇总",
                    Some(deliv_summary),
                    entries,
                    None,
                ),
            );
        }

        // Stage D.1 / Phase V3-1: Persist end-of-round Goal checkpoint + TodoState snapshot when bound.
        if let (Some(goal_id), Some(gm)) = (ctx.active_goal.current(), goal_manager.as_ref())
            && let Ok(Some(mut row)) = gm.get_goal(&goal_id).await
            && GoalPhase::parse(&row.goal_phase) == GoalPhase::Active
        {
            if !pre_bound_goal_advanced
                && let Ok(adv) = gm.begin_next_round(&row, None).await
            {
                row = adv;
            }
            if GoalPhase::parse(&row.goal_phase) == GoalPhase::Active {
                let compact_turns: Vec<Value> = messages
                    .iter()
                    .rev()
                    .take(12)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .map(|t| {
                        let txt: String = t
                            .parts
                            .iter()
                            .filter_map(|p| match p {
                                an0_llm::ContentPart::Text(s) => Some(s.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        json!({
                            "role": t.role,
                            "text": txt.chars().take(600).collect::<String>(),
                        })
                    })
                    .collect();
                let ckpt_json = serde_json::to_string(&compact_turns).ok();
                let plan_json = ctx.todo_state.to_plan_json();
                let summary_str: String = if final_text.trim().is_empty() {
                    format!("已完成第 {} 轮执行（{} 步，{} 次工具调用）", row.rounds_started, steps_executed, successful_tool_count)
                } else {
                    final_text.trim().chars().take(600).collect()
                };
                let last_obs = observations
                    .last()
                    .map(|o| format!("{}: {}", o.tool, o.protocol.summary));
                let needs_more_rounds = ctx.todo_state.has_incomplete()
                    || has_incomplete_outcomes
                    || pending_mandatory_verification;
                if needs_more_rounds {
                    let _ = gm
                        .pause_goal_with_snapshot(
                            &row,
                            "round_checkpoint",
                            "本轮检查点与任务清单已保存，等待管理员继续推进或续跑",
                            Some(&summary_str),
                            last_obs.as_deref(),
                            ckpt_json.as_deref(),
                            plan_json.as_deref(),
                        )
                        .await;
                } else {
                    let _ = gm
                        .complete_goal_with_snapshot(
                            &row,
                            &summary_str,
                            last_obs.as_deref(),
                            ckpt_json.as_deref(),
                            plan_json.as_deref(),
                        )
                        .await;
                }
            }
        }

        let checkpoint_turn_id = if !workspace_changes.is_empty() {
            let tid = ctx.effective_turn_id();
            let skey = ctx.checkpoint_session_key();
            ctx.effective_checkpoint_store()
                .has_active_turn(&skey, &tid)
                .then_some(tid)
        } else {
            None
        };

        Ok(NativeAgentRunOutput {
            final_text,
            last_response,
            outcomes,
            successful_tool_count,
            has_incomplete_outcomes,
            has_successful_profile_update,
            pending_mandatory_verification,
            web_research_used,
            web_evidence_state: web_state,
            web_research_requirements: web_requirements,
            steps_executed,
            llm_calls,
            policy_profile: policy,
            final_status,
            workspace_changes,
            presented_deliverables,
            checkpoint_turn_id,
            final_messages: messages,
        })
    }
}
