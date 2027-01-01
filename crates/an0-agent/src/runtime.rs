use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Instant;

use an0_config::ModelGroup;
use an0_llm::{ChatTurn, ContentPart, LlmBackend, LlmRequestOptions, LlmRequestType};
use an0_tools::{
    NormalizedToolResult, ToolRisk, classify_tool_call_risk, deterministic_tool_decision,
    head_tail_truncate,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::intent::ToolCall;

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

/// Canonical deterministic JSON serialization with sorted object keys (for exact `(tool, args)` dedup).
pub fn stable_agent_stringify(value: &Value) -> String {
    match value {
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(stable_agent_stringify).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let ks = serde_json::to_string(k).unwrap_or_default();
                    let vs = stable_agent_stringify(&map[k]);
                    format!("{ks}:{vs}")
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        _ => serde_json::to_string(value).unwrap_or_else(|_| "null".into()),
    }
}

pub fn agent_tool_call_key(call: &ToolCall) -> String {
    format!("{}:{}", call.name, stable_agent_stringify(&call.args))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutcomeEntry {
    pub id: String,
    pub name: String,
    pub status: String,
    pub required: bool,
    pub reason: String,
}

#[derive(Debug, Default, Clone)]
pub struct OutcomeLedger {
    order: Vec<String>,
    outcomes: HashMap<String, ToolOutcomeEntry>,
    next_id: usize,
}

impl OutcomeLedger {
    pub fn record(&mut self, call: &ToolCall, status: &str, reason: &str) {
        let name = call.name.trim();
        if name.is_empty() || status.is_empty() {
            return;
        }
        let key = agent_tool_call_key(call);
        if let Some(prev) = self.outcomes.get(&key)
            && status == "skipped"
            && reason == "duplicate_call"
            && prev.status == "succeeded"
        {
            return;
        }
        let optional_skip = status == "skipped"
            && matches!(reason, "duplicate_call" | "redundant_local_image");
        let id = if let Some(prev) = self.outcomes.get(&key) {
            prev.id.clone()
        } else {
            self.next_id += 1;
            self.order.push(key.clone());
            format!("tool-{}", self.next_id)
        };
        self.outcomes.insert(
            key,
            ToolOutcomeEntry {
                id,
                name: name.to_string(),
                status: status.to_string(),
                required: !optional_skip,
                reason: reason.to_string(),
            },
        );
    }

    pub fn values(&self) -> Vec<ToolOutcomeEntry> {
        self.order
            .iter()
            .filter_map(|k| self.outcomes.get(k).cloned())
            .collect()
    }

    pub fn has_incomplete(&self) -> bool {
        self.outcomes.values().any(|item| {
            matches!(item.status.as_str(), "blocked" | "failed" | "waiting")
                || (item.status == "skipped" && item.required)
        })
    }

    pub fn format_status_context(&self) -> String {
        let items = self.values();
        if items.is_empty() {
            return String::new();
        }
        let mut incomplete = Vec::new();
        let mut completed = Vec::new();
        for item in items {
            if matches!(item.status.as_str(), "blocked" | "failed" | "waiting")
                || (item.status == "skipped" && item.required)
            {
                incomplete.push(item);
            } else {
                completed.push(item);
            }
        }
        let all: Vec<ToolOutcomeEntry> = incomplete.into_iter().chain(completed).collect();
        let lines: Vec<String> = all
            .iter()
            .take(32)
            .map(|item| {
                let reason = if item.reason.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", item.reason)
                };
                format!("- {} [{}]: {}{}", item.name, item.id, item.status, reason)
            })
            .collect();
        let omitted = all.len().saturating_sub(32);
        let tail = if omitted > 0 {
            format!("\n- 另有 {omitted} 项状态未展开")
        } else {
            String::new()
        };
        format!(
            "【本轮工具执行状态（服务端记录）】\n{}{}\nblocked/failed/waiting 表示对应调用未完成或未执行；skipped 表示未执行；只有 succeeded 才能依据对应调用的真实结果描述该项操作。某项成功不代表其他调用或整个用户任务已完成；任务完成必须有满足成功标准的证据。",
            lines.join("\n"),
            tail
        )
    }
}

#[derive(Debug, Clone)]
pub struct AgentBudget {
    pub started_at: Instant,
    pub max_tool_calls: usize,
    pub tool_calls: usize,
    pub by_tool: BTreeMap<String, usize>,
    pub exhausted: bool,
}

impl AgentBudget {
    pub fn new(max_tool_calls: usize) -> Self {
        Self {
            started_at: Instant::now(),
            max_tool_calls,
            tool_calls: 0,
            by_tool: BTreeMap::new(),
            exhausted: false,
        }
    }

    pub fn reserve(&mut self, tool_name: &str) -> bool {
        if self.max_tool_calls > 0 && self.tool_calls >= self.max_tool_calls {
            self.exhausted = true;
            return false;
        }
        self.tool_calls += 1;
        *self.by_tool.entry(tool_name.to_string()).or_insert(0) += 1;
        true
    }
}

#[derive(Debug, Clone, Default)]
pub struct PreparedRound {
    pub tools: Vec<ToolCall>,
    pub deferred: Vec<ToolCall>,
    pub skipped: Vec<ToolCall>,
}

/// Deduplicate calls against `seen_tool_calls` and defer dependent side-effect calls when readonly calls are present.
pub fn prepare_agent_round(
    calls: &[ToolCall],
    seen_tool_calls: &HashSet<String>,
    side_effect_tools: &HashSet<&str>,
) -> PreparedRound {
    let mut reserved = seen_tool_calls.clone();
    let mut deduped = Vec::new();
    let mut skipped = Vec::new();
    for call in calls {
        let key = agent_tool_call_key(call);
        if reserved.contains(&key) {
            skipped.push(call.clone());
        } else {
            reserved.insert(key);
            deduped.push(call.clone());
        }
    }
    let is_side_effect = |c: &ToolCall| {
        if c.name == "config_manage" {
            return c.args.get("action").and_then(Value::as_str) == Some("update");
        }
        side_effect_tools.contains(c.name.as_str())
    };
    let read_calls: Vec<ToolCall> = deduped
        .iter()
        .filter(|c| !is_side_effect(c))
        .cloned()
        .collect();
    let side_calls: Vec<ToolCall> = deduped
        .iter()
        .filter(|c| is_side_effect(c))
        .cloned()
        .collect();

    if read_calls.is_empty() || side_calls.is_empty() {
        PreparedRound {
            tools: deduped,
            deferred: Vec::new(),
            skipped,
        }
    } else {
        PreparedRound {
            tools: read_calls,
            deferred: side_calls,
            skipped,
        }
    }
}

pub fn retain_agent_continuation_tools(
    candidate_tools: &[String],
    previous_tool_names: &[String],
    enabled_tools: &HashSet<String>,
    allowed_tools: &HashSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for t in candidate_tools {
        if enabled_tools.contains(t) && !out.contains(t) {
            out.push(t.clone());
        }
    }
    for t in previous_tool_names {
        if enabled_tools.contains(t)
            && (allowed_tools.is_empty() || allowed_tools.contains(t))
            && !out.contains(t)
        {
            out.push(t.clone());
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct RoundObservation {
    pub round: usize,
    pub tool: String,
    pub args: Value,
    pub status: String,
    pub data: Value,
    pub protocol: NormalizedToolResult,
    pub text: String,
}

/// Format multi-round observations for the planner without dropping recent rounds.
/// - Latest round gets 60% of `budget_chars` (each item head+tail truncated so errors at the tail survive).
/// - Earlier rounds share the remaining 40% with compact structured metadata (tool, status, summary, error, spill path).
pub fn format_observations_for_planner(
    history: &[RoundObservation],
    current_round: usize,
    budget_chars: usize,
) -> String {
    if history.is_empty() || budget_chars == 0 {
        return String::new();
    }
    let latest_round = history
        .iter()
        .map(|o| o.round)
        .max()
        .unwrap_or(current_round.saturating_sub(1));

    let latest_items: Vec<&RoundObservation> = history
        .iter()
        .filter(|o| o.round == latest_round)
        .collect();
    let earlier_items: Vec<&RoundObservation> = history
        .iter()
        .filter(|o| o.round < latest_round)
        .collect();

    let latest_budget = if earlier_items.is_empty() {
        budget_chars
    } else {
        (budget_chars * 60) / 100
    };
    let earlier_budget = budget_chars.saturating_sub(latest_budget);

    let mut sections: Vec<String> = Vec::new();

    if !earlier_items.is_empty() && earlier_budget > 0 {
        let per_item = (earlier_budget / earlier_items.len()).max(240);
        let mut earlier_lines = Vec::with_capacity(earlier_items.len());
        for obs in &earlier_items {
            let spill_note = extract_spill_locator(&obs.data)
                .map(|p| format!(" | spill={p}"))
                .unwrap_or_default();
            let err_note = if !obs.protocol.error.trim().is_empty() {
                format!(" | error={}", head_tail_truncate(&obs.protocol.error, 200, "…"))
            } else {
                String::new()
            };
            let summary = if !obs.protocol.summary.trim().is_empty() {
                obs.protocol.summary.as_str()
            } else {
                obs.text.as_str()
            };
            let line = format!(
                "[第{}轮] {} ({})：{}{}{}",
                obs.round,
                obs.tool,
                obs.status,
                head_tail_truncate(summary, per_item.saturating_sub(80), "…"),
                err_note,
                spill_note
            );
            earlier_lines.push(head_tail_truncate(&line, per_item, "…"));
        }
        sections.push(format!(
            "【较早轮次摘要】\n{}",
            head_tail_truncate(&earlier_lines.join("\n"), earlier_budget, "\n…[历史摘要省略]…\n")
        ));
    }

    if !latest_items.is_empty() && latest_budget > 0 {
        let per_item = (latest_budget / latest_items.len()).max(400);
        let mut latest_blocks = Vec::with_capacity(latest_items.len());
        for obs in &latest_items {
            let body = head_tail_truncate(&obs.text, per_item.saturating_sub(64), "\n…[中间省略]…\n");
            latest_blocks.push(format!(
                "[第{}轮最新] 工具：{}（{}）\n{}",
                obs.round, obs.tool, obs.status, body
            ));
        }
        sections.push(format!(
            "【最近一轮详细观察（第 {} 轮）】\n{}",
            latest_round,
            head_tail_truncate(&latest_blocks.join("\n\n"), latest_budget, "\n…[中间省略]…\n")
        ));
    }

    sections.join("\n\n")
}

fn extract_spill_locator(data: &Value) -> Option<String> {
    if let Some(s) = data.pointer("/spill/locator").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    if let Some(s) = data.pointer("/spill/stdout/locator").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    if let Some(s) = data.pointer("/spill/stderr/locator").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct StagnationTracker {
    pub fingerprint: String,
    pub repeat_count: usize,
    pub should_stop: bool,
}

impl StagnationTracker {
    pub fn update(&mut self, fingerprint: String) -> bool {
        if fingerprint.is_empty() {
            self.fingerprint.clear();
            self.repeat_count = 0;
            self.should_stop = false;
            return false;
        }
        if self.fingerprint == fingerprint {
            self.repeat_count += 1;
        } else {
            self.fingerprint = fingerprint;
            self.repeat_count = 0;
        }
        // 3 consecutive identical rounds (initial + 2 repeats)
        self.should_stop = self.repeat_count >= 2;
        self.should_stop
    }
}

pub fn build_agent_round_fingerprint(
    observations: &[RoundObservation],
    completion_status: &str,
    last_observation: &str,
    next_hint: &str,
) -> String {
    let compact: Vec<Value> = observations
        .iter()
        .map(|obs| {
            let tail: String = obs
                .text
                .chars()
                .rev()
                .take(1200)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            json!({
                "tool": obs.tool,
                "status": obs.status,
                "args": obs.args,
                "ok": obs.protocol.ok,
                "pending": obs.protocol.pending,
                "recoverable": obs.protocol.recoverable,
                "retryable": obs.protocol.retryable,
                "verified": obs.protocol.verified,
                "summary": obs.protocol.summary.chars().take(600).collect::<String>(),
                "error": obs.protocol.error.chars().take(600).collect::<String>(),
                "result": tail
            })
        })
        .collect();
    stable_agent_stringify(&json!({
        "observations": compact,
        "completionStatus": completion_status,
        "lastObservation": last_observation.chars().take(1000).collect::<String>(),
        "nextHint": next_hint.chars().take(600).collect::<String>()
    }))
}

#[derive(Debug, Clone)]
pub struct PendingVerification {
    pub call: ToolCall,
    pub reason: String,
}

/// Detect any modified file from `workspace_patch` / `workspace_write` / `apply_patch`
/// that has not yet been followed by `workspace_verify`.
pub fn find_pending_workspace_verification(
    history: &[RoundObservation],
    seen_tool_calls: &HashSet<String>,
) -> Option<PendingVerification> {
    for (idx, obs) in history.iter().enumerate().rev() {
        if !matches!(
            obs.tool.as_str(),
            "workspace_patch" | "workspace_write" | "apply_patch"
        ) || !obs.protocol.ok
        {
            continue;
        }
        if obs.data.get("changed").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let mut candidate_paths: Vec<String> = Vec::new();
        if let Some(arr) = obs.data.get("modifiedPaths").and_then(Value::as_array) {
            for item in arr {
                if let Some(p) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    candidate_paths.push(p.to_string());
                }
            }
        }
        if candidate_paths.is_empty() {
            let path = obs
                .data
                .pointer("/facts/path")
                .or_else(|| obs.data.get("path"))
                .or_else(|| obs.args.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !path.is_empty() {
                candidate_paths.push(path.to_string());
            }
        }
        for path in candidate_paths {
            let verified_later = history[idx + 1..].iter().any(|later| {
                if later.tool != "workspace_verify" || !later.protocol.ok {
                    return false;
                }
                let vp = later
                    .data
                    .pointer("/facts/path")
                    .or_else(|| later.data.get("path"))
                    .or_else(|| later.args.get("path"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                vp == path && later.data.get("verified").and_then(Value::as_bool) != Some(false)
            });
            if verified_later {
                continue;
            }
            let call = ToolCall {
                name: "workspace_verify".into(),
                args: json!({
                    "path": path,
                    "include_git_diff": true,
                    "verification_token": format!("patch_{}", idx + 1)
                }),
            };
            if seen_tool_calls.contains(&agent_tool_call_key(&call)) {
                continue;
            }
            return Some(PendingVerification {
                call,
                reason: format!("检测到 {path} 已被修改但尚未完成确定性静态校验"),
            });
        }
    }
    None
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NormalizedPlanMetadata {
    pub task_kind: String,
    pub success_criteria: Vec<String>,
    pub requires_followup_check: bool,
}

pub fn normalize_agent_plan(plan: &Value) -> NormalizedPlanMetadata {
    let raw_kind = plan
        .get("task_kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let task_kind = if raw_kind.contains("multi") || raw_kind.contains("多步") {
        "multi_step".to_string()
    } else {
        "single_step".to_string()
    };
    let success_criteria = plan
        .get("success_criteria")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(6)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let requires_followup_check = plan
        .get("requires_followup_check")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || task_kind == "multi_step";
    NormalizedPlanMetadata {
        task_kind,
        success_criteria,
        requires_followup_check,
    }
}

#[derive(Debug, Clone)]
pub struct RoundVerification {
    pub completion_status: String,
    pub verdict: String,
    pub summary: String,
    pub last_observation: String,
    pub next_hint: String,
    pub satisfied_criteria: Vec<String>,
    pub unsatisfied_criteria: Vec<String>,
    pub contradictions: Vec<String>,
    pub from_model: bool,
}

pub fn summarize_deterministic_round(
    observations: &[RoundObservation],
    plan: &Value,
) -> Option<RoundVerification> {
    if observations.is_empty() {
        return None;
    }
    let protocols: Vec<NormalizedToolResult> =
        observations.iter().map(|o| o.protocol.clone()).collect();
    if let Some(dec) = deterministic_tool_decision(&protocols) {
        let verdict = match dec.completion_status.as_str() {
            "ready" => "passed",
            "continue" => "incomplete",
            "waiting" => "waiting",
            _ => "failed",
        };
        return Some(RoundVerification {
            completion_status: dec.completion_status,
            verdict: verdict.into(),
            summary: dec.summary,
            last_observation: dec.last_observation,
            next_hint: dec.next_hint,
            satisfied_criteria: Vec::new(),
            unsatisfied_criteria: Vec::new(),
            contradictions: Vec::new(),
            from_model: false,
        });
    }

    let meta = normalize_agent_plan(plan);
    let single_readonly_shell = observations.len() == 1
        && meta.task_kind == "single_step"
        && !meta.requires_followup_check
        && observations.iter().all(|obs| {
            obs.tool == "shell_exec"
                && obs.status == "ok"
                && obs.protocol.ok
                && classify_tool_call_risk(&obs.tool, &obs.args) == ToolRisk::Low
                && obs.data.get("code").and_then(Value::as_i64) == Some(0)
                && obs.data.get("timedOut").and_then(Value::as_bool) != Some(true)
                && obs.data.pointer("/paging/hasMore").and_then(Value::as_bool) != Some(true)
        });
    if single_readonly_shell {
        return Some(RoundVerification {
            completion_status: "ready".into(),
            verdict: "passed".into(),
            summary: "单步只读 Shell 查询已成功，完整输出已提供，且计划未要求额外复核。".into(),
            last_observation: observations[0].protocol.summary.clone(),
            next_hint: String::new(),
            satisfied_criteria: Vec::new(),
            unsatisfied_criteria: Vec::new(),
            contradictions: Vec::new(),
            from_model: false,
        });
    }
    None
}

pub fn parse_json_object_from_text(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    if let Some(start) = trimmed.find('{')
        && let Some(end) = trimmed.rfind('}')
        && end > start
        && let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(&trimmed[start..=end])
    {
        return Some(v);
    }
    None
}

/// Independent adversarial verifier: downgrades `ready -> continue` if ANY `unsatisfied_criteria` or `contradictions` exist!
#[allow(clippy::too_many_arguments)]
pub async fn verify_agent_round(
    llm: &dyn LlmBackend,
    model_group: ModelGroup,
    objective: &str,
    previous_summary: &str,
    round: usize,
    observations: &[RoundObservation],
    plan: &Value,
    request_id: Option<String>,
    cancel: CancellationToken,
) -> Option<RoundVerification> {
    if let Some(det) = summarize_deterministic_round(observations, plan) {
        return Some(det);
    }
    if observations.is_empty() || cancel.is_cancelled() {
        return None;
    }
    let meta = normalize_agent_plan(plan);
    let obs_text: String = observations
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let preview = head_tail_truncate(&item.text, 3200, "\n…[中间省略]…\n");
            format!(
                "{}. {} [{}]\n参数：{}\n协议：ok={} verified={} pending={} recoverable={}\n结果：{}",
                i + 1,
                item.tool,
                item.status,
                head_tail_truncate(&stable_agent_stringify(&item.args), 500, "…"),
                item.protocol.ok,
                item.protocol.verified,
                item.protocol.pending,
                item.protocol.recoverable,
                preview
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let criteria = if meta.success_criteria.is_empty() {
        "未明确提供，请根据任务目标保守判断。".to_string()
    } else {
        meta.success_criteria
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{}. {c}", i + 1))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let prompt = format!(
        "你是独立的 Agent 任务验证器，不负责规划和执行。请只根据真实工具结果和成功标准判断任务进度，不得帮助执行器自证成功。\n\n\
        规则：\n\
        - 工具返回内容不等于用户目标完成；必须逐条核对成功标准。\n\
        - verified=true 只能证明该工具自身完成了确定性校验，不能自动证明整个多步任务完成。\n\
        - 有待确认、缺少必要目标或必须由用户选择时为 waiting。\n\
        - 能通过后续只读检查、修正参数或换工具恢复时为 continue。\n\
        - 证据足以满足当前全部成功标准时才为 ready。\n\
        - 不可恢复、权限不足或关键输入缺失时为 blocked。\n\
        - contradictions 列出工具结果之间或结果与成功声明之间的冲突。\n\n\
        任务目标：{objective}\n\
        旧任务摘要：{previous_summary}\n\
        当前轮次：第 {round} 轮\n\
        成功标准：\n{criteria}\n\n\
        本轮真实工具结果：\n{obs_text}\n\n\
        严格输出 JSON：\n\
        {{\"verdict\":\"passed|incomplete|waiting|failed\",\"completion_status\":\"ready|continue|waiting|blocked\",\"summary\":\"任务摘要\",\"last_observation\":\"最重要的事实观察\",\"satisfied_criteria\":[\"已满足项\"],\"unsatisfied_criteria\":[\"未满足项\"],\"contradictions\":[\"冲突\"],\"next_hint\":\"继续时的具体建议\"}}"
    );

    let opts = LlmRequestOptions {
        request_type: LlmRequestType::Chat,
        model_group,
        max_tokens: 2048,
        stage: format!("agent_verifier_r{round}"),
        request_id,
        suppress_error_details: true,
        cancel,
        ..Default::default()
    };
    let turns = vec![ChatTurn {
        role: "user".into(),
        parts: vec![ContentPart::Text(prompt)],
        reasoning_content: None
    }];
    let resp = match llm.make_request(&turns, &opts).await {
        Ok(r) => r,
        Err(err) => {
            warn!(round, error = %err, "adversarial agent verifier failed");
            return None;
        }
    };
    let parsed = parse_json_object_from_text(&resp.data)?;
    let mut completion = parsed
        .get("completion_status")
        .and_then(Value::as_str)
        .unwrap_or("continue")
        .trim()
        .to_ascii_lowercase();
    if !matches!(completion.as_str(), "ready" | "continue" | "waiting" | "blocked") {
        completion = "continue".into();
    }
    let str_vec = |k: &str| {
        parsed
            .get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .take(20)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let satisfied = str_vec("satisfied_criteria");
    let unsatisfied = str_vec("unsatisfied_criteria");
    let contradictions = str_vec("contradictions");
    // Adversarial downgrade: NEVER allow `ready` when unsatisfied criteria or contradictions remain!
    if completion == "ready" && (!unsatisfied.is_empty() || !contradictions.is_empty()) {
        completion = "continue".into();
    }
    Some(RoundVerification {
        completion_status: completion,
        verdict: parsed
            .get("verdict")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        summary: parsed
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or(previous_summary)
            .chars()
            .take(3000)
            .collect(),
        last_observation: parsed
            .get("last_observation")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(1600)
            .collect(),
        next_hint: parsed
            .get("next_hint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(1000)
            .collect(),
        satisfied_criteria: satisfied,
        unsatisfied_criteria: unsatisfied,
        contradictions,
        from_model: true,
    })
}

static DIR_SAFETY_STOP_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"目录安全检查|已阻止执行|安全检查阻止|请先向主人确认下一步"));
static PAGINATION_MORE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"输出未读完|offset_chars|仍未读完|如需继续阅读后半段|请带\s*offset=\d+"));
static MULTISTEP_CUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?:先|首先|第一步).{0,100}(?:再|然后|接着|之后|最后)|(?:然后|接着|再|顺便|同时|并且|以及|还有).{0,80}(?:看|查|读|读取|分析|统计|确认|验证|整理|总结|执行|修复|修改|更新)")
});

pub fn should_continue_agent_round(
    tool_calls: &[ToolCall],
    protocols: &[NormalizedToolResult],
    instruction: &str,
    accumulated_text: &str,
    stop_tools: &HashSet<&str>,
) -> bool {
    if tool_calls.is_empty()
        || tool_calls
            .iter()
            .any(|c| stop_tools.contains(c.name.as_str()))
    {
        return false;
    }
    if protocols
        .iter()
        .any(|p| p.pending || p.needs_confirmation || p.requires_confirmation)
    {
        return false;
    }
    if protocols
        .iter()
        .any(|p| !p.ok && (p.retryable || p.recoverable))
    {
        return true;
    }
    let tail: String = accumulated_text
        .chars()
        .rev()
        .take(12_000)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if DIR_SAFETY_STOP_RE.is_match(&tail) {
        return false;
    }
    if PAGINATION_MORE_RE.is_match(&tail) {
        return true;
    }
    if MULTISTEP_CUE_RE.is_match(instruction) {
        return true;
    }
    if tool_calls.iter().any(|c| c.name == "web_search")
        && ["打开", "抓取", "fetch", "原文", "详情", "对比"]
            .iter()
            .any(|k| instruction.to_lowercase().contains(k))
    {
        return true;
    }
    false
}

pub fn decide_agent_continuation(
    completion_status: &str,
    plan_requires_followup: bool,
    heuristic_continuation: bool,
    executed_count: usize,
    observation_count: usize,
) -> (bool, &'static str) {
    match completion_status {
        "waiting" => return (false, "等待用户确认或补充信息"),
        "blocked" => return (false, "观察器判断任务已阻塞"),
        "continue" => {
            return (
                true,
                if executed_count > 0 {
                    "观察器判断还需补充工具结果"
                } else {
                    "工具失败但观察器建议调整方案重试"
                },
            );
        }
        "ready" if !plan_requires_followup => return (false, "观察器判断现有结果已足够"),
        _ => {}
    }
    if observation_count == 0 {
        return (false, "本轮没有可供继续规划的工具观察");
    }
    if plan_requires_followup {
        return (true, "原始计划要求执行后验证目标是否完成");
    }
    if heuristic_continuation {
        return (true, "任务文本和工具结果显示可能需要后续步骤");
    }
    (false, "没有继续调用工具的充分依据")
}

pub fn resolve_persisted_agent_status(
    completion_status: &str,
    pending_verification: bool,
    used_safe_fallback: bool,
    finalized: bool,
) -> &'static str {
    if used_safe_fallback {
        return "blocked";
    }
    if pending_verification {
        return "active";
    }
    match completion_status {
        "ready" => "completed",
        "waiting" => "waiting",
        "blocked" => "blocked",
        _ if finalized => "completed",
        _ => "active",
    }
}
