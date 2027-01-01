use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use an0_channel::format_group_alias_records;
use an0_net::{FetchOptions, fetch_http_manual_redirects};
use an0_storage::PendingActionRow;
use an0_tools::{
    ChannelMask, PathCheckOptions, Tool, ToolContext, ToolError, ToolPermission, ToolRawResult,
    ToolRegistry, check_path_allowed, check_path_allowed_for_write, get_allowed_workspace_roots,
};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::onebot::OneBotTransport;

const QQ_CHANNEL_MASK: ChannelMask = ChannelMask::QQ_GROUP.union(ChannelMask::QQ_PRIVATE);
const MAX_TAR_SEND_BYTES: u64 = 200 * 1024 * 1024; // 200 MiB
const PENDING_ACTION_TTL_MS: i64 = 180_000;

/// Exact 20 QQ-exclusive tool names (17 core + 20 QQ = 37/37 in `an0-tools::ALL_KNOWN_SKILL_TOOLS`).
pub const NAPCAT_QQ_TOOL_NAMES: &[&str] = &[
    "group_chat_context",
    "group_chat_digest",
    "group_member_aliases",
    "group_mute",
    "group_whole_mute",
    "group_kick",
    "group_set_card",
    "group_set_title",
    "group_essence",
    "group_member_list",
    "group_member_resolve",
    "group_request_list",
    "group_request_handle",
    "group_send_message",
    "group_leave",
    "qq_user_lookup",
    "file_send",
    "file_download",
    "group_file_list",
    "group_file_download",
];

fn id_param(s: &str) -> Value {
    s.trim()
        .parse::<i64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::from(s.trim()))
}

fn resolve_group_id(args: &Value, ctx: &ToolContext) -> Option<String> {
    args.get("group_id")
        .and_then(|v| match v {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .or_else(|| ctx.group_id.clone().filter(|g| !g.trim().is_empty()))
}

async fn require_high_risk_confirmation(
    tool_name: &str,
    summary: &str,
    args: &Value,
    ctx: &ToolContext,
) -> Result<Option<ToolRawResult>, ToolError> {
    if ctx.confirmed_pending_action {
        return Ok(None);
    }
    let now_ms = Utc::now().timestamp_millis();
    let pending_id = format!("act_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let payload_json = serde_json::to_string(args).unwrap_or_else(|_| "{}".into());
    ctx.db
        .save_pending_action(PendingActionRow {
            pending_id: pending_id.clone(),
            user_id: ctx.user_id.clone(),
            group_id: ctx.group_id.clone(),
            action_type: tool_name.to_string(),
            risk_level: "high".to_string(),
            payload_json,
            created_at: now_ms,
            expires_at: now_ms + PENDING_ACTION_TTL_MS,
            claimed_until: None,
        })
        .await
        .map_err(|e| ToolError::Failed(e.to_string()))?;

    Ok(Some(ToolRawResult::Json(json!({
        "ok": false,
        "status": "waiting",
        "pending": true,
        "needs_confirmation": true,
        "requires_confirmation": true,
        "pending_id": pending_id,
        "summary": format!("高风险操作 {tool_name} 需要明确确认：{summary}。请在 180 秒内回复「确认执行」或「取消」。"),
    }))))
}

/// Registers all 20 NapCat QQ-exclusive tools (strictly scoped to `ChannelMask::QQ_GROUP | QQ_PRIVATE`).
pub fn register_napcat_qq_tools(registry: &mut ToolRegistry, transport: Arc<dyn OneBotTransport>) {
    registry.register(Arc::new(GroupChatContextTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupChatDigestTool));
    registry.register(Arc::new(GroupMemberAliasesTool));
    registry.register(Arc::new(GroupMuteTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupWholeMuteTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupKickTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupSetCardTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupSetTitleTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupEssenceTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupMemberListTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupMemberResolveTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupRequestListTool));
    registry.register(Arc::new(GroupRequestHandleTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupSendMessageTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupLeaveTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(QqUserLookupTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(FileSendTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(FileDownloadTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupFileListTool {
        transport: Arc::clone(&transport),
    }));
    registry.register(Arc::new(GroupFileDownloadTool { transport }));
}

// =========================================================================
// 1. group_chat_context
// =========================================================================
struct GroupChatContextTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupChatContextTool {
    fn name(&self) -> &'static str {
        "group_chat_context"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Everyone
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "查询当前或指定 QQ 群最近的公开聊天记录上下文。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_chat_context",
                "description": "获取 QQ 群最近聊天记录。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "user_id": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                    }
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        if !ctx.is_master && ctx.group_id.as_deref() != Some(gid.as_str()) {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "普通成员仅可读取当前群聊记录" })));
        }
        let uid = args.get("user_id").and_then(Value::as_str);
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(30).clamp(1, 100) as usize;
        let rows = ctx
            .db
            .get_group_message_logs(Some(&gid), uid, limit)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        if rows.is_empty()
            && let Ok(live) = self
                .transport
                .call_action("get_group_msg_history", json!({ "group_id": id_param(&gid), "count": limit }))
                .await
        {
            return Ok(ToolRawResult::Json(json!({
                "ok": true,
                "source": "onebot_live",
                "group_id": gid,
                "data": live,
            })));
        }
        let lines: Vec<String> = rows
            .iter()
            .map(|r| {
                let img = if r.image_summary.is_empty() {
                    String::new()
                } else {
                    format!(" [图: {}]", r.image_summary)
                };
                format!("[{}] {}({}): {}{img}", r.created_at, r.nickname, r.user_id, r.normalized_text)
            })
            .collect();
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "group_id": gid,
            "count": lines.len(),
            "text": lines.join("\n"),
        })))
    }
}

