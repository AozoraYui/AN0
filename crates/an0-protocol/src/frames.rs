use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::process_trace::ProcessStep;
use crate::security::validate_request_id;
use crate::sync::{HistoryImageRef, HistorySyncBucket, HistoryUsage, MobileHistoryItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    ServerBusy,
    ConnectionLimit,
    InvalidEndpoint,
    InvalidProxy,
    HandshakeRateLimited,
    ServerAccessDenied,
}

impl RejectReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ServerBusy => "server_busy",
            Self::ConnectionLimit => "connection_limit",
            Self::InvalidEndpoint => "invalid_endpoint",
            Self::InvalidProxy => "invalid_proxy",
            Self::HandshakeRateLimited => "handshake_rate_limited",
            Self::ServerAccessDenied => "server_access_denied",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvalidateCode {
    ServerAccessRotated,
    SessionExpired,
    SessionRevoked,
    InviteRevoked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidJson,
    UnsupportedMessage,
    InvalidRequestId,
    UnsupportedFields,
    InvalidFieldType,
    InvalidFieldLength,
    InvalidFieldValue,
    RequestIdRequired,
    AuthenticationRequired,
    AuthenticationTimeout,
    AlreadyAuthenticated,
    AuthenticationFailed,
    AccountConnectionLimit,
    ServerAccessRotated,
    SessionExpired,
    SessionNotFound,
    InvalidSessionId,
    RegistrationDisabled,
    ClientKeyCannotRegister,
    OnboardingRegisterOnly,
    InvalidInviteCode,
    UsernameTaken,
    UsernameUnchanged,
    InvalidUsername,
    InvalidPassword,
    InvalidCurrentPassword,
    PasswordUnchanged,
    InvalidRecoveryCode,
    InvalidBackupTtl,
    InvalidQq,
    InvalidPairingToken,
    InvalidBindChallenge,
    AlreadyBound,
    QqAlreadyBound,
    AccountChanged,
    RateLimited,
    ServerBusy,
    InternalError,
    MessageTooLong,
    EmptyMessage,
    Busy,
    DuplicateRequestId,
    AccountDailyLimit,
    ServerDailyLimit,
    ModelGroupUnavailable,
    DrawImageUnavailable,
    DrawModelGroupUnavailable,
    DrawPresetNotFound,
    InvalidChatOptions,
    AdminRequired,
    ImageUploadInProgress,
    ImageUploadTooLarge,
    ImageUploadCapacity,
    ImageUploadNotFound,
    ImageUploadTimeout,
    InvalidImageInput,
    InvalidImageChunk,
    InvalidOutputImage,
    GifOutputUnsupported,
    RequestNotFound,
    RequestAlreadyFinishing,
    ApprovalNotFound,
    RequestTimeout,
    GenerationFailed,
    UnsafeModelOutput,
    MemorySaveFailed,
    RequestFailed,
    HistoryUnavailable,
    InvalidMediaId,
    MediaBusy,
    MediaNotFound,
    MediaTooLarge,
    MediaReadFailed,
    MediaTransferFailed,
    Forbidden,
    InvalidAdminChallenge,
    AdminChallengeExpired,
    InvalidAdminCode,
    AdminChallengeLocked,
    AdminEnrollmentUnavailable,
    AdminConfigWriteFailed,
    InviteNotFound,
    InviteLimitReached,
    InviteUsedProtected,
    InviteStillActive,
    AccountNotFound,
    InvalidAccountId,
    CannotModifyAdmin,
    CannotDeleteSelf,
    CannotDeleteAdmin,
    InvalidPresetCommand,
    InvalidPresetName,
    InvalidPresetPrompt,
    InvalidPresetAlias,
    PresetConflict,
    PresetNotFound,
    PresetLimitReached,
    PresetWriteFailed,
    FeatureUnavailable,
    ModelTestBusy,
    ModelNotFound,
    ModelDisabled,
    NoTestableModels,
    WorkspaceFileInProgress,
    WorkspaceFileNotFound,
    WorkspaceFileTooLarge,
    WorkspaceFileCapacity,
    WorkspaceFileTimeout,
    InvalidWorkspacePath,
    InvalidWorkspaceChunk,
    WorkspaceFileExists,
    WorkspaceFileIoFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    Device,
    Backup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    Ask,
    Auto,
    FullAccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Reject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryScope {
    Mobile,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySearchRole {
    All,
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTestCategory {
    Chat,
    Draw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressAction {
    Append,
    Update,
    Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadImageDecl {
    pub mime_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InlineImageInput {
    pub mime_type: String,
    pub data: String,
}

/// Complete catalog of all 45 Client -> Server frames in Mobile WS v3.
/// Deserialized strictly via `parse_client_frame` (which separates envelope `request_id`
/// and maps unknown keys / type mismatches to exact v3 error codes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum ClientFrame {
    #[serde(rename = "ping")]
    Ping {
        #[serde(default)]
        id: Option<String>,
    },
    #[serde(rename = "account.register")]
    AccountRegister {
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
        #[serde(default)]
        device_name: Option<String>,
        #[serde(default)]
        invite_code: Option<String>,
    },
    #[serde(rename = "account.login")]
    AccountLogin {
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
        #[serde(default)]
        device_name: Option<String>,
    },
    #[serde(rename = "account.session")]
    AccountSession {
        #[serde(default)]
        token: String,
        #[serde(default)]
        device_name: Option<String>,
    },
    #[serde(rename = "account.password_reset")]
    AccountPasswordReset {
        #[serde(default)]
        username: String,
        #[serde(default)]
        token: String,
        #[serde(default)]
        new_password: String,
    },
    #[serde(rename = "account.info")]
    AccountInfo {},
    #[serde(rename = "account.bind_qq")]
    AccountBindQq {
        #[serde(default)]
        qq: String,
        #[serde(default)]
        token: String,
    },
    #[serde(rename = "account.qq_bind_challenge")]
    AccountQqBindChallenge {
        #[serde(default)]
        qq: String,
    },
    #[serde(rename = "account.sessions")]
    AccountSessions {},
    #[serde(rename = "account.revoke_session")]
    AccountRevokeSession {
        #[serde(default)]
        session_id: String,
    },
    #[serde(rename = "account.backup_session")]
    AccountBackupSession {
        #[serde(default)]
        device_name: Option<String>,
        #[serde(default)]
        ttl_days: Option<u64>,
        #[serde(default)]
        never_expires: Option<bool>,
    },
    #[serde(rename = "account.revoke_backup_sessions")]
    AccountRevokeBackupSessions {},
    #[serde(rename = "account.logout")]
    AccountLogout {},
    #[serde(rename = "account.rename")]
    AccountRename { username: String },
    #[serde(rename = "account.change_password")]
    AccountChangePassword { current_password: String, new_password: String },
    #[serde(rename = "admin.enrollment.request")]
    AdminEnrollmentRequest {},
    #[serde(rename = "admin.enrollment.confirm")]
    AdminEnrollmentConfirm { code: String },
    #[serde(rename = "admin.invite.list")]
    AdminInviteList {},
    #[serde(rename = "admin.invite.create")]
    AdminInviteCreate {
        #[serde(default)]
        note: Option<String>,
        #[serde(default)]
        max_uses: Option<u64>,
        #[serde(default)]
        ttl_minutes: Option<u64>,
        #[serde(default)]
        ttl_seconds: Option<u64>,
        #[serde(default)]
        bound_qq: Option<String>,
    },
    #[serde(rename = "admin.invite.revoke")]
    AdminInviteRevoke { invite_id: String },
    #[serde(rename = "admin.invite.delete")]
    AdminInviteDelete { invite_id: String },
    #[serde(rename = "admin.invite.prune_expired")]
    AdminInvitePruneExpired {},
    #[serde(rename = "admin.invite.set_mode")]
    AdminInviteSetMode { registration_mode: String },
    #[serde(rename = "admin.account.list")]
    AdminAccountList {},
    #[serde(rename = "admin.account.bind_qq")]
    AdminAccountBindQq { account_id: String, qq: String },
    #[serde(rename = "admin.account.unbind_qq")]
    AdminAccountUnbindQq { account_id: String },
    #[serde(rename = "admin.account.rename")]
    AdminAccountRename { account_id: String, username: String },
    #[serde(rename = "admin.account.delete")]
    AdminAccountDelete { account_id: String },
    #[serde(rename = "chat.image_upload.start")]
    ChatImageUploadStart { images: Vec<UploadImageDecl> },
    #[serde(rename = "chat.image_upload.chunk")]
    ChatImageUploadChunk {
        upload_id: String,
        image_index: u64,
        offset: u64,
        data: String,
    },
    #[serde(rename = "chat.send")]
    ChatSend {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        images: Option<Vec<InlineImageInput>>,
        #[serde(default)]
        upload_id: Option<String>,
        #[serde(default)]
        model_group: Option<String>,
        #[serde(default)]
        allow_draw: Option<bool>,
        #[serde(default)]
        draw_model_group: Option<String>,
        #[serde(default)]
        draw_only: Option<bool>,
        #[serde(default)]
        draw_preset: Option<String>,
        #[serde(default)]
        approval_mode: Option<String>,
        #[serde(default)]
        workspace_files: Option<Vec<String>>,
        #[serde(default)]
        stream: Option<bool>,
    },
    #[serde(rename = "chat.cancel")]
    ChatCancel {},
    #[serde(rename = "chat.approval.decision")]
    ChatApprovalDecision { approval_id: String, decision: String },
    #[serde(rename = "chat.history")]
    ChatHistory {
        #[serde(default)]
        before_id: Option<u64>,
        #[serde(default)]
        after_id: Option<u64>,
        #[serde(default)]
        limit: Option<u64>,
        #[serde(default)]
        scope: Option<String>,
    },
    #[serde(rename = "chat.history.search")]
    ChatHistorySearch {
        query: String,
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        before_id: Option<u64>,
        #[serde(default)]
        limit: Option<u64>,
    },
    #[serde(rename = "chat.history.around")]
    ChatHistoryAround {
        target_id: u64,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        before: Option<u64>,
        #[serde(default)]
        after: Option<u64>,
    },
    #[serde(rename = "chat.history.sync_manifest")]
    ChatHistorySyncManifest {
        #[serde(default)]
        scope: Option<String>,
    },
    #[serde(rename = "chat.history.sync_range")]
    ChatHistorySyncRange {
        start_id: u64,
        end_id: u64,
        #[serde(default)]
        after_id: Option<u64>,
        #[serde(default)]
        limit: Option<u64>,
        #[serde(default)]
        scope: Option<String>,
    },
    #[serde(rename = "chat.media.get")]
    ChatMediaGet { media_id: String },
    #[serde(rename = "draw.presets")]
    DrawPresets {},
    #[serde(rename = "admin.draw_preset.upsert")]
    AdminDrawPresetUpsert {
        #[serde(default)]
        original_command: Option<String>,
        command: String,
        name: String,
        #[serde(default)]
        aliases: Option<Vec<String>>,
        prompt: String,
    },
    #[serde(rename = "admin.draw_preset.delete")]
    AdminDrawPresetDelete { command: String },
    #[serde(rename = "models.group_status")]
    ModelsGroupStatus {
        #[serde(default)]
        category: Option<String>,
        #[serde(default)]
        group: Option<String>,
    },
    #[serde(rename = "admin.models.test")]
    AdminModelsTest {
        category: String,
        group: String,
        #[serde(default)]
        provider_id: Option<String>,
        #[serde(default)]
        model_key: Option<String>,
    },
    #[serde(rename = "admin.models.test.cancel")]
    AdminModelsTestCancel {
        #[serde(default)]
        test_id: Option<String>,
    },
    // Progressive WS v4 extensions: Multi-device TaskHub & Draft Sync
    #[serde(rename = "sync.tasks.list")]
    SyncTasksList {},
    #[serde(rename = "sync.task.subscribe")]
    SyncTaskSubscribe {
        #[serde(default)]
        target_request_id: Option<String>,
    },
    #[serde(rename = "sync.task.unsubscribe")]
    SyncTaskUnsubscribe {
        #[serde(default)]
        target_request_id: Option<String>,
    },
    #[serde(rename = "sync.draft.get")]
    SyncDraftGet {},
    #[serde(rename = "sync.draft.update")]
    SyncDraftUpdate {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        cursor_pos: Option<u64>,
        #[serde(default)]
        model_group: Option<String>,
        #[serde(default)]
        allow_draw: Option<bool>,
        #[serde(default)]
        draw_only: Option<bool>,
        #[serde(default)]
        draw_preset: Option<String>,
        #[serde(default)]
        clear: Option<bool>,
    },
    // Progressive WS v4 extensions: Admin Mobile Workspace File I/O
    #[serde(rename = "workspace.file.upload.start")]
    WorkspaceFileUploadStart {
        path: String,
        size_bytes: u64,
        #[serde(default)]
        mime_type: Option<String>,
        #[serde(default)]
        overwrite: Option<bool>,
    },
    #[serde(rename = "workspace.file.upload.chunk")]
    WorkspaceFileUploadChunk {
        upload_id: String,
        offset: u64,
        data: String,
    },
    #[serde(rename = "workspace.file.list")]
    WorkspaceFileList {
        #[serde(default)]
        dir: Option<String>,
        #[serde(default)]
        scope: Option<String>,
    },
    #[serde(rename = "workspace.file.download")]
    WorkspaceFileDownload {
        path: String,
        #[serde(default)]
        scope: Option<String>,
    },
    #[serde(rename = "workspace.file.delete")]
    WorkspaceFileDelete {
        path: String,
    },
    // Phase 1 Telemetry: Admin System Events
    #[serde(rename = "admin.events.list")]
    AdminEventsList {
        #[serde(default)]
        limit: Option<u32>,
        #[serde(default)]
        category: Option<String>,
        #[serde(default)]
        severity: Option<String>,
        #[serde(default)]
        min_severity: Option<String>,
        #[serde(default)]
        unacked_only: Option<bool>,
        #[serde(default)]
        keyword: Option<String>,
        #[serde(default)]
        since_minutes: Option<i64>,
    },
    #[serde(rename = "admin.events.ack")]
    AdminEventsAck {
        #[serde(default)]
        event_id: Option<i64>,
        #[serde(default)]
        ack_all: Option<bool>,
        #[serde(default)]
        category: Option<String>,
    },
    // Stage D: Structured Interaction (ask_user_question & plan_mode)
    #[serde(rename = "chat.question.answer")]
    ChatQuestionAnswer {
        question_id: String,
        #[serde(default)]
        selected_options: Option<Vec<String>>,
        #[serde(default)]
        free_text: Option<String>,
        #[serde(default)]
        cancelled: Option<bool>,
    },
    #[serde(rename = "chat.plan.decision")]
    ChatPlanDecision {
        plan_id: String,
        decision: String,
        #[serde(default)]
        feedback: Option<String>,
    },
}

impl ClientFrame {
    pub fn is_chat_namespace(&self) -> bool {
        matches!(
            self,
            Self::ChatImageUploadStart { .. }
                | Self::ChatImageUploadChunk { .. }
                | Self::ChatSend { .. }
                | Self::ChatCancel {}
                | Self::ChatApprovalDecision { .. }
                | Self::ChatQuestionAnswer { .. }
                | Self::ChatPlanDecision { .. }
                | Self::ChatHistory { .. }
                | Self::ChatHistorySearch { .. }
                | Self::ChatHistoryAround { .. }
                | Self::ChatHistorySyncManifest { .. }
                | Self::ChatHistorySyncRange { .. }
                | Self::ChatMediaGet { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientFrameEnvelope {
    pub request_id: Option<String>,
    pub frame: ClientFrame,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameParseError {
    #[error("invalid_json")]
    InvalidJson,
    #[error("unsupported_message")]
    UnsupportedMessage { is_chat: bool, request_id: Option<String> },
    #[error("invalid_request_id")]
    InvalidRequestId { is_chat: bool },
    #[error("unsupported_fields")]
    UnsupportedFields { is_chat: bool, request_id: Option<String> },
    #[error("invalid_field_type")]
    InvalidFieldType { is_chat: bool, request_id: Option<String> },
}

impl FrameParseError {
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidJson => ErrorCode::InvalidJson,
            Self::UnsupportedMessage { .. } => ErrorCode::UnsupportedMessage,
            Self::InvalidRequestId { .. } => ErrorCode::InvalidRequestId,
            Self::UnsupportedFields { .. } => ErrorCode::UnsupportedFields,
            Self::InvalidFieldType { .. } => ErrorCode::InvalidFieldType,
        }
    }

    pub fn is_chat(&self) -> bool {
        match self {
            Self::InvalidJson => false,
            Self::UnsupportedMessage { is_chat, .. }
            | Self::InvalidRequestId { is_chat }
            | Self::UnsupportedFields { is_chat, .. }
            | Self::InvalidFieldType { is_chat, .. } => *is_chat,
        }
    }

    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::InvalidJson | Self::InvalidRequestId { .. } => None,
            Self::UnsupportedMessage { request_id, .. }
            | Self::UnsupportedFields { request_id, .. }
            | Self::InvalidFieldType { request_id, .. } => request_id.as_deref(),
        }
    }
}

fn known_client_type_fields(ty: &str) -> Option<&'static [&'static str]> {
    Some(match ty {
        "ping" => &["id"],
        "account.register" => &["username", "password", "device_name", "invite_code"],
        "account.login" => &["username", "password", "device_name"],
        "account.session" => &["token", "device_name"],
        "account.password_reset" => &["username", "token", "new_password"],
        "account.info" | "account.sessions" | "account.revoke_backup_sessions"
        | "account.logout" | "admin.enrollment.request" | "admin.invite.list"
        | "admin.invite.prune_expired" | "admin.account.list" | "chat.cancel"
        | "draw.presets" | "sync.tasks.list" | "sync.draft.get" => &[],
        "account.bind_qq" => &["qq", "token"],
        "account.qq_bind_challenge" => &["qq"],
        "account.revoke_session" => &["session_id"],
        "account.backup_session" => &["device_name", "ttl_days", "never_expires"],
        "account.rename" => &["username"],
        "account.change_password" => &["current_password", "new_password"],
        "admin.enrollment.confirm" => &["code"],
        "admin.invite.create" => &["note", "max_uses", "ttl_minutes", "ttl_seconds", "bound_qq"],
        "admin.invite.revoke" | "admin.invite.delete" => &["invite_id"],
        "admin.invite.set_mode" => &["registration_mode"],
        "admin.account.bind_qq" => &["account_id", "qq"],
        "admin.account.unbind_qq" | "admin.account.delete" => &["account_id"],
        "admin.account.rename" => &["account_id", "username"],
        "chat.image_upload.start" => &["images"],
        "chat.image_upload.chunk" => &["upload_id", "image_index", "offset", "data"],
        "chat.send" => &[
            "text",
            "images",
            "upload_id",
            "model_group",
            "allow_draw",
            "draw_model_group",
            "draw_only",
            "draw_preset",
            "approval_mode",
            "workspace_files",
            "stream",
        ],
        "chat.approval.decision" => &["approval_id", "decision"],
        "chat.history" => &["before_id", "after_id", "limit", "scope"],
        "chat.history.search" => &["query", "role", "scope", "before_id", "limit"],
        "chat.history.around" => &["target_id", "scope", "before", "after"],
        "chat.history.sync_manifest" => &["scope"],
        "chat.history.sync_range" => &["start_id", "end_id", "after_id", "limit", "scope"],
        "chat.media.get" => &["media_id"],
        "admin.draw_preset.upsert" => &["original_command", "command", "name", "aliases", "prompt"],
        "admin.draw_preset.delete" => &["command"],
        "models.group_status" => &["category", "group"],
        "admin.models.test" => &["category", "group", "provider_id", "model_key"],
        "admin.models.test.cancel" => &["test_id"],
        "sync.task.subscribe" | "sync.task.unsubscribe" => &["target_request_id"],
        "sync.draft.update" => &[
            "text",
            "cursor_pos",
            "model_group",
            "allow_draw",
            "draw_only",
            "draw_preset",
            "clear",
        ],
        "workspace.file.upload.start" => &["path", "size_bytes", "mime_type", "overwrite"],
        "workspace.file.upload.chunk" => &["upload_id", "offset", "data"],
        "workspace.file.list" => &["dir", "scope"],
        "workspace.file.download" => &["path", "scope"],
        "workspace.file.delete" => &["path"],
        "admin.events.list" => &[
            "limit",
            "category",
            "severity",
            "min_severity",
            "unacked_only",
            "keyword",
            "since_minutes",
        ],
        "admin.events.ack" => &["event_id", "ack_all", "category"],
        "chat.question.answer" => &["question_id", "selected_options", "free_text", "cancelled"],
        "chat.plan.decision" => &["plan_id", "decision", "feedback"],
        _ => return None,
    })
}

/// Strictly parses an inbound JSON text frame with exact v3 validation & error-code mapping.
pub fn parse_client_frame(raw_json: &str) -> Result<ClientFrameEnvelope, FrameParseError> {
    let mut val: Value = serde_json::from_str(raw_json).map_err(|_| FrameParseError::InvalidJson)?;
    let Some(obj) = val.as_object_mut() else {
        return Err(FrameParseError::UnsupportedMessage { is_chat: false, request_id: None });
    };
    let Some(ty) = obj.get("type").and_then(Value::as_str).map(ToString::to_string) else {
        return Err(FrameParseError::UnsupportedMessage { is_chat: false, request_id: None });
    };
    let is_chat = ty.starts_with("chat.");
    let request_id = match obj.remove("request_id") {
        None => None,
        Some(Value::String(s)) if validate_request_id(&s) => Some(s),
        Some(_) => return Err(FrameParseError::InvalidRequestId { is_chat }),
    };
    let Some(allowed_fields) = known_client_type_fields(&ty) else {
        return Err(FrameParseError::UnsupportedMessage { is_chat, request_id });
    };
    for (key, field_val) in obj.iter() {
        if key == "type" {
            continue;
        }
        if !allowed_fields.contains(&key.as_str()) {
            return Err(FrameParseError::UnsupportedFields { is_chat, request_id });
        }
        // In Mobile WS v3, explicit JSON `null` on any known field is a type error (`invalid_field_type`),
        // never treated as an omitted field.
        if field_val.is_null() {
            return Err(FrameParseError::InvalidFieldType { is_chat, request_id });
        }
    }
    let frame: ClientFrame = serde_json::from_value(val)
        .map_err(|_| FrameParseError::InvalidFieldType { is_chat, request_id: request_id.clone() })?;
    Ok(ClientFrameEnvelope { request_id, frame })
}

// ============================================================================
// Server -> Client Shared DTOs & All 63 ServerFrame Variants
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelGroupsHello {
    pub default: String,
    pub available: Vec<String>,
    pub draw_default: String,
    pub draw_available: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerLimits {
    pub max_text_chars: usize,
    pub auth_timeout_seconds: u64,
    pub request_timeout_seconds: u64,
    pub max_message_bytes: usize,
    pub max_frame_bytes: usize,
    pub max_image_chunk_bytes: usize,
    pub max_output_image_bytes: usize,
}

/// Exact 40 capability flags emitted by `server.hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerFeatures {
    pub text_chat: bool,
    pub markdown: bool,
    pub app_update: bool,
    pub qq_binding: bool,
    pub qq_self_bind: bool,
    pub invite_prebind_qq: bool,
    pub admin_user_qq_binding: bool,
    pub admin_user_management: bool,
    pub onboarding_login: bool,
    pub invite_prune_expired: bool,
    pub image_input: bool,
    pub chunked_image_upload: bool,
    pub tool_calling: bool,
    pub role_scoped_tools: bool,
    pub chat_options: bool,
    pub password_reset: bool,
    pub password_change: bool,
    pub username_change: bool,
    pub draw_image: bool,
    pub draw_only: bool,
    pub draw_presets: bool,
    pub admin_draw_presets: bool,
    pub output_images: bool,
    pub admin_enrollment: bool,
    pub admin_tools: bool,
    pub approval_modes: bool,
    pub interactive_approval: bool,
    pub chat_process_trace: bool,
    pub backup_session: bool,
    pub backup_session_ttl: bool,
    pub invite_codes: bool,
    pub streaming: bool,
    pub history_pagination: bool,
    pub history_search: bool,
    pub history_around: bool,
    pub history_images: bool,
    pub history_sync: bool,
    pub model_group_status: bool,
    pub admin_model_test: bool,
    pub request_id_required: bool,
    #[serde(default)]
    pub multi_device_sync: bool,
    #[serde(default)]
    pub cross_device_approval: bool,
    #[serde(default)]
    pub draft_sync: bool,
    #[serde(default)]
    pub workspace_file_io: bool,
    #[serde(default)]
    pub system_events: bool,
    #[serde(default)]
    pub structured_interaction: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerHello {
    pub protocol: u32,
    pub registration_enabled: bool,
    pub registration_mode: String,
    pub invite_required: bool,
    pub onboarding_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarding_expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarding_ttl_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_releases_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_releases_direct_url: Option<String>,
    pub authentication: Vec<String>,
    pub model_groups: ModelGroupsHello,
    pub limits: ServerLimits,
    pub features: ServerFeatures,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub id: String,
    pub username: String,
    pub qq_user_id: Option<String>,
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySummary {
    pub shared_with_qq: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SessionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub never_expires: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySearchItem {
    pub id: i64,
    pub role: String,
    pub snippet: String,
    pub date: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawPresetItem {
    pub command: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub prompt: String,
    pub prompt_preview: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelStatusEntry {
    pub provider_id: String,
    pub model_key: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub display_name: String,
    pub provider_name: String,
    pub disabled: bool,
    pub multimodal: bool,
    pub per_call: bool,
    pub success_count: u64,
    pub fail_count: u64,
    pub total_count: u64,
    pub success_rate: Option<f64>,
    pub avg_latency_ms: Option<u64>,
    pub last_used_ms: Option<i64>,
    #[serde(default)]
    pub cooldown_remaining_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelTestTarget {
    pub provider_id: String,
    pub model_key: String,
    pub model_id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteStatusItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_code: Option<String>,
    pub invite_code_hint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_code: Option<String>,
    pub access_code_hint: String,
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_qq: Option<String>,
    pub max_uses: u64,
    pub used_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    pub ttl_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApprovalSnapshot {
    pub approval_id: String,
    pub request_id: String,
    pub tool: String,
    pub title: String,
    pub risk: String,
    pub reason: String,
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub expires_at: i64,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTaskSummary {
    pub request_id: String,
    pub origin_device: String,
    pub phase: String,
    pub model_group: String,
    pub draw_only: bool,
    pub detached: bool,
    #[serde(default)]
    pub started_at: i64,
    pub step_count: usize,
    pub steps: Vec<ProcessStep>,
    pub pending_approvals: Vec<PendingApprovalSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDraftState {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_pos: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_draw: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draw_preset: Option<String>,
    pub updated_by_device: String,
    pub updated_at: i64,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceChangeSummary {
    pub path: String,
    pub kind: String,
    pub added_lines: usize,
    pub deleted_lines: usize,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverableSummary {
    pub path: String,
    pub title: String,
    pub description: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFileEntry {
    pub path: String,
    pub size_bytes: u64,
    pub is_dir: bool,
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemEventItem {
    pub id: i64,
    pub ts_ms: i64,
    pub last_ts_ms: i64,
    pub category: String,
    pub severity: String,
    pub source: String,
    pub count: i64,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminAccountItem {
    pub id: String,
    pub username: String,
    pub qq_user_id: Option<String>,
    pub is_admin: bool,
    pub online: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_client_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_at: Option<i64>,
}

/// Complete catalog of all 63 Server -> Client frames in Mobile WS v3.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerFrame {
    #[serde(rename = "server.hello")]
    ServerHello(Box<ServerHello>),
    #[serde(rename = "pong")]
    Pong {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    #[serde(rename = "error")]
    Error {
        code: ErrorCode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    #[serde(rename = "chat.error")]
    ChatError {
        code: ErrorCode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    #[serde(rename = "account.authenticated")]
    AccountAuthenticated {
        protocol: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        account: AccountSummary,
        memory: MemorySummary,
        session: SessionInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_access_code: Option<String>,
    },
    #[serde(rename = "account.password_reset.completed")]
    AccountPasswordResetCompleted { request_id: String },
    #[serde(rename = "account.info")]
    AccountInfo {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        account: AccountSummary,
        memory: MemorySummary,
    },
    #[serde(rename = "account.sessions")]
    AccountSessions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        sessions: Vec<SessionInfo>,
    },
    #[serde(rename = "account.backup_session")]
    AccountBackupSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        account: AccountSummary,
        session: SessionInfo,
    },
    #[serde(rename = "account.backup_sessions_revoked")]
    AccountBackupSessionsRevoked {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        revoked_count: usize,
        session_ids: Vec<String>,
    },
    #[serde(rename = "account.session_revoked")]
    AccountSessionRevoked {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session_id: String,
    },
    #[serde(rename = "account.logged_out")]
    AccountLoggedOut {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    #[serde(rename = "account.bound")]
    AccountBound {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        account: AccountSummary,
        memory: MemorySummary,
    },
    #[serde(rename = "account.qq_bind_challenge")]
    AccountQqBindChallenge {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        qq: String,
        username: String,
        code: String,
        command: String,
        expires_at: i64,
        ttl_seconds: u64,
    },
    #[serde(rename = "account.renamed")]
    AccountRenamed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        account: AccountSummary,
        previous_username: String,
    },
    #[serde(rename = "account.changed")]
    AccountChanged { account: AccountSummary, memory: MemorySummary },
    #[serde(rename = "account.role_changed")]
    AccountRoleChanged { account: AccountSummary },
    #[serde(rename = "account.invalidated")]
    AccountInvalidated { code: InvalidateCode },
    #[serde(rename = "chat.image_upload.ready")]
    ChatImageUploadReady {
        request_id: String,
        upload_id: String,
        image_index: usize,
        next_offset: u64,
    },
    #[serde(rename = "chat.image_upload.chunk_accepted")]
    ChatImageUploadChunkAccepted {
        request_id: String,
        upload_id: String,
        image_index: usize,
        next_offset: u64,
    },
    #[serde(rename = "chat.image_upload.completed")]
    ChatImageUploadCompleted { request_id: String, upload_id: String, total_bytes: u64 },
    #[serde(rename = "chat.started")]
    ChatStarted { request_id: String },
    #[serde(rename = "chat.delta")]
    ChatDelta { request_id: String, delta: String },
    #[serde(rename = "chat.progress")]
    ChatProgress {
        request_id: String,
        action: ProgressAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<ProcessStep>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps: Option<Vec<ProcessStep>>,
    },
    #[serde(rename = "chat.approval.required")]
    ChatApprovalRequired {
        request_id: String,
        approval_id: String,
        tool: String,
        title: String,
        risk: String,
        reason: String,
        preview: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        expires_at: i64,
        timeout_ms: u64,
    },
    #[serde(rename = "chat.approval.resolved")]
    ChatApprovalResolved {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        approval_id: String,
        decision: String,
    },
    #[serde(rename = "chat.image.start")]
    ChatImageStart {
        request_id: String,
        image_id: String,
        mime_type: String,
        size_bytes: u64,
        caption: String,
    },
    #[serde(rename = "chat.image.chunk")]
    ChatImageChunk { request_id: String, image_id: String, offset: u64, data: String },
    #[serde(rename = "chat.image.end")]
    ChatImageEnd { request_id: String, image_id: String, size_bytes: u64 },
    #[serde(rename = "chat.done")]
    ChatDone {
        request_id: String,
        text: String,
        format: String,
        saved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draw_only: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draw_preset: Option<String>,
        date: String,
        created_at_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_images: Option<Vec<HistoryImageRef>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assistant_images: Option<Vec<HistoryImageRef>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process_steps: Option<Vec<ProcessStep>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<HistoryUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_changes: Option<Vec<WorkspaceChangeSummary>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deliverables: Option<Vec<DeliverableSummary>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint_turn_id: Option<String>,
    },
    #[serde(rename = "chat.blocked")]
    ChatBlocked { request_id: String, message: String },
    #[serde(rename = "chat.cancelled")]
    ChatCancelled { request_id: String },
    #[serde(rename = "chat.history")]
    ChatHistory {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        items: Vec<MobileHistoryItem>,
        has_more: bool,
        next_before_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_after_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direction: Option<String>,
        scope: String,
    },
    #[serde(rename = "chat.history.search")]
    ChatHistorySearch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        query: String,
        role: String,
        scope: String,
        items: Vec<HistorySearchItem>,
        has_more: bool,
        next_before_id: Option<i64>,
        scanned_limit_reached: bool,
    },
    #[serde(rename = "chat.history.around")]
    ChatHistoryAround {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        target_id: i64,
        found: bool,
        items: Vec<MobileHistoryItem>,
        has_older: bool,
        has_newer: bool,
        next_before_id: Option<i64>,
        next_after_id: Option<i64>,
        scope: String,
    },
    #[serde(rename = "chat.history.sync_manifest")]
    ChatHistorySyncManifest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        scope: String,
        owner_key: String,
        bucket_size: i64,
        total_count: usize,
        mobile_count: usize,
        qq_count: usize,
        min_id: Option<i64>,
        max_id: Option<i64>,
        buckets: Vec<HistorySyncBucket>,
    },
    #[serde(rename = "chat.history.sync_range")]
    ChatHistorySyncRange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        scope: String,
        start_id: i64,
        end_id: i64,
        items: Vec<MobileHistoryItem>,
        has_more: bool,
        next_after_id: Option<i64>,
    },
    #[serde(rename = "chat.media.start")]
    ChatMediaStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        media_id: String,
        mime_type: String,
        size_bytes: u64,
    },
    #[serde(rename = "chat.media.chunk")]
    ChatMediaChunk {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        media_id: String,
        offset: u64,
        data: String,
    },
    #[serde(rename = "chat.media.end")]
    ChatMediaEnd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        media_id: String,
        size_bytes: u64,
    },
    #[serde(rename = "draw.presets")]
    DrawPresets {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        generated_at: i64,
        presets: Vec<DrawPresetItem>,
    },
    #[serde(rename = "models.group_status")]
    ModelsGroupStatus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        generated_at: i64,
        chat_groups: BTreeMap<String, Vec<ModelStatusEntry>>,
        draw_groups: BTreeMap<String, Vec<ModelStatusEntry>>,
    },
    #[serde(rename = "admin.enrollment.pending")]
    AdminEnrollmentPending {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        expires_at: i64,
    },
    #[serde(rename = "admin.enrollment.completed")]
    AdminEnrollmentCompleted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        account: AccountSummary,
    },
    #[serde(rename = "admin.enrollment.already_admin")]
    AdminEnrollmentAlreadyAdmin {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        account: AccountSummary,
    },
    #[serde(rename = "admin.invite.list")]
    AdminInviteList {
        request_id: String,
        registration_mode: String,
        invite_ttl_seconds: u64,
        min_invite_ttl_seconds: u64,
        max_invite_ttl_seconds: u64,
        invites: Vec<InviteStatusItem>,
    },
    #[serde(rename = "admin.invite.created")]
    AdminInviteCreated {
        request_id: String,
        registration_mode: String,
        invite: InviteStatusItem,
    },
    #[serde(rename = "admin.invite.revoked")]
    AdminInviteRevoked { request_id: String, invite_id: String, revoked_at: i64 },
    #[serde(rename = "admin.invite.deleted")]
    AdminInviteDeleted { request_id: String, invite_id: String },
    #[serde(rename = "admin.invite.pruned")]
    AdminInvitePruned { request_id: String, deleted_count: usize },
    #[serde(rename = "admin.invite.mode_updated")]
    AdminInviteModeUpdated { request_id: String, registration_mode: String },
    #[serde(rename = "admin.account.list")]
    AdminAccountList { request_id: String, accounts: Vec<AdminAccountItem> },
    #[serde(rename = "admin.account.qq_bound")]
    AdminAccountQqBound { request_id: String, account: AdminAccountItem },
    #[serde(rename = "admin.account.qq_unbound")]
    AdminAccountQqUnbound { request_id: String, account: AdminAccountItem },
    #[serde(rename = "admin.account.renamed")]
    AdminAccountRenamed {
        request_id: String,
        previous_username: String,
        account: AdminAccountItem,
    },
    #[serde(rename = "admin.account.deleted")]
    AdminAccountDeleted { request_id: String, account_id: String, username: String },
    #[serde(rename = "admin.draw_preset.saved")]
    AdminDrawPresetSaved {
        request_id: String,
        action: String,
        preset: DrawPresetItem,
        generated_at: i64,
        presets: Vec<DrawPresetItem>,
    },
    #[serde(rename = "admin.draw_preset.deleted")]
    AdminDrawPresetDeleted {
        request_id: String,
        command: String,
        generated_at: i64,
        presets: Vec<DrawPresetItem>,
    },
    #[serde(rename = "admin.models.test.started")]
    AdminModelsTestStarted {
        request_id: String,
        test_id: String,
        category: String,
        group: String,
        total: usize,
        targets: Vec<ModelTestTarget>,
    },
    #[serde(rename = "admin.models.test.progress")]
    AdminModelsTestProgress {
        test_id: String,
        category: String,
        group: String,
        provider_id: String,
        model_key: String,
        status: String,
        completed: usize,
        total: usize,
    },
    #[serde(rename = "admin.models.test.result")]
    AdminModelsTestResult {
        test_id: String,
        category: String,
        group: String,
        provider_id: String,
        model_key: String,
        model_id: String,
        display_name: String,
        success: bool,
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<ModelStatusEntry>,
        completed: usize,
        total: usize,
    },
    #[serde(rename = "admin.models.test.done")]
    AdminModelsTestDone {
        test_id: String,
        category: String,
        group: String,
        cancelled: bool,
        completed: usize,
        total: usize,
        success_count: usize,
        fail_count: usize,
        generated_at: i64,
        chat_groups: BTreeMap<String, Vec<ModelStatusEntry>>,
        draw_groups: BTreeMap<String, Vec<ModelStatusEntry>>,
    },
    #[serde(rename = "admin.models.test.cancelled")]
    AdminModelsTestCancelled {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        test_id: Option<String>,
        cancelled: bool,
    },
    // Progressive WS v4 Server -> Client frames: TaskHub & Draft Sync
    #[serde(rename = "sync.tasks.snapshot")]
    SyncTasksSnapshot {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        tasks: Vec<ActiveTaskSummary>,
    },
    #[serde(rename = "sync.task.subscribed")]
    SyncTaskSubscribed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_request_id: Option<String>,
        tasks: Vec<ActiveTaskSummary>,
    },
    #[serde(rename = "sync.task.unsubscribed")]
    SyncTaskUnsubscribed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_request_id: Option<String>,
    },
    #[serde(rename = "sync.draft.state")]
    SyncDraftState {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draft: Option<SyncDraftState>,
    },
    #[serde(rename = "sync.draft.changed")]
    SyncDraftChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draft: Option<SyncDraftState>,
    },
    // Progressive WS v4 Server -> Client frames: Admin Workspace File I/O
    #[serde(rename = "workspace.file.upload.ready")]
    WorkspaceFileUploadReady {
        request_id: String,
        upload_id: String,
        path: String,
        next_offset: u64,
        max_chunk_bytes: usize,
    },
    #[serde(rename = "workspace.file.upload.chunk_accepted")]
    WorkspaceFileUploadChunkAccepted {
        request_id: String,
        upload_id: String,
        next_offset: u64,
    },
    #[serde(rename = "workspace.file.upload.completed")]
    WorkspaceFileUploadCompleted {
        request_id: String,
        upload_id: String,
        path: String,
        size_bytes: u64,
        sha256: String,
    },
    #[serde(rename = "workspace.file.list")]
    WorkspaceFileList {
        request_id: String,
        scope: String,
        dir: String,
        root_rel: String,
        files: Vec<WorkspaceFileEntry>,
    },
    #[serde(rename = "workspace.file.download.start")]
    WorkspaceFileDownloadStart {
        request_id: String,
        path: String,
        size_bytes: u64,
        sha256: String,
    },
    #[serde(rename = "workspace.file.download.chunk")]
    WorkspaceFileDownloadChunk {
        request_id: String,
        path: String,
        offset: u64,
        data: String,
    },
    #[serde(rename = "workspace.file.download.end")]
    WorkspaceFileDownloadEnd {
        request_id: String,
        path: String,
        size_bytes: u64,
        sha256: String,
    },
    #[serde(rename = "workspace.file.deleted")]
    WorkspaceFileDeleted {
        request_id: String,
        path: String,
    },
    // Phase 1 Telemetry: Admin System Events
    #[serde(rename = "system.event")]
    SystemEvent {
        event: SystemEventItem,
        unacked_alert_count: i64,
    },
    #[serde(rename = "admin.events.list.result")]
    AdminEventsListResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        events: Vec<SystemEventItem>,
        total: i64,
        unacked_total: i64,
        unacked_alert_count: i64,
    },
    #[serde(rename = "admin.events.ack.result")]
    AdminEventsAckResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        acked_count: usize,
        unacked_total: i64,
        unacked_alert_count: i64,
    },
    // Stage D: Structured Interaction (ask_user_question & plan_mode)
    #[serde(rename = "chat.question.request")]
    ChatQuestionRequest {
        request_id: String,
        question_id: String,
        question: String,
        options: Vec<String>,
        multi_select: bool,
        allow_free_text: bool,
        timeout_ms: u64,
    },
    #[serde(rename = "chat.question.resolved")]
    ChatQuestionResolved {
        request_id: String,
        question_id: String,
        status: String,
    },
    #[serde(rename = "chat.plan.review")]
    ChatPlanReview {
        request_id: String,
        plan_id: String,
        title: String,
        plan_markdown: String,
        timeout_ms: u64,
    },
    #[serde(rename = "chat.plan.resolved")]
    ChatPlanResolved {
        request_id: String,
        plan_id: String,
        decision: String,
    },
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn enforces_strict_field_whitelists_and_types() {
        let ok = parse_client_frame(
            r#"{"type":"chat.send","request_id":"req-1","text":"hi","allow_draw":true}"#,
        )
        .unwrap();
        assert_eq!(ok.request_id.as_deref(), Some("req-1"));
        assert!(matches!(ok.frame, ClientFrame::ChatSend { allow_draw: Some(true), .. }));

        // Stringified boolean MUST fail with InvalidFieldType
        let bad_type = parse_client_frame(
            r#"{"type":"chat.send","request_id":"req-2","text":"hi","allow_draw":"true"}"#,
        )
        .unwrap_err();
        assert_eq!(bad_type.error_code(), ErrorCode::InvalidFieldType);
        assert!(bad_type.is_chat());

        // Explicit null on optional field MUST fail with InvalidFieldType
        let bad_null = parse_client_frame(
            r#"{"type":"chat.send","request_id":"req-2b","text":null}"#,
        )
        .unwrap_err();
        assert_eq!(bad_null.error_code(), ErrorCode::InvalidFieldType);
        assert!(bad_null.is_chat());

        // Unknown field MUST fail with UnsupportedFields
        let bad_field = parse_client_frame(
            r#"{"type":"chat.send","request_id":"req-3","text":"hi","evil":1}"#,
        )
        .unwrap_err();
        assert_eq!(bad_field.error_code(), ErrorCode::UnsupportedFields);

        // Invalid request_id MUST fail with InvalidRequestId and strip request_id
        let bad_req = parse_client_frame(r#"{"type":"chat.send","request_id":"bad id!"}"#).unwrap_err();
        assert_eq!(bad_req.error_code(), ErrorCode::InvalidRequestId);
        assert_eq!(bad_req.request_id(), None);

        // Unknown type
        let bad_ty = parse_client_frame(r#"{"type":"evil.op","request_id":"r1"}"#).unwrap_err();
        assert_eq!(bad_ty.error_code(), ErrorCode::UnsupportedMessage);

        // Progressive WS v4 frames parse cleanly and still reject unknown fields / explicit nulls
        let sub = parse_client_frame(
            r#"{"type":"sync.task.subscribe","request_id":"sub-1","target_request_id":"chat-99"}"#,
        )
        .unwrap();
        assert_eq!(sub.request_id.as_deref(), Some("sub-1"));
        assert!(matches!(
            sub.frame,
            ClientFrame::SyncTaskSubscribe { target_request_id: Some(ref t) } if t == "chat-99"
        ));

        let ws_up = parse_client_frame(
            r#"{"type":"workspace.file.upload.start","request_id":"up-1","path":"reports/a.csv","size_bytes":128,"overwrite":true}"#,
        )
        .unwrap();
        assert!(matches!(
            ws_up.frame,
            ClientFrame::WorkspaceFileUploadStart { size_bytes: 128, overwrite: Some(true), .. }
        ));
    }
}
