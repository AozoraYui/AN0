use std::collections::HashMap;
use std::sync::LazyLock;

use an0_observability::sanitize_log_text;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::constants::{MAX_MOBILE_PROCESS_STEPS, MAX_PROCESS_STEP_ENTRIES};

const MAX_TITLE_CHARS: usize = 240;
const MAX_SUMMARY_CHARS: usize = 400;
const MAX_ENTRY_LABEL_CHARS: usize = 160;
const MAX_TOOL_CHARS: usize = 48;
const MAX_APPROVAL_ID_CHARS: usize = 64;

static STEP_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9_.:-]{1,64}$").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessStepKind {
    Memory,
    Vision,
    Plan,
    Tool,
    Observer,
    Generation,
    Correction,
    Draw,
    Failover,
    Notice,
}

impl ProcessStepKind {
    pub fn from_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "memory" => Self::Memory,
            "vision" => Self::Vision,
            "plan" => Self::Plan,
            "tool" => Self::Tool,
            "observer" => Self::Observer,
            "generation" => Self::Generation,
            "correction" => Self::Correction,
            "draw" => Self::Draw,
            "failover" => Self::Failover,
            _ => Self::Notice,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessStepStatus {
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Rejected,
    Timeout,
    Skipped,
    Info,
}

impl ProcessStepStatus {
    pub fn from_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" => Self::Running,
            "waiting_approval" => Self::WaitingApproval,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "rejected" => Self::Rejected,
            "timeout" => Self::Timeout,
            "skipped" => Self::Skipped,
            _ => Self::Info,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Timeout,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRisk {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessStepEntry {
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "title")]
    pub label: Option<String>,
    #[serde(alias = "text")]
    pub content: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mono: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessStep {
    pub id: String,
    pub kind: ProcessStepKind,
    pub status: ProcessStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<ProcessStepEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "argsPreview")]
    pub args_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "resultPreview")]
    pub result_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "elapsedMs")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "approvalStatus")]
    pub approval_status: Option<ApprovalStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "approvalRisk")]
    pub approval_risk: Option<ApprovalRisk>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "approvalWaitMs")]
    pub approval_wait_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "approvalId")]
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "tsMs")]
    pub ts_ms: Option<i64>,
}

fn clean_text(raw: &str, max_chars: Option<usize>) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let stripped: String = normalized
        .chars()
        .filter(|&c| {
            let code = c as u32;
            !((code <= 0x08)
                || code == 0x0b
                || code == 0x0c
                || (0x0e..=0x1f).contains(&code)
                || code == 0x7f)
        })
        .collect();
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let sanitized = sanitize_log_text(trimmed);
    let Some(limit) = max_chars.filter(|&n| n > 0) else {
        return sanitized;
    };
    if sanitized.chars().count() <= limit {
        sanitized
    } else {
        let head: String = sanitized.chars().take(limit.saturating_sub(1).max(1)).collect();
        format!("{head}…")
    }
}

fn clean_single_line(raw: &str, max_chars: Option<usize>) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    clean_text(&collapsed, max_chars)
}

fn sanitize_step_id(raw: &str, fallback: String) -> String {
    let trimmed = raw.trim();
    if STEP_ID_RE.is_match(trimmed) {
        trimmed.to_string()
    } else {
        fallback
    }
}

fn sanitize_one_step(step: ProcessStep, fallback_id: String) -> Option<ProcessStep> {
    let title = clean_single_line(&step.title, Some(MAX_TITLE_CHARS));
    if title.is_empty() {
        return None;
    }
    let id = sanitize_step_id(&step.id, fallback_id);
    let round = step.round.filter(|&r| r > 0);
    let tool = step
        .tool
        .as_deref()
        .map(|t| clean_single_line(t, Some(MAX_TOOL_CHARS)))
        .filter(|s| !s.is_empty());
    let summary = step
        .summary
        .as_deref()
        .map(|s| clean_single_line(s, Some(MAX_SUMMARY_CHARS)))
        .filter(|s| !s.is_empty());
    // Untruncated content fields (ea87e7a / v0.8.14 contract): sanitize secrets only, NO length cap!
    let detail = step
        .detail
        .as_deref()
        .map(|s| clean_text(s, None))
        .filter(|s| !s.is_empty());
    let args_preview = step
        .args_preview
        .as_deref()
        .map(|s| clean_text(s, None))
        .filter(|s| !s.is_empty());
    let result_preview = step
        .result_preview
        .as_deref()
        .map(|s| clean_text(s, None))
        .filter(|s| !s.is_empty());
    let entries: Vec<ProcessStepEntry> = step
        .entries
        .into_iter()
        .filter_map(|e| {
            let content = clean_text(&e.content, None);
            if content.is_empty() {
                return None;
            }
            let label = e
                .label
                .as_deref()
                .map(|l| clean_single_line(l, Some(MAX_ENTRY_LABEL_CHARS)))
                .filter(|s| !s.is_empty());
            Some(ProcessStepEntry { label, content, mono: e.mono })
        })
        .take(MAX_PROCESS_STEP_ENTRIES)
        .collect();
    let approval_id = step
        .approval_id
        .as_deref()
        .map(|s| clean_single_line(s, Some(MAX_APPROVAL_ID_CHARS)))
        .filter(|s| !s.is_empty());
    let ts_ms = step.ts_ms.filter(|&t| t >= 0);

    Some(ProcessStep {
        id,
        kind: step.kind,
        status: step.status,
        round,
        tool,
        title,
        summary,
        detail,
        entries,
        args_preview,
        result_preview,
        elapsed_ms: step.elapsed_ms,
        approval_status: step.approval_status,
        approval_risk: step.approval_risk,
        approval_wait_ms: step.approval_wait_ms,
        approval_id,
        ts_ms,
    })
}

