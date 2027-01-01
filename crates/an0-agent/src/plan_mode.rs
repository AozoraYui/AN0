//! Stage D.4: Structured User Questions (`ask_user_question`) & Plan Mode (`plan_mode` / `exit_plan_mode`).
//!
//! Designed for progressive negotiation via `server.hello.features.structured_interaction = true`:
//! - When a client supports structured interaction, `InteractivePromptBridge` delivers
//!   `chat.question.request` / `chat.plan.review` frames and suspends (freezing request timeout)
//!   until the user answers or times out.
//! - When a client does NOT support structured interaction (e.g. `AN0-APP v0.9.x`), calls
//!   gracefully degrade to plain-text prompt instructions without breaking compatibility.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredQuestionRequest {
    pub question_id: String,
    pub question: String,
    pub options: Vec<String>,
    pub multi_select: bool,
    pub allow_free_text: bool,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredQuestionAnswer {
    pub question_id: String,
    pub selected_options: Vec<String>,
    pub free_text: Option<String>,
    pub cancelled: bool,
    pub degraded_to_text: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanReviewDecisionKind {
    Approve,
    Revise,
    Cancel,
}

impl PlanReviewDecisionKind {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "approve" | "approved" | "ok" => Self::Approve,
            "revise" | "revision" | "edit" => Self::Revise,
            _ => Self::Cancel,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Revise => "revise",
            Self::Cancel => "cancel",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanReviewRequest {
    pub plan_id: String,
    pub title: String,
    pub plan_markdown: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanReviewOutcome {
    pub plan_id: String,
    pub decision: PlanReviewDecisionKind,
    pub feedback: Option<String>,
    pub degraded_to_text: bool,
}

#[async_trait]
pub trait StructuredInteractionBridge: Send + Sync {
    /// Returns `true` if the connected client negotiated `structured_interaction`.
    fn supports_structured_interaction(&self) -> bool;

    async fn ask_user_question(
        &self,
        req: StructuredQuestionRequest,
    ) -> Result<StructuredQuestionAnswer, String>;

    async fn submit_plan_review(
        &self,
        req: PlanReviewRequest,
    ) -> Result<PlanReviewOutcome, String>;
}

/// Session-scoped plan mode state controller.
/// While `in_plan_mode == true`, mutating tools are blocked until `exit_plan_mode`
/// receives `PlanReviewDecisionKind::Approve`.
#[derive(Debug, Clone)]
pub struct PlanModeState {
    inner: Arc<Mutex<PlanModeInner>>,
}

#[derive(Debug, Default)]
struct PlanModeInner {
    active: bool,
    last_plan_markdown: Option<String>,
    approved: bool,
}

/// Tools that remain allowed while in read-only Plan Mode.
pub const PLAN_MODE_ALLOWED_TOOLS: &[&str] = &[
    "workspace_list",
    "workspace_survey",
    "workspace_search",
    "workspace_read",
    "workspace_verify",
    "web_search",
    "web_fetch",
    "weather",
    "system_info",
    "system_events_query",
    "memory_search",
    "skill_read",
    "job_list",
    "job_output",
    "subagent_explore",
    "ask_user_question",
    "exit_plan_mode",
];

impl Default for PlanModeState {
    fn default() -> Self {
        Self::new(false)
    }
}

impl PlanModeState {
    pub fn new(active: bool) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PlanModeInner {
                active,
                last_plan_markdown: None,
                approved: false,
            })),
        }
    }

    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).active
    }

    pub fn is_approved(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).approved
    }

    pub fn enter(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.active = true;
        g.approved = false;
    }

    pub fn is_tool_allowed(&self, tool_name: &str) -> bool {
        if !self.is_active() {
            return true;
        }
        PLAN_MODE_ALLOWED_TOOLS.contains(&tool_name.trim())
    }

    pub fn apply_review_outcome(&self, plan_markdown: &str, outcome: &PlanReviewOutcome) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.last_plan_markdown = Some(plan_markdown.to_string());
        match outcome.decision {
            PlanReviewDecisionKind::Approve => {
                g.active = false;
                g.approved = true;
            }
            PlanReviewDecisionKind::Revise => {
                g.active = true;
                g.approved = false;
            }
            PlanReviewDecisionKind::Cancel => {
                g.active = false;
                g.approved = false;
            }
        }
    }
}

/// Detect explicit `/plan` prefix from user message text.
pub fn parse_plan_mode_command(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed == "/plan" {
        return Some(String::new());
    }
    trimmed
        .strip_prefix("/plan ")
        .or_else(|| trimmed.strip_prefix("/plan\n"))
        .map(|rest| rest.trim().to_string())
}

/// Execute `ask_user_question` against an optional `StructuredInteractionBridge`,
/// degrading cleanly to a plain-text prompt directive when the client lacks support.
pub async fn handle_ask_user_question(
    bridge: Option<&dyn StructuredInteractionBridge>,
    question: &str,
    options: Vec<String>,
    multi_select: bool,
    allow_free_text: bool,
    timeout_ms: u64,
) -> Value {
    let q = question.trim();
    if q.is_empty() {
        return json!({ "ok": false, "error": "question 不能为空" });
    }
    let question_id = format!("q-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let Some(b) = bridge.filter(|b| b.supports_structured_interaction()) else {
        let opts_str = if options.is_empty() {
            String::new()
        } else {
            format!(
                "\n可选项：{}",
                options
                    .iter()
                    .enumerate()
                    .map(|(i, o)| format!("{}. {}", i + 1, o))
                    .collect::<Vec<_>>()
                    .join(" / ")
            )
        };
        return json!({
            "ok": true,
            "degraded_to_text": true,
            "question_id": question_id,
            "instruction": format!("当前客户端不支持结构化提问卡片，请直接用简洁纯文本向用户提出以下问题并等待下一轮回复：{q}{opts_str}"),
        });
    };

    match b
        .ask_user_question(StructuredQuestionRequest {
            question_id: question_id.clone(),
            question: q.to_string(),
            options,
            multi_select,
            allow_free_text,
            timeout_ms: timeout_ms.clamp(10_000, 300_000),
        })
        .await
    {
        Ok(ans) => json!({
            "ok": !ans.cancelled,
            "question_id": ans.question_id,
            "selected_options": ans.selected_options,
            "free_text": ans.free_text,
            "cancelled": ans.cancelled,
            "degraded_to_text": ans.degraded_to_text,
        }),
        Err(err) => json!({
            "ok": false,
            "question_id": question_id,
            "error": err,
        }),
    }
}