// =========================================================================
// 2. group_chat_digest
// =========================================================================
struct GroupChatDigestTool;

#[async_trait]
impl Tool for GroupChatDigestTool {
    fn name(&self) -> &'static str {
        "group_chat_digest"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Everyone
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "按上限汇总分析 QQ 群聊记录（话题、活跃成员与关键消息）。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_chat_digest",
                "description": "汇总 QQ 群近期消息统计与摘要素材。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 10, "maximum": 500 }
                    }
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        if !ctx.is_master && ctx.group_id.as_deref() != Some(gid.as_str()) {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "普通成员仅可汇总当前群聊" })));
        }
        let max_cfg = ctx.config.get().models.features.group_digest_max_logs;
        let lim = (args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize).min(max_cfg);
        let rows = ctx
            .db
            .get_group_message_logs(Some(&gid), None, lim)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for r in &rows {
            *counts.entry(format!("{}({})", r.nickname, r.user_id)).or_insert(0) += 1;
        }
        let mut top: Vec<(String, usize)> = counts.into_iter().collect();
        top.sort_by_key(|a| std::cmp::Reverse(a.1));
        top.truncate(10);
        let sample: Vec<String> = rows
            .iter()
            .rev()
            .take(40)
            .rev()
            .map(|r| format!("[{}] {}: {}", r.created_at, r.nickname, r.normalized_text))
            .collect();
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "group_id": gid,
            "total_messages": rows.len(),
            "top_speakers": top,
            "recent_sample": sample.join("\n"),
        })))
    }
}

// =========================================================================
// 3. group_member_aliases
// =========================================================================
struct GroupMemberAliasesTool;

