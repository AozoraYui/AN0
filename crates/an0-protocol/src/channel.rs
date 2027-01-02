use bitflags::bitflags;
use serde::{Deserialize, Serialize};
use serde_json::Value;

bitflags! {
    /// Declarative capability matrix eliminating scattered platform-specific branches.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct ChannelCapabilities: u64 {
        const NUMERIC_QQ_VERIFIED  = 1 << 0;
        const QUOTE_IN_GROUP       = 1 << 1;
        const NO_URLS_IN_TEXT      = 1 << 2;
        const FORWARD_MSG_SEND     = 1 << 3;
        const EMOJI_REACTION       = 1 << 4;
        const LIVE_GROUP_LIST      = 1 << 5;
        const FULL_MEMBER_LIST     = 1 << 6;
        const GROUP_REQUEST_HANDLE = 1 << 7;
        const GROUP_FILE_BROWSE    = 1 << 8;
        const FILE_UPLOAD          = 1 << 9;
        const PROACTIVE_GROUP_SEND = 1 << 10;
        const GROUP_LEAVE          = 1 << 11;
        /// Platform issues bot-scoped opaque OpenIDs requiring identity linking to share memory.
        const OPAQUE_USER_ID       = 1 << 12;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformSource {
    MobileClient,
    QqOneBot,
    QqOfficialBot,
    ExternalPlugin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageSegment {
    Text { text: String },
    At { user_id: String, nickname: Option<String> },
    Reply { message_id: String },
    Image { url: Option<String>, base64: Option<String>, mime_type: Option<String> },
    Face { id: String, name: Option<String>, url: Option<String> },
    File { name: String, url: Option<String>, size_bytes: Option<u64> },
    Forward { resid: Option<String>, nodes: Vec<ForwardNode> },
    Card { format: String, raw: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardNode {
    pub sender_id: String,
    pub sender_name: String,
    pub timestamp: Option<i64>,
    pub segments: Vec<MessageSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum ChannelEvent {
    Message {
        plugin_id: String,
        bot_id: String,
        platform: PlatformSource,
        message_id: String,
        group_id: Option<String>,
        user_id: String,
        nickname: String,
        is_master: bool,
        sender_role: Option<String>,
        timestamp_ms: i64,
        segments: Vec<MessageSegment>,
        reply_context_token: Option<String>,
    },
    Recall {
        plugin_id: String,
        bot_id: String,
        group_id: Option<String>,
        user_id: String,
        operator_id: String,
        message_id: String,
    },
    GroupMemberIncrease {
        plugin_id: String,
        bot_id: String,
        group_id: String,
        user_id: String,
        operator_id: Option<String>,
        nickname: Option<String>,
        timestamp_ms: i64,
    },
    GroupJoinRequest {
        plugin_id: String,
        bot_id: String,
        group_id: String,
        user_id: String,
        flag: String,
        sub_type: String,
        comment: String,
        nickname: Option<String>,
        timestamp_ms: i64,
    },
    GroupBan {
        plugin_id: String,
        bot_id: String,
        group_id: String,
        user_id: String,
        duration_seconds: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundMessage {
    pub target_group_id: Option<String>,
    pub target_user_id: Option<String>,
    pub quote_message_id: Option<String>,
    pub reply_context_token: Option<String>,
    pub recall_after_seconds: Option<u32>,
    pub segments: Vec<MessageSegment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryErrorKind {
    ContentRejected,
    Transport,
    InvalidRequest,
    Unsupported,
    Ambiguous,
}

fn default_plugin_tool_permission() -> String {
    "master".to_string()
}

fn default_plugin_tool_channels() -> Vec<String> {
    vec!["group".to_string(), "private".to_string()]
}

fn default_skill_priority() -> f64 {
    50.0
}

fn default_skill_audience() -> String {
    "any".to_string()
}

/// Declarative tool schema registered dynamically by an external channel plugin over JSON-RPC 2.0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginToolDefinition {
    pub name: String,
    pub description: String,
    /// OpenAI function-calling `parameters` JSON Schema object.
    #[serde(default = "default_empty_object_schema")]
    pub parameters: Value,
    /// `"master"` (default fail-closed), `"everyone"`, or `"all"`.
    #[serde(default = "default_plugin_tool_permission")]
    pub permission: String,
    /// Allowed channel scopes: `["group", "private"]` (optional `"mobile"` / `"cli"`).
    #[serde(default = "default_plugin_tool_channels")]
    pub channels: Vec<String>,
    /// Whether this tool has no side effects and is safe for concurrent batch execution.
    #[serde(default)]
    pub read_only: bool,
    /// Explicit risk level override: `"low"` | `"medium"` | `"high"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_level: Option<String>,
    /// When `true`, AN0 core enforces interactive `pending_actions` confirmation before invoking.
    #[serde(default)]
    pub requires_confirmation: bool,
}

fn default_empty_object_schema() -> Value {
    serde_json::json!({ "type": "object", "properties": {} })
}

/// Execution context forwarded by AN0 core to a channel plugin during `channel.call_tool`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginToolCallContext {
    pub plugin_id: String,
    pub bot_id: String,
    pub platform: PlatformSource,
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub is_master: bool,
    #[serde(default)]
    pub confirmed_pending_action: bool,
    #[serde(default)]
    pub user_message: String,
    #[serde(default)]
    pub request_id: String,
}

/// Skill document supplied by an external channel plugin during `channel.register`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginSkillDocument {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default = "default_skill_priority")]
    pub priority: f64,
    #[serde(default = "default_skill_audience")]
    pub audience: String,
    pub body: String,
}

/// Handshake payload sent by plug-and-play channel adapter plugins over UDS / loopback WS.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelRegistration {
    pub plugin_id: String,
    pub bot_id: String,
    pub display_name: String,
    pub platform: PlatformSource,
    pub capabilities: u64,
    pub protocol_version: u32,
    #[serde(default)]
    pub exposed_tools: Vec<String>,
    #[serde(default)]
    pub tool_definitions: Vec<PluginToolDefinition>,
    #[serde(default)]
    pub skills: Vec<PluginSkillDocument>,
    #[serde(default)]
    pub prompt_instructions: Vec<String>,
}

/// JSON-RPC 2.0 request envelope over local UDS / authenticated loopback WS plugin bus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginRpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginRpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PluginRpcError>,
}