/// Execute `exit_plan_mode`, submitting the Markdown plan for review and unlocking
/// write tools only when approved.
pub async fn handle_exit_plan_mode(
    state: &PlanModeState,
    bridge: Option<&dyn StructuredInteractionBridge>,
    title: &str,
    plan_markdown: &str,
    timeout_ms: u64,
) -> Value {
    let md = plan_markdown.trim();
    if md.is_empty() {
        return json!({ "ok": false, "error": "plan_markdown 不能为空" });
    }
    let plan_id = format!("plan-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let Some(b) = bridge.filter(|b| b.supports_structured_interaction()) else {
        return json!({
            "ok": true,
            "degraded_to_text": true,
            "plan_id": plan_id,
            "plan_mode_active": state.is_active(),
            "instruction": "当前客户端不支持结构化计划评审卡片，请直接向用户输出完整 Markdown 计划并请求文字确认；用户确认后再执行修改。",
        });
    };

    match b
        .submit_plan_review(PlanReviewRequest {
            plan_id: plan_id.clone(),
            title: if title.trim().is_empty() {
                "执行计划评审".to_string()
            } else {
                title.trim().to_string()
            },
            plan_markdown: md.to_string(),
            timeout_ms: timeout_ms.clamp(15_000, 300_000),
        })
        .await
    {
        Ok(outcome) => {
            state.apply_review_outcome(md, &outcome);
            json!({
                "ok": true,
                "plan_id": outcome.plan_id,
                "decision": outcome.decision.as_str(),
                "feedback": outcome.feedback,
                "plan_mode_active": state.is_active(),
                "write_tools_unlocked": state.is_approved(),
            })
        }
        Err(err) => json!({
            "ok": false,
            "plan_id": plan_id,
            "error": err,
        }),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    struct MockBridge {
        supported: bool,
        decision: PlanReviewDecisionKind,
    }

    #[async_trait]
    impl StructuredInteractionBridge for MockBridge {
        fn supports_structured_interaction(&self) -> bool {
            self.supported
        }

        async fn ask_user_question(
            &self,
            req: StructuredQuestionRequest,
        ) -> Result<StructuredQuestionAnswer, String> {
            Ok(StructuredQuestionAnswer {
                question_id: req.question_id,
                selected_options: vec![req.options.first().cloned().unwrap_or_default()],
                free_text: Some("保持最小改动".into()),
                cancelled: false,
                degraded_to_text: false,
            })
        }

        async fn submit_plan_review(
            &self,
            req: PlanReviewRequest,
        ) -> Result<PlanReviewOutcome, String> {
            Ok(PlanReviewOutcome {
                plan_id: req.plan_id,
                decision: self.decision,
                feedback: if self.decision == PlanReviewDecisionKind::Revise {
                    Some("补充回滚步骤".into())
                } else {
                    None
                },
                degraded_to_text: false,
            })
        }
    }

    #[tokio::test]
    async fn ask_user_question_degrades_gracefully_for_legacy_clients() {
        let degraded = handle_ask_user_question(
            None,
            "请选择部署策略",
            vec!["灰度发布".into(), "全量发布".into()],
            false,
            true,
            60_000,
        )
        .await;
        assert_eq!(degraded["ok"], true);
        assert_eq!(degraded["degraded_to_text"], true);

        let bridge = MockBridge {
            supported: true,
            decision: PlanReviewDecisionKind::Approve,
        };
        let structured = handle_ask_user_question(
            Some(&bridge),
            "请选择部署策略",
            vec!["灰度发布".into(), "全量发布".into()],
            false,
            true,
            60_000,
        )
        .await;
        assert_eq!(structured["ok"], true);
        assert_eq!(structured["selected_options"][0], "灰度发布");
    }

    #[tokio::test]
    async fn plan_mode_blocks_writes_until_approved() {
        let state = PlanModeState::new(true);
        assert!(state.is_tool_allowed("workspace_read"));
        assert!(!state.is_tool_allowed("workspace_patch"));
        assert!(!state.is_tool_allowed("shell_exec"));

        let revise_bridge = MockBridge {
            supported: true,
            decision: PlanReviewDecisionKind::Revise,
        };
        let r1 = handle_exit_plan_mode(&state, Some(&revise_bridge), "计划", "1. 改 A", 60_000).await;
        assert_eq!(r1["decision"], "revise");
        assert!(state.is_active());
        assert!(!state.is_tool_allowed("workspace_patch"));

        let approve_bridge = MockBridge {
            supported: true,
            decision: PlanReviewDecisionKind::Approve,
        };
        let r2 = handle_exit_plan_mode(&state, Some(&approve_bridge), "计划", "1. 改 A\n2. 回滚", 60_000).await;
        assert_eq!(r2["decision"], "approve");
        assert_eq!(r2["write_tools_unlocked"], true);
        assert!(!state.is_active());
        assert!(state.is_tool_allowed("workspace_patch"));
    }
}