#[async_trait]
impl Tool for GroupMemberAliasesTool {
    fn name(&self) -> &'static str {
        "group_member_aliases"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Everyone
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "查询、记录或删除当前 QQ 群内的成员外号与称呼记忆。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_member_aliases",
                "description": "读写本群成员称呼/外号。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "add", "delete"] },
                        "group_id": { "type": "string" },
                        "target_user_id": { "type": "string" },
                        "alias": { "type": "string" },
                        "is_joke": { "type": "boolean" }
                    }
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
        let target = args
            .get("target_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match action {
            "add" => {
                let alias = args.get("alias").and_then(Value::as_str).unwrap_or("").trim();
                if target.is_empty() || alias.is_empty() {
                    return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "add 需要 target_user_id 与 alias" })));
                }
                let is_joke = args.get("is_joke").and_then(Value::as_bool).unwrap_or(false);
                ctx.db
                    .save_group_member_alias(
                        &gid,
                        target,
                        alias,
                        &ctx.user_id,
                        "",
                        if is_joke { "群内调侃称呼" } else { "群内称呼/外号记录" },
                        is_joke,
                        0.8,
                    )
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                Ok(ToolRawResult::Json(json!({ "ok": true, "group_id": gid, "target_user_id": target, "alias": alias })))
            }
            "delete" => {
                if !ctx.is_master {
                    return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "仅主人可删除称呼记录" })));
                }
                let alias = args.get("alias").and_then(Value::as_str);
                let deleted = ctx
                    .db
                    .delete_group_member_alias(&gid, target, alias)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                Ok(ToolRawResult::Json(json!({ "ok": true, "deleted": deleted })))
            }
            _ => {
                let tids: Vec<String> = if target.is_empty() {
                    Vec::new()
                } else {
                    vec![target.to_string()]
                };
                let rows = ctx
                    .db
                    .get_group_member_aliases(&gid, &tids, 30)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                Ok(ToolRawResult::Json(json!({
                    "ok": true,
                    "count": rows.len(),
                    "formatted": format_group_alias_records(&rows),
                    "records": rows,
                })))
            }
        }
    }
}

// =========================================================================
// 4–6. High-risk group moderation (`group_mute`, `group_whole_mute`, `group_kick`)
// =========================================================================
struct GroupMuteTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupMuteTool {
    fn name(&self) -> &'static str {
        "group_mute"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "禁言或解除禁言 QQ 群成员（高风险，需确认）。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_mute",
                "description": "禁言或解除禁言群成员（duration=0 表示解禁）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "user_id": { "type": "string" },
                        "duration": { "type": "integer", "minimum": 0, "maximum": 2592000 }
                    },
                    "required": ["user_id", "duration"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
        let dur = args.get("duration").and_then(Value::as_i64).unwrap_or(60).clamp(0, 2_592_000);
        if uid.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 user_id" })));
        }
        if let Some(wait) = require_high_risk_confirmation(
            "group_mute",
            &format!("群 {gid} 禁言 {uid} {dur} 秒"),
            &args,
            ctx,
        )
        .await?
        {
            return Ok(wait);
        }
        let res = self
            .transport
            .call_action(
                "set_group_ban",
                json!({ "group_id": id_param(&gid), "user_id": id_param(uid), "duration": dur }),
            )
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({ "ok": true, "group_id": gid, "user_id": uid, "duration": dur, "raw": res })))
    }
}

struct GroupWholeMuteTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupWholeMuteTool {
    fn name(&self) -> &'static str {
        "group_whole_mute"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "开启或关闭 QQ 群全员禁言（高风险，需确认）。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_whole_mute",
                "description": "开关全员禁言。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "enable": { "type": "boolean" }
                    },
                    "required": ["enable"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let enable = args.get("enable").and_then(Value::as_bool).unwrap_or(true);
        if let Some(wait) = require_high_risk_confirmation(
            "group_whole_mute",
            &format!("群 {gid} {}全员禁言", if enable { "开启" } else { "关闭" }),
            &args,
            ctx,
        )
        .await?
        {
            return Ok(wait);
        }
        let res = self
            .transport
            .call_action("set_group_whole_ban", json!({ "group_id": id_param(&gid), "enable": enable }))
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({ "ok": true, "group_id": gid, "enable": enable, "raw": res })))
    }
}

