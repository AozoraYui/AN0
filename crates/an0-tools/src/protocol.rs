use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, LazyLock, RwLock};

use an0_config::{ConfigStore, ModelGroup, RuntimePaths, ShellSandboxMode};
use an0_llm::{InlineImage, LlmBackend};
use an0_net::{WebFetchClient, WebSearchClient};
use an0_protocol::ProcessStep;
use an0_storage::{An0Db, SystemEventBus};
use an0_vector::VectorMemoryEngine;
use async_trait::async_trait;
use bitflags::bitflags;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::checkpoint::TurnCheckpointStore;
use crate::deliverables::DeliverablesTracker;
use crate::jobs::JobRegistry;
use crate::lsp::LspManager;
use crate::observed_state::ObservedStateGate;
use crate::spill::SpillStore;
use crate::todo::TodoState;
use crate::worktree::ActiveWorktreeState;

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("请求已取消")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPermission {
    All,
    Everyone,
    Master,
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct ChannelMask: u8 {
        const MOBILE = 0b0001;
        const QQ_GROUP = 0b0010;
        const QQ_PRIVATE = 0b0100;
        const CLI = 0b1000;
        const ALL = Self::MOBILE.bits() | Self::QQ_GROUP.bits() | Self::QQ_PRIVATE.bits() | Self::CLI.bits();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRisk {
    Low = 0,
    Medium = 1,
    High = 2,
}

impl ToolRisk {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultStatus {
    Success,
    SuccessUnverified,
    SuccessVerified,
    Partial,
    Failed,
    FailedRetryable,
    Cancelled,
    Waiting,
    Blocked,
}

impl ToolResultStatus {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "success" => Some(Self::Success),
            "success_unverified" => Some(Self::SuccessUnverified),
            "success_verified" => Some(Self::SuccessVerified),
            "partial" => Some(Self::Partial),
            "failed" => Some(Self::Failed),
            "failed_retryable" => Some(Self::FailedRetryable),
            "cancelled" => Some(Self::Cancelled),
            "waiting" => Some(Self::Waiting),
            "blocked" => Some(Self::Blocked),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::SuccessUnverified => "success_unverified",
            Self::SuccessVerified => "success_verified",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::FailedRetryable => "failed_retryable",
            Self::Cancelled => "cancelled",
            Self::Waiting => "waiting",
            Self::Blocked => "blocked",
        }
    }

    pub fn indicates_failure(&self) -> bool {
        matches!(
            self,
            Self::Failed | Self::FailedRetryable | Self::Blocked | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolMetrics {
    pub elapsed_ms: u64,
    pub attempt: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NormalizedToolResult {
    pub protocol_version: u8,
    pub tool: String,
    pub status: ToolResultStatus,
    pub ok: bool,
    pub partial: bool,
    pub pending: bool,
    pub needs_confirmation: bool,
    pub requires_confirmation: bool,
    pub cancelled: bool,
    pub needs_user_action: bool,
    pub operation_ok: bool,
    pub verified: bool,
    pub changed: Option<bool>,
    pub recoverable: bool,
    pub retryable: bool,
    pub connection_state: String,
    pub command_outcome: String,
    pub protocol_conflict: bool,
    pub summary: String,
    pub error: String,
    pub facts: Value,
    pub artifacts: Vec<Value>,
    pub rollback_info: Option<Value>,
    pub next_hints: Vec<String>,
    pub data: Value,
    pub metrics: ToolMetrics,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeterministicDecision {
    pub completion_status: String,
    pub summary: String,
    pub last_observation: String,
    pub next_hint: String,
}

#[derive(Debug, Clone)]
pub enum ToolRawResult {
    Json(Value),
    Text(String),
}

impl ToolRawResult {
    pub fn into_value(self) -> Value {
        match self {
            Self::Json(v) => v,
            Self::Text(s) => Value::String(s),
        }
    }

    pub fn as_value(&self) -> Value {
        match self {
            Self::Json(v) => v.clone(),
            Self::Text(s) => Value::String(s.clone()),
        }
    }
}

fn first_non_empty(candidates: &[Option<&str>]) -> String {
    for s in candidates.iter().flatten() {
        let t = s.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    String::new()
}

pub fn normalize_tool_result(
    tool_name: &str,
    raw: &Value,
    elapsed_ms: u64,
    attempt: u32,
) -> NormalizedToolResult {
    let obj = raw.as_object();
    let str_res = raw.as_str().unwrap_or("");
    let string_failed = {
        let trimmed = str_res.trim();
        trimmed.starts_with('【')
            && trimmed
                .find('】')
                .is_some_and(|idx| trimmed[..idx].ends_with("失败"))
    };

    let explicit_status = obj
        .and_then(|o| o.get("status").and_then(Value::as_str))
        .and_then(ToolResultStatus::parse);
    let explicit_ok = obj.and_then(|o| {
        o.get("ok")
            .and_then(Value::as_bool)
            .or_else(|| o.get("success").and_then(Value::as_bool))
    });
    let status_indicates_failure = explicit_status.is_some_and(|s| s.indicates_failure());
    let protocol_conflict = status_indicates_failure && explicit_ok == Some(true);
    let ok = if status_indicates_failure {
        false
    } else if let Some(v) = explicit_ok {
        v
    } else {
        !string_failed
    };

    let bool_field = |k1: &str, k2: &str| {
        obj.is_some_and(|o| {
            o.get(k1).and_then(Value::as_bool).unwrap_or(false)
                || (!k2.is_empty() && o.get(k2).and_then(Value::as_bool).unwrap_or(false))
        })
    };

    let pending = bool_field("pending", "needs_confirmation")
        || bool_field("needsConfirmation", "")
        || explicit_status == Some(ToolResultStatus::Waiting);
    let verified = bool_field("verified", "");
    let changed = obj.and_then(|o| o.get("changed").and_then(Value::as_bool));
    let recoverable = bool_field("recoverable", "");
    let retryable = bool_field("retryable", "") || recoverable;
    let needs_user_action = bool_field("needs_user_action", "needsUserAction");
    let requires_confirmation = pending || bool_field("requires_confirmation", "requiresConfirmation");
    let cancelled = bool_field("cancelled", "")
        || obj.and_then(|o| o.get("code").and_then(Value::as_str)) == Some("AGENT_CANCELLED")
        || explicit_status == Some(ToolResultStatus::Cancelled);
    let operation_ok = bool_field("operationOk", "operation_ok");
    let partial = bool_field("partial", "") || explicit_status == Some(ToolResultStatus::Partial);

    let connection_state = obj
        .and_then(|o| {
            o.get("connectionState")
                .or_else(|| o.get("connection_state"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let command_outcome = obj
        .and_then(|o| {
            o.get("commandOutcome")
                .or_else(|| o.get("command_outcome"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let facts = obj
        .and_then(|o| o.get("facts"))
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let artifacts = obj
        .and_then(|o| o.get("artifacts").and_then(Value::as_array))
        .map(|a| a.iter().take(50).cloned().collect())
        .unwrap_or_default();
    let next_hints = obj
        .and_then(|o| {
            o.get("next_hints")
                .or_else(|| o.get("nextHints"))
                .and_then(Value::as_array)
        })
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(10)
                .collect()
        })
        .unwrap_or_default();

    let rollback_info = obj
        .and_then(|o| o.get("rollbackInfo").or_else(|| o.get("rollback_info")))
        .and_then(|v| match v {
            Value::String(s) => Some(Value::String(s.chars().take(1200).collect())),
            Value::Object(_) => Some(v.clone()),
            _ => None,
        });

    let error = if ok {
        String::new()
    } else {
        first_non_empty(&[
            obj.and_then(|o| o.get("error").and_then(Value::as_str)),
            obj.and_then(|o| o.get("reason").and_then(Value::as_str)),
            Some(str_res),
        ])
    };
    let default_summary = if pending {
        format!("{tool_name} 等待用户确认")
    } else if ok {
        format!("{tool_name} 执行完成")
    } else {
        format!("{tool_name} 执行失败")
    };
    let summary = first_non_empty(&[
        obj.and_then(|o| o.get("summary").and_then(Value::as_str)),
        obj.and_then(|o| o.get("message").and_then(Value::as_str)),
        Some(default_summary.as_str()),
    ]);

    let status = explicit_status.unwrap_or_else(|| {
        if cancelled {
            ToolResultStatus::Cancelled
        } else if requires_confirmation || needs_user_action || connection_state == "disconnected" {
            ToolResultStatus::Waiting
        } else if !ok {
            if retryable {
                ToolResultStatus::FailedRetryable
            } else {
                ToolResultStatus::Failed
            }
        } else if partial {
            ToolResultStatus::Partial
        } else if verified {
            ToolResultStatus::SuccessVerified
        } else {
            ToolResultStatus::SuccessUnverified
        }
    });

    NormalizedToolResult {
        protocol_version: 2,
        tool: tool_name.to_string(),
        status,
        ok,
        partial,
        pending,
        needs_confirmation: requires_confirmation,
        requires_confirmation,
        cancelled,
        needs_user_action,
        operation_ok,
        verified,
        changed,
        recoverable,
        retryable,
        connection_state,
        command_outcome,
        protocol_conflict,
        summary,
        error,
        facts,
        artifacts,
        rollback_info,
        next_hints,
        data: raw.clone(),
        metrics: ToolMetrics {
            elapsed_ms,
            attempt,
        },
    }
}

pub fn format_tool_protocol(protocol: &NormalizedToolResult) -> String {
    let facts_json: String = serde_json::to_string(&protocol.facts)
        .unwrap_or_else(|_| "{}".to_string())
        .chars()
        .take(1200)
        .collect();
    let err_part = if protocol.error.is_empty() {
        String::new()
    } else {
        let short: String = protocol.error.chars().take(600).collect();
        format!("；error={short}")
    };
    format!(
        "【工具协议】工具={}；status={}；ok={}；verified={}；retryable={}；requiresConfirmation={}；cancelled={}；partial={}；facts={}{}",
        if protocol.tool.is_empty() {
            "unknown"
        } else {
            &protocol.tool
        },
        protocol.status.as_str(),
        protocol.ok,
        protocol.verified,
        protocol.retryable,
        protocol.requires_confirmation,
        protocol.cancelled,
        protocol.partial,
        facts_json,
        err_part
    )
}

pub fn deterministic_tool_decision(results: &[NormalizedToolResult]) -> Option<DeterministicDecision> {
    if results.is_empty() {
        return None;
    }
    if results
        .iter()
        .any(|r| r.pending || r.needs_confirmation || r.requires_confirmation)
    {
        let obs = results
            .iter()
            .filter(|r| r.pending || r.needs_confirmation || r.requires_confirmation)
            .map(|r| r.summary.as_str())
            .collect::<Vec<_>>()
            .join("；");
        return Some(DeterministicDecision {
            completion_status: "waiting".into(),
            summary: "任务正在等待用户确认。".into(),
            last_observation: obs,
            next_hint: String::new(),
        });
    }
    if let Some(u) = results
        .iter()
        .find(|r| r.needs_user_action || r.connection_state == "disconnected")
    {
        return Some(DeterministicDecision {
            completion_status: "waiting".into(),
            summary: "工具已发现会话连接中断，等待用户重新建立连接或补充操作。".into(),
            last_observation: if u.error.is_empty() {
                u.summary.clone()
            } else {
                u.error.clone()
            },
            next_hint: u
                .next_hints
                .first()
                .cloned()
                .unwrap_or_else(|| "请先重新建立远端 Shell/SSH 连接，再继续执行目标命令。".into()),
        });
    }
    if let Some(failed) = results.iter().find(|r| !r.ok) {
        let retry = failed.retryable || failed.recoverable;
        return Some(DeterministicDecision {
            completion_status: if retry { "continue" } else { "blocked" }.into(),
            summary: if retry {
                "工具执行失败，但仍可调整参数或方案重试。".into()
            } else {
                "工具执行失败，当前无法自动恢复。".into()
            },
            last_observation: if failed.error.is_empty() {
                failed.summary.clone()
            } else {
                failed.error.clone()
            },
            next_hint: if retry {
                "根据工具错误修正参数或更换安全工具后重试。".into()
            } else {
                String::new()
            },
        });
    }
    if results
        .iter()
        .any(|r| r.partial || r.status == ToolResultStatus::Partial)
    {
        let obs = results
            .iter()
            .map(|r| r.summary.as_str())
            .collect::<Vec<_>>()
            .join("；");
        let hint = results
            .iter()
            .flat_map(|r| r.next_hints.iter())
            .next()
            .cloned()
            .unwrap_or_else(|| "继续获取缺失部分，并在完成后执行验证。".into());
        return Some(DeterministicDecision {
            completion_status: "continue".into(),
            summary: "工具只返回了部分结果，任务仍需继续核对或补充读取。".into(),
            last_observation: obs,
            next_hint: hint,
        });
    }
    if results.iter().all(|r| r.verified) {
        let changed = results.iter().any(|r| r.changed == Some(true));
        let obs = results
            .iter()
            .map(|r| r.summary.as_str())
            .collect::<Vec<_>>()
            .join("；");
        return Some(DeterministicDecision {
            completion_status: "ready".into(),
            summary: if changed {
                "工具操作已完成并通过确定性验证。".into()
            } else {
                "工具查询或操作已完成并通过确定性验证。".into()
            },
            last_observation: obs,
            next_hint: String::new(),
        });
    }
    None
}

/// Callback interface for tools (`draw_image`, `web_search` image mode) to deliver images to the active channel.
#[async_trait]
pub trait ImageDeliverer: Send + Sync {
    async fn send_image(
        &self,
        bytes: Vec<u8>,
        mime_type: String,
        caption: String,
    ) -> Result<(), String>;
}

/// Mobile-supplied inline raw image buffer (for `draw_image` reference images).
#[derive(Debug, Clone)]
pub struct MobileReferenceImage {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

/// Callback for nested live progress updates emitted from inside tools (e.g. `subagent_explore`).
pub type ProgressStepCallback = Arc<dyn Fn(ProcessStep) + Send + Sync>;

/// Session-scoped active recoverable Goal task ID (updated by `/goal` or `goal_create`/`goal_resume`).
#[derive(Debug, Clone, Default)]
pub struct ActiveGoalState {
    inner: Arc<RwLock<Option<String>>>,
}

impl ActiveGoalState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_id(task_id: impl Into<String>) -> Self {
        let id = task_id.into();
        Self {
            inner: Arc::new(RwLock::new((!id.trim().is_empty()).then_some(id))),
        }
    }

    pub fn current(&self) -> Option<String> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set(&self, next: Option<String>) {
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) =
            next.filter(|s| !s.trim().is_empty());
    }
}

#[derive(Clone)]
pub struct ToolContext {
    pub paths: RuntimePaths,
    pub config: Arc<ConfigStore>,
    pub db: Arc<An0Db>,
    pub event_bus: Option<Arc<SystemEventBus>>,
    pub llm: Arc<dyn LlmBackend>,
    pub vector: Option<Arc<VectorMemoryEngine>>,
    pub web_fetcher: Arc<WebFetchClient>,
    pub web_search: Arc<WebSearchClient>,
    pub image_deliverer: Option<Arc<dyn ImageDeliverer>>,
    pub last_resolved_paths: Arc<DashMap<String, PathBuf>>,

    pub platform: String,
    pub channel_mask: ChannelMask,
    pub user_id: String,
    pub group_id: Option<String>,
    pub is_master: bool,
    pub mobile_admin: bool,
    pub content_safety_admin: bool,

    // Layer 3 scope enforcement (Redline #1)
    pub enforce_tool_scope: bool,
    pub authorized_tool_names: HashSet<String>,
    pub authorized_master_tool_names: HashSet<String>,

    // Per-turn prompt & audit context
    pub user_message: String,
    pub original_user_message: String,
    pub request_id: String,
    pub stage: String,
    pub agent_task_id: String,

    // Approval & safety flags
    pub confirmed_pending_action: bool,
    pub skip_directory_safety: bool,
    pub approved_private_origins: Vec<String>,
    pub allow_private_network: bool,

    // Workspace root overrides (mainly for tests or custom mounts)
    pub allowed_workspace_roots: Vec<PathBuf>,
    /// Additional session-scoped read-only roots (e.g. SpillStore session directory).
    /// Readable by `workspace_read` / `workspace_search`, NEVER writable by patch/write tools.
    pub allowed_read_only_roots: Vec<PathBuf>,
    /// Session-scoped read-before-write & CAS guard shared across tool calls.
    pub observed_state: Arc<ObservedStateGate>,
    /// Optional session spill store for oversized tool outputs.
    pub spill_store: Option<Arc<SpillStore>>,
    /// Session-scoped lightweight todo list state.
    pub todo_state: TodoState,
    /// Current step counter (used by `todo_write` stale-reminder tracking).
    pub todo_step_counter: Arc<AtomicUsize>,
    /// Managed background job registry (server-wide or test-scoped).
    pub job_registry: Arc<JobRegistry>,
    /// Optional per-turn OS sandbox mode override (e.g., `ReadOnly` for triage/subagent or
    /// `DangerFullAccess` for explicit full-access mode).
    pub sandbox_mode_override: Option<ShellSandboxMode>,
    /// Per-turn tracker recording workspace file modifications and `present_file` deliverables.
    pub deliverables: DeliverablesTracker,
    /// Active isolated Git worktree for this session (updated by `enter_worktree`/`exit_worktree`).
    pub active_worktree: ActiveWorktreeState,
    /// Active recoverable Goal task ID bound to this session (updated by `/goal`, `goal_create`, `goal_resume`).
    pub active_goal: ActiveGoalState,
    /// Optional shared per-turn file checkpoint store for `workspace_undo` rollback.
    pub checkpoint_store: Option<Arc<TurnCheckpointStore>>,
    /// Optional shared on-demand LSP manager for `code_intel`.
    pub lsp_manager: Option<Arc<LspManager>>,
    /// Current subagent nesting depth (`0` = main agent, `>= 1` = inside subagent -> recursion forbidden).
    pub subagent_depth: usize,
    /// Optional live progress sink callback for tools that emit nested `ProcessStep` updates.
    pub progress_callback: Option<ProgressStepCallback>,

    // Image / draw context
    pub mobile_images: Vec<MobileReferenceImage>,
    pub extra_inline_images: Vec<InlineImage>,
    pub model_group: ModelGroup,
    pub draw_model_group: Option<ModelGroup>,
    pub allowed_model_groups: Option<Vec<ModelGroup>>,
    pub allowed_draw_model_groups: Option<Vec<ModelGroup>>,
    pub max_generated_image_bytes: usize,

    pub cancel: CancellationToken,
}

impl ToolContext {
    pub fn is_mobile(&self) -> bool {
        self.platform == "mobile_client"
    }

    pub fn actor_key(&self) -> String {
        if self.user_id.is_empty() {
            "global".to_string()
        } else if let Some(ref gid) = self.group_id {
            if gid.is_empty() {
                self.user_id.clone()
            } else {
                format!("{gid}:{}", self.user_id)
            }
        } else {
            self.user_id.clone()
        }
    }

    pub fn check_cancelled(&self) -> Result<(), ToolError> {
        if self.cancel.is_cancelled() {
            Err(ToolError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn emit_progress(&self, step: ProcessStep) {
        if let Some(ref cb) = self.progress_callback {
            cb(step);
        }
    }

    /// Spill scope key isolating spill files per user & scope/group.
    pub fn spill_scope_key(&self) -> String {
        if let Some(ref gid) = self.group_id
            && !gid.is_empty()
        {
            return format!("{}:{gid}", self.platform);
        }
        if !self.agent_task_id.is_empty() {
            return format!("{}:{}", self.platform, self.agent_task_id);
        }
        self.platform.clone()
    }

    /// Build or return an active `SpillStore` rooted under `<data_dir>/spill/`.
    pub fn effective_spill_store(&self) -> SpillStore {
        if let Some(ref s) = self.spill_store {
            return (**s).clone();
        }
        let max_age_hours = self.config.get().models.features.agent_spill_max_age_hours;
        SpillStore::from_data_dir(&self.paths.data_dir, max_age_hours)
    }

    /// Return the shared `TurnCheckpointStore` (or default under `<data_dir>/checkpoints/`).
    pub fn effective_checkpoint_store(&self) -> Arc<TurnCheckpointStore> {
        if let Some(ref s) = self.checkpoint_store {
            return Arc::clone(s);
        }
        Arc::new(TurnCheckpointStore::from_data_dir(&self.paths.data_dir))
    }

    /// Stable session key grouping turn checkpoints across turns for the same actor & platform.
    pub fn checkpoint_session_key(&self) -> String {
        format!("{}:{}", self.platform, self.actor_key())
    }

    /// Turn identifier used to bucket per-turn workspace checkpoints.
    pub fn effective_turn_id(&self) -> String {
        if !self.request_id.trim().is_empty() {
            return self.request_id.clone();
        }
        if !self.agent_task_id.trim().is_empty() {
            return self.agent_task_id.clone();
        }
        "default".to_string()
    }

    /// Return the shared `LspManager` (or a process-wide lazy default with 10-minute idle reaping).
    pub fn effective_lsp_manager(&self) -> Arc<LspManager> {
        static FALLBACK_LSP_MANAGER: LazyLock<Arc<LspManager>> =
            LazyLock::new(|| Arc::new(LspManager::default()));
        if let Some(ref m) = self.lsp_manager {
            return Arc::clone(m);
        }
        Arc::clone(&FALLBACK_LSP_MANAGER)
    }

    /// Effective workspace root for relative paths and shell commands:
    /// points to the active isolated worktree when `enter_worktree` is active,
    /// otherwise falls back to `self.paths.workspace_dir`.
    pub fn effective_workspace_dir(&self) -> PathBuf {
        self.active_worktree
            .current_path()
            .unwrap_or_else(|| self.paths.workspace_dir.clone())
    }

    /// Effective allowed workspace roots including any active isolated worktree path.
    pub fn effective_allowed_workspace_roots(&self) -> Vec<PathBuf> {
        let mut roots = self.allowed_workspace_roots.clone();
        if let Some(wt) = self.active_worktree.current_path()
            && !roots.contains(&wt)
        {
            roots.push(wt);
        }
        roots
    }

    /// Compute read-only roots including any configured `allowed_read_only_roots` plus this
    /// session's spill directory (if it already exists on disk).
    pub fn effective_read_only_roots(&self) -> Vec<PathBuf> {
        let mut roots = self.allowed_read_only_roots.clone();
        let spill_dir = self
            .effective_spill_store()
            .session_dir(&self.user_id, &self.spill_scope_key());
        if spill_dir.is_dir() && !roots.contains(&spill_dir) {
            roots.push(spill_dir);
        }
        roots
    }
}

#[derive(Debug, Clone)]
pub struct ToolExecutionOutput {
    pub success: bool,
    pub data: Value,
    pub error: Option<String>,
    pub formatted: String,
    pub protocol: NormalizedToolResult,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn permission(&self) -> ToolPermission;
    fn channels(&self) -> ChannelMask {
        ChannelMask::ALL
    }
    fn description(&self) -> &str;
    fn function_schema(&self) -> Value;

    fn validate_args(&self, _args: &Value) -> bool {
        true
    }

    /// Returns `true` if this tool call has no write side effects and may run concurrently
    /// alongside other read-only calls in the same batch. Default `false` (fail-closed).
    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    /// Declarative default risk level for this tool call (used by dynamic tools like `mcp__*`).
    fn default_risk(&self, args: &Value) -> ToolRisk {
        crate::shell_safety::classify_tool_call_risk(self.name(), args)
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError>;

    fn format_result(&self, raw: &ToolRawResult) -> String {
        match raw {
            ToolRawResult::Text(s) => s.clone(),
            ToolRawResult::Json(v) => serde_json::to_string_pretty(v).unwrap_or_default(),
        }
    }
}