/// Sanitize and bound process steps (max 48 steps, max 48 entries/step, zero content truncation).
pub fn sanitize_process_steps(raw: Vec<ProcessStep>) -> Vec<ProcessStep> {
    let mut out = Vec::with_capacity(raw.len().min(MAX_MOBILE_PROCESS_STEPS));
    for step in raw {
        if out.len() >= MAX_MOBILE_PROCESS_STEPS {
            break;
        }
        let fallback = format!("step_{}", out.len() + 1);
        if let Some(clean) = sanitize_one_step(step, fallback) {
            out.push(clean);
        }
    }
    out
}

/// Exact page-budget estimator matching `mobile_process_trace.js:estimateMobileProcessStepsChars`.
/// Uses UTF-16 code unit count (`encode_utf16().count()`) to mirror JS `String.length`.
pub fn estimate_process_steps_chars(steps: &[ProcessStep]) -> usize {
    let js_len = |s: &str| s.encode_utf16().count();
    let mut total = 0usize;
    for step in steps {
        total += js_len(&step.title);
        if let Some(s) = &step.summary {
            total += js_len(s);
        }
        if let Some(s) = &step.detail {
            total += js_len(s);
        }
        if let Some(s) = &step.args_preview {
            total += js_len(s);
        }
        if let Some(s) = &step.result_preview {
            total += js_len(s);
        }
        for entry in &step.entries {
            total += entry.label.as_deref().map(js_len).unwrap_or(0) + js_len(&entry.content) + 24;
        }
        total += 64;
    }
    total
}

#[derive(Debug, Default)]
pub struct ProcessTracer {
    steps: Vec<ProcessStep>,
    index_by_id: HashMap<String, usize>,
    seq: usize,
}

impl ProcessTracer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Upsert a step by `id`. Returns `Some((saved_step, is_update))`, or `None` if invalid or at 48-step cap.
    pub fn upsert(&mut self, mut raw: ProcessStep, now_ms: i64) -> Option<(ProcessStep, bool)> {
        if raw.ts_ms.is_none() {
            raw.ts_ms = Some(now_ms);
        }
        let fallback = {
            self.seq += 1;
            format!("p_{}", self.seq)
        };
        let normalized = sanitize_one_step(raw, fallback)?;

        if let Some(&idx) = self.index_by_id.get(&normalized.id) {
            self.steps[idx] = normalized.clone();
            return Some((normalized, true));
        }
        if self.steps.len() >= MAX_MOBILE_PROCESS_STEPS {
            return None;
        }
        let idx = self.steps.len();
        self.index_by_id.insert(normalized.id.clone(), idx);
        self.steps.push(normalized.clone());
        Some((normalized, false))
    }

    pub fn snapshot(&self) -> Vec<ProcessStep> {
        self.steps.clone()
    }

    pub fn len(&self) -> usize {
        self.steps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn preserves_untruncated_detail_and_entries_while_redacting_secrets() {
        let long_content = format!("Bearer secret_xyz_123456 {}", "数据".repeat(2000));
        let mut tracer = ProcessTracer::new();
        let (step, is_update) = tracer
            .upsert(
                ProcessStep {
                    id: "tool_r1_1".into(),
                    kind: ProcessStepKind::Tool,
                    status: ProcessStepStatus::Completed,
                    round: Some(1),
                    tool: Some("web_fetch".into()),
                    title: "已抓取 example.com".into(),
                    summary: Some("ok".into()),
                    detail: Some(long_content.clone()),
                    entries: vec![ProcessStepEntry {
                        label: Some("1. [记忆]".into()),
                        content: long_content,
                        mono: false,
                    }],
                    args_preview: None,
                    result_preview: Some("结果".repeat(1500)),
                    elapsed_ms: Some(120),
                    approval_status: None,
                    approval_risk: None,
                    approval_wait_ms: None,
                    approval_id: None,
                    ts_ms: None,
                },
                1_700_000_000_000,
            )
            .unwrap();
        assert!(!is_update);
        assert!(!step.detail.as_deref().unwrap().contains("secret_xyz_123456"));
        assert!(step.detail.as_deref().unwrap().chars().count() > 4000);
        assert!(step.entries[0].content.chars().count() > 4000);
        assert!(step.result_preview.as_deref().unwrap().chars().count() == 3000);
        assert!(estimate_process_steps_chars(&[step]) > 10_000);
    }
}