struct GroupKickTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupKickTool {
    fn name(&self) -> &'static str {
        "group_kick"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "将指定成员移出 QQ 群（高风险，需确认）。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_kick",
                "description": "踢出群成员。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "user_id": { "type": "string" },
                        "reject_add_request": { "type": "boolean" }
                    },
                    "required": ["user_id"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
        let reject = args.get("reject_add_request").and_then(Value::as_bool).unwrap_or(false);
        if uid.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 user_id" })));
        }
        if let Some(wait) = require_high_risk_confirmation(
            "group_kick",
            &format!("将 {uid} 移出群 {gid}"),
            &args,
            ctx,
        )
        .await?
        {
            return Ok(wait);
        }
        let res = self
            .transport
            .call_action(
                "set_group_kick",
                json!({ "group_id": id_param(&gid), "user_id": id_param(uid), "reject_add_request": reject }),
            )
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({ "ok": true, "group_id": gid, "user_id": uid, "raw": res })))
    }
}

// =========================================================================
// 7–9. `group_set_card`, `group_set_title`, `group_essence`
// =========================================================================
struct GroupSetCardTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupSetCardTool {
    fn name(&self) -> &'static str {
        "group_set_card"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "修改 QQ 群成员的群名片。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_set_card",
                "description": "设置群名片。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "user_id": { "type": "string" },
                        "card": { "type": "string" }
                    },
                    "required": ["user_id", "card"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
        let card = args.get("card").and_then(Value::as_str).unwrap_or("");
        let res = self
            .transport
            .call_action("set_group_card", json!({ "group_id": id_param(&gid), "user_id": id_param(uid), "card": card }))
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({ "ok": true, "group_id": gid, "user_id": uid, "card": card, "raw": res })))
    }
}

struct GroupSetTitleTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupSetTitleTool {
    fn name(&self) -> &'static str {
        "group_set_title"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "设置 QQ 群成员专属头衔（需机器人为群主）。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_set_title",
                "description": "设置群成员专属头衔。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "user_id": { "type": "string" },
                        "special_title": { "type": "string" }
                    },
                    "required": ["user_id", "special_title"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
        let title = args.get("special_title").and_then(Value::as_str).unwrap_or("");
        let res = self
            .transport
            .call_action(
                "set_group_special_title",
                json!({ "group_id": id_param(&gid), "user_id": id_param(uid), "special_title": title, "duration": -1 }),
            )
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({ "ok": true, "group_id": gid, "user_id": uid, "special_title": title, "raw": res })))
    }
}

struct GroupEssenceTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupEssenceTool {
    fn name(&self) -> &'static str {
        "group_essence"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "设置或移出 QQ 群精华消息。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_essence",
                "description": "设置或移出群精华消息。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "message_id": { "type": "string" },
                        "action": { "type": "string", "enum": ["set", "delete"] }
                    },
                    "required": ["message_id"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let mid = args.get("message_id").and_then(Value::as_str).unwrap_or("").trim();
        if mid.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 message_id" })));
        }
        let action = args.get("action").and_then(Value::as_str).unwrap_or("set");
        let ob_action = if action == "delete" {
            "delete_essence_msg"
        } else {
            "set_essence_msg"
        };
        let res = self
            .transport
            .call_action(ob_action, json!({ "message_id": id_param(mid) }))
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({ "ok": true, "action": action, "message_id": mid, "raw": res })))
    }
}

// =========================================================================
// 10–11. `group_member_list` (with SQLite join history), `group_member_resolve`
// =========================================================================
struct GroupMemberListTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupMemberListTool {
    fn name(&self) -> &'static str {
        "group_member_list"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "获取 QQ 群成员列表并结合本地入群记录。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_member_list",
                "description": "查询群成员列表与近期入群记录。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    }
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, 200) as usize;
        let res = self
            .transport
            .call_action("get_group_member_list", json!({ "group_id": id_param(&gid) }))
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let now_ms = Utc::now().timestamp_millis();
        let recent_joins = ctx
            .db
            .get_group_member_joins(&gid, now_ms, 50)
            .await
            .unwrap_or_default();
        let members = res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total = members.len();
        let sliced: Vec<Value> = members.into_iter().take(limit).collect();
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "group_id": gid,
            "total": total,
            "members": sliced,
            "recent_joins": recent_joins,
        })))
    }
}

struct GroupMemberResolveTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupMemberResolveTool {
    fn name(&self) -> &'static str {
        "group_member_resolve"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Everyone
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "按昵称、群名片、QQ 号或群内称呼解析目标群成员。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_member_resolve",
                "description": "根据关键词解析群成员 QQ 号与名片。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "query": { "type": "string" }
                    },
                    "required": ["query"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
        if query.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 query" })));
        }
        let aliases = ctx
            .db
            .get_group_member_aliases(&gid, &[], 100)
            .await
            .unwrap_or_default();
        let alias_hits: Vec<String> = aliases
            .iter()
            .filter(|a| a.alias.to_ascii_lowercase().contains(&query))
            .map(|a| a.target_user_id.clone())
            .collect();
        let res = self
            .transport
            .call_action("get_group_member_list", json!({ "group_id": id_param(&gid) }))
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let members = res
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let matches: Vec<Value> = members
            .into_iter()
            .filter(|m| {
                let uid = m.get("user_id").map(|v| v.to_string()).unwrap_or_default();
                let card = m.get("card").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                let nick = m.get("nickname").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                uid == query
                    || card.contains(&query)
                    || nick.contains(&query)
                    || alias_hits.iter().any(|h| h == &uid)
            })
            .take(10)
            .collect();
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "group_id": gid,
            "matches": matches,
        })))
    }
}

// =========================================================================
// 12–13. `group_request_list` & `group_request_handle` (Zero-Redis SQLite!)
// =========================================================================
struct GroupRequestListTool;

#[async_trait]
impl Tool for GroupRequestListTool {
    fn name(&self) -> &'static str {
        "group_request_list"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "查询缓存中的待处理加群申请列表。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_request_list",
                "description": "查看待处理加群申请。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" }
                    }
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let gid = resolve_group_id(&args, ctx);
        let now_ms = Utc::now().timestamp_millis();
        let rows = ctx
            .db
            .get_group_join_requests(gid.as_deref(), now_ms, 50)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "count": rows.len(),
            "requests": rows,
        })))
    }
}

struct GroupRequestHandleTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupRequestHandleTool {
    fn name(&self) -> &'static str {
        "group_request_handle"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "同意或拒绝加群申请。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_request_handle",
                "description": "审批加群申请。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "flag": { "type": "string" },
                        "sub_type": { "type": "string", "enum": ["add", "invite"] },
                        "approve": { "type": "boolean" },
                        "reason": { "type": "string" }
                    },
                    "required": ["flag", "approve"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let flag = args.get("flag").and_then(Value::as_str).unwrap_or("").trim();
        let sub_type = args.get("sub_type").and_then(Value::as_str).unwrap_or("add");
        let approve = args.get("approve").and_then(Value::as_bool).unwrap_or(false);
        let reason = args.get("reason").and_then(Value::as_str).unwrap_or("");
        if flag.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 flag" })));
        }
        let res = self
            .transport
            .call_action(
                "set_group_add_request",
                json!({ "flag": flag, "sub_type": sub_type, "approve": approve, "reason": reason }),
            )
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let _ = ctx.db.delete_group_join_request(flag).await;
        Ok(ToolRawResult::Json(json!({ "ok": true, "flag": flag, "approve": approve, "raw": res })))
    }
}

// =========================================================================
// 14–16. `group_send_message`, `group_leave`, `qq_user_lookup`
// =========================================================================
struct GroupSendMessageTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupSendMessageTool {
    fn name(&self) -> &'static str {
        "group_send_message"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "主动向指定 QQ 群发送消息（高风险，需确认）。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_send_message",
                "description": "向指定 QQ 群发送主动消息。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "message": { "type": "string" }
                    },
                    "required": ["group_id", "message"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let msg = args.get("message").and_then(Value::as_str).unwrap_or("").trim();
        if msg.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "消息内容不能为空" })));
        }
        if let Some(wait) = require_high_risk_confirmation(
            "group_send_message",
            &format!("向群 {gid} 发送：{}", msg.chars().take(80).collect::<String>()),
            &args,
            ctx,
        )
        .await?
        {
            return Ok(wait);
        }
        let res = self
            .transport
            .call_action(
                "send_group_msg",
                json!({ "group_id": id_param(&gid), "message": [{ "type": "text", "data": { "text": msg } }] }),
            )
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({ "ok": true, "group_id": gid, "raw": res })))
    }
}

struct GroupLeaveTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupLeaveTool {
    fn name(&self) -> &'static str {
        "group_leave"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "让机器人退出指定 QQ 群（高风险，需确认）。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_leave",
                "description": "退出指定 QQ 群。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" }
                    },
                    "required": ["group_id"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        if let Some(wait) =
            require_high_risk_confirmation("group_leave", &format!("退出 QQ 群 {gid}"), &args, ctx)
                .await?
        {
            return Ok(wait);
        }
        let res = self
            .transport
            .call_action("set_group_leave", json!({ "group_id": id_param(&gid), "is_dismiss": false }))
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({ "ok": true, "group_id": gid, "raw": res })))
    }
}

struct QqUserLookupTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for QqUserLookupTool {
    fn name(&self) -> &'static str {
        "qq_user_lookup"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "查询指定 QQ 用户的基本信息、共同群与群内称呼记录。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "qq_user_lookup",
                "description": "查询 QQ 用户信息。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "user_id": { "type": "string" }
                    },
                    "required": ["user_id"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
        if uid.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 user_id" })));
        }
        let stranger = self
            .transport
            .call_action("get_stranger_info", json!({ "user_id": id_param(uid), "no_cache": false }))
            .await
            .unwrap_or(Value::Null);
        let group_info = if let Some(ref gid) = ctx.group_id {
            self.transport
                .call_action(
                    "get_group_member_info",
                    json!({ "group_id": id_param(gid), "user_id": id_param(uid), "no_cache": false }),
                )
                .await
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let aliases = if let Some(ref gid) = ctx.group_id {
            ctx.db
                .get_group_member_aliases(gid, &[uid.to_string()], 20)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "user_id": uid,
            "stranger_info": stranger,
            "group_member_info": group_info,
            "aliases": aliases,
        })))
    }
}

// =========================================================================
// 17–20. `file_send` (200MB tar + Docker NapCat hint), `file_download`, `group_file_list`, `group_file_download`
// =========================================================================
struct FileSendTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for FileSendTool {
    fn name(&self) -> &'static str {
        "file_send"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "将本机文件或目录（自动 tar 打包，上限 200MB）发送到当前 QQ 群或私聊。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "file_send",
                "description": "上传本地文件或目录到 QQ。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "name": { "type": "string" }
                    },
                    "required": ["path"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
        if raw_path.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 path" })));
        }
        let roots = get_allowed_workspace_roots(&ctx.paths, &ctx.allowed_workspace_roots);
        let check = check_path_allowed(
            std::path::Path::new(raw_path),
            &ctx.paths,
            &PathCheckOptions {
                enforce_workspace_roots: true,
                block_sensitive: true,
                allowed_roots: roots,
                allowed_read_only_roots: Vec::new(),
            },
        );
        if !check.allowed {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": check.reason.unwrap_or_else(|| "路径不在允许的工作区或命中敏感路径黑名单".into())
            })));
        }
        let target_path = check.real_path;
        let (upload_path, display_name, temp_archive) = if target_path.is_dir() {
            let dir_name = target_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("archive");
            let archive_name = format!("{dir_name}.tar");
            let tmp_file = std::env::temp_dir().join(format!("an0-send-{}-{archive_name}", Uuid::new_v4().simple()));
            let src_dir = target_path.clone();
            let dst_tar = tmp_file.clone();
            let pack_res = tokio::task::spawn_blocking(move || -> Result<u64, String> {
                let file = fs::File::create(&dst_tar).map_err(|e| e.to_string())?;
                let mut builder = tar::Builder::new(file);
                builder
                    .append_dir_all(".", &src_dir)
                    .map_err(|e| e.to_string())?;
                builder.finish().map_err(|e| e.to_string())?;
                let meta = fs::metadata(&dst_tar).map_err(|e| e.to_string())?;
                Ok(meta.len())
            })
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
            match pack_res {
                Ok(sz) if sz <= MAX_TAR_SEND_BYTES => (tmp_file.clone(), archive_name, Some(tmp_file)),
                Ok(sz) => {
                    let _ = fs::remove_file(&tmp_file);
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": format!("打包后体积 {sz} 字节超过 200 MiB 上限")
                    })));
                }
                Err(e) => return Ok(ToolRawResult::Json(json!({ "ok": false, "error": e }))),
            }
        } else {
            let meta = fs::metadata(&target_path).map_err(|e| ToolError::Failed(e.to_string()))?;
            if meta.len() > MAX_TAR_SEND_BYTES {
                return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "文件超过 200 MiB 上限" })));
            }
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    target_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("file.bin")
                        .to_string()
                });
            (target_path, name, None)
        };

        let file_str = upload_path.to_string_lossy().into_owned();
        let res = if let Some(ref gid) = ctx.group_id {
            self.transport
                .call_action(
                    "upload_group_file",
                    json!({ "group_id": id_param(gid), "file": file_str, "name": display_name }),
                )
                .await
        } else {
            self.transport
                .call_action(
                    "upload_private_file",
                    json!({ "user_id": id_param(&ctx.user_id), "file": file_str, "name": display_name }),
                )
                .await
        };
        if let Some(tmp) = temp_archive {
            let _ = fs::remove_file(tmp);
        }
        match res {
            Ok(raw) => Ok(ToolRawResult::Json(json!({
                "ok": true,
                "name": display_name,
                "raw": raw,
            }))),
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("{err}（若 NapCat 运行在 Docker 容器中，请确认容器内已挂载该宿主机路径）")
            }))),
        }
    }
}

async fn download_url_to_workspace(
    url: &str,
    dest_name: &str,
    ctx: &ToolContext,
) -> Result<PathBuf, String> {
    let roots = get_allowed_workspace_roots(&ctx.paths, &ctx.allowed_workspace_roots);
    let safe_name: String = dest_name
        .chars()
        .map(|c| if c == '/' || c == '\\' || c == '\0' { '_' } else { c })
        .collect();
    let dest = ctx.paths.workspace_dir.join("downloads").join(&safe_name);
    let check = check_path_allowed_for_write(
        &dest,
        &ctx.paths,
        &PathCheckOptions {
            enforce_workspace_roots: true,
            block_sensitive: true,
            allowed_roots: roots,
            allowed_read_only_roots: Vec::new(),
        },
    );
    if !check.allowed {
        return Err(check
            .reason
            .unwrap_or_else(|| "目标下载路径被安全策略拒绝".into()));
    }
    let resolved = check.real_path;
    let resp = fetch_http_manual_redirects(
        url,
        &FetchOptions {
            timeout_ms: 30_000,
            max_response_bytes: 50 * 1024 * 1024,
            cancel: ctx.cancel.clone(),
            ..Default::default()
        },
    )
    .await
    .map_err(|e| format!("下载文件失败: {e}"))?;
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&resolved, &resp.bytes).map_err(|e| e.to_string())?;
    Ok(resolved)
}

struct FileDownloadTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for FileDownloadTool {
    fn name(&self) -> &'static str {
        "file_download"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "通过 OneBot get_file 或直链下载 QQ 文件到工作区 downloads/ 目录。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "file_download",
                "description": "下载 QQ 文件到工作区。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "file_id": { "type": "string" },
                        "url": { "type": "string" },
                        "name": { "type": "string" }
                    }
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let mut url = args.get("url").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if url.is_empty()
            && let Some(fid) = args.get("file_id").and_then(Value::as_str)
            && let Ok(raw) = self.transport.call_action("get_file", json!({ "file_id": fid })).await
        {
            url = raw
                .get("data")
                .and_then(|d| d.get("url").or_else(|| d.get("file")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
        if url.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少可下载的 file_id 或 url" })));
        }
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("downloaded_file.bin");
        match download_url_to_workspace(&url, name, ctx).await {
            Ok(saved) => Ok(ToolRawResult::Json(json!({ "ok": true, "saved_path": saved.to_string_lossy() }))),
            Err(err) => Ok(ToolRawResult::Json(json!({ "ok": false, "error": err }))),
        }
    }
}

struct GroupFileListTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupFileListTool {
    fn name(&self) -> &'static str {
        "group_file_list"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Everyone
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "列出 QQ 群文件根目录或指定文件夹中的文件列表。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_file_list",
                "description": "查看 QQ 群文件列表。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "folder_id": { "type": "string" }
                    }
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let folder = args.get("folder_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let res = if let Some(fid) = folder {
            self.transport
                .call_action(
                    "get_group_files_by_folder",
                    json!({ "group_id": id_param(&gid), "folder_id": fid }),
                )
                .await
        } else {
            self.transport
                .call_action("get_group_root_files", json!({ "group_id": id_param(&gid) }))
                .await
        }
        .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolRawResult::Json(json!({ "ok": true, "group_id": gid, "raw": res })))
    }
}

struct GroupFileDownloadTool {
    transport: Arc<dyn OneBotTransport>,
}

#[async_trait]
impl Tool for GroupFileDownloadTool {
    fn name(&self) -> &'static str {
        "group_file_download"
    }
    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }
    fn channels(&self) -> ChannelMask {
        QQ_CHANNEL_MASK
    }
    fn description(&self) -> &'static str {
        "获取 QQ 群文件下载链接并保存到工作区 downloads/ 目录。"
    }
    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "group_file_download",
                "description": "下载 QQ 群文件到工作区。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "group_id": { "type": "string" },
                        "file_id": { "type": "string" },
                        "busid": { "type": "integer" },
                        "name": { "type": "string" }
                    },
                    "required": ["file_id"]
                }
            }
        })
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let Some(gid) = resolve_group_id(&args, ctx) else {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 group_id" })));
        };
        let fid = args.get("file_id").and_then(Value::as_str).unwrap_or("").trim();
        let busid = args.get("busid").and_then(Value::as_i64).unwrap_or(102);
        if fid.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "缺少 file_id" })));
        }
        let res = self
            .transport
            .call_action(
                "get_group_file_url",
                json!({ "group_id": id_param(&gid), "file_id": fid, "busid": busid }),
            )
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let url = res
            .get("data")
            .and_then(|d| d.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if url.is_empty() {
            return Ok(ToolRawResult::Json(json!({ "ok": false, "error": "未能获取群文件下载链接", "raw": res })));
        }
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("group_file.bin");
        match download_url_to_workspace(url, name, ctx).await {
            Ok(saved) => Ok(ToolRawResult::Json(json!({ "ok": true, "saved_path": saved.to_string_lossy() }))),
            Err(err) => Ok(ToolRawResult::Json(json!({ "ok": false, "error": err }))),
        }
    }
}
