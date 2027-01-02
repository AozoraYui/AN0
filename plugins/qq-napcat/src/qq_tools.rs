use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use an0_channel::{ChannelError, HostRpcSlot};
use an0_net::{FetchOptions, fetch_http_manual_redirects};
use an0_protocol::{PluginToolCallContext, PluginToolDefinition};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::onebot::OneBotTransport;

const MAX_TAR_SEND_BYTES: u64 = 200 * 1024 * 1024; // 200 MiB

/// Exact 20 QQ-exclusive tool names owned exclusively by the NapCat plugin.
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

fn def(
    name: &str,
    description: &str,
    parameters: Value,
    permission: &str,
    read_only: bool,
    requires_confirmation: bool,
) -> PluginToolDefinition {
    PluginToolDefinition {
        name: name.to_string(),
        description: description.to_string(),
        parameters,
        permission: permission.to_string(),
        channels: vec!["group".to_string(), "private".to_string()],
        read_only,
        risk_level: Some(if requires_confirmation {
            "high".to_string()
        } else if read_only {
            "low".to_string()
        } else {
            "medium".to_string()
        }),
        requires_confirmation,
    }
}

/// Declarative definitions for all 20 QQ tools sent to AN0 core during `channel.register`.
pub fn napcat_tool_definitions() -> Vec<PluginToolDefinition> {
    vec![
        def(
            "group_chat_context",
            "查询当前或指定 QQ 群最近的公开聊天记录上下文。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "user_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                }
            }),
            "everyone",
            true,
            false,
        ),
        def(
            "group_chat_digest",
            "按上限汇总分析 QQ 群聊记录（话题、活跃成员与关键消息）。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 10, "maximum": 500 }
                }
            }),
            "everyone",
            true,
            false,
        ),
        def(
            "group_member_aliases",
            "查询、记录或删除当前 QQ 群内的成员外号与称呼记忆。",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "add", "delete"] },
                    "group_id": { "type": "string" },
                    "target_user_id": { "type": "string" },
                    "alias": { "type": "string" },
                    "is_joke": { "type": "boolean" }
                }
            }),
            "everyone",
            false,
            false,
        ),
        def(
            "group_mute",
            "禁言或解除禁言 QQ 群成员（高风险，需确认；duration=0 表示解禁）。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "user_id": { "type": "string" },
                    "duration": { "type": "integer", "minimum": 0, "maximum": 2592000 }
                },
                "required": ["user_id", "duration"]
            }),
            "master",
            false,
            true,
        ),
        def(
            "group_whole_mute",
            "开启或关闭 QQ 群全员禁言（高风险，需确认）。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "enable": { "type": "boolean" }
                },
                "required": ["enable"]
            }),
            "master",
            false,
            true,
        ),
        def(
            "group_kick",
            "将指定成员移出 QQ 群（高风险，需确认）。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "user_id": { "type": "string" },
                    "reject_add_request": { "type": "boolean" }
                },
                "required": ["user_id"]
            }),
            "master",
            false,
            true,
        ),
        def(
            "group_set_card",
            "修改 QQ 群成员的群名片。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "user_id": { "type": "string" },
                    "card": { "type": "string" }
                },
                "required": ["user_id", "card"]
            }),
            "master",
            false,
            false,
        ),
        def(
            "group_set_title",
            "设置 QQ 群成员专属头衔（需机器人为群主）。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "user_id": { "type": "string" },
                    "special_title": { "type": "string" }
                },
                "required": ["user_id", "special_title"]
            }),
            "master",
            false,
            false,
        ),
        def(
            "group_essence",
            "设置或移出 QQ 群精华消息。",
            json!({
                "type": "object",
                "properties": {
                    "message_id": { "type": "string" },
                    "action": { "type": "string", "enum": ["set", "delete"] }
                },
                "required": ["message_id"]
            }),
            "master",
            false,
            false,
        ),
        def(
            "group_member_list",
            "获取 QQ 群成员列表并结合本地入群记录。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                }
            }),
            "master",
            true,
            false,
        ),
        def(
            "group_member_resolve",
            "按昵称、群名片、QQ 号或群内称呼解析目标群成员。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "query": { "type": "string" }
                },
                "required": ["query"]
            }),
            "everyone",
            true,
            false,
        ),
        def(
            "group_request_list",
            "查询缓存中的待处理加群申请列表。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" }
                }
            }),
            "master",
            true,
            false,
        ),
        def(
            "group_request_handle",
            "同意或拒绝加群申请。",
            json!({
                "type": "object",
                "properties": {
                    "flag": { "type": "string" },
                    "sub_type": { "type": "string", "enum": ["add", "invite"] },
                    "approve": { "type": "boolean" },
                    "reason": { "type": "string" }
                },
                "required": ["flag", "approve"]
            }),
            "master",
            false,
            false,
        ),
        def(
            "group_send_message",
            "主动向指定 QQ 群发送消息（高风险，需确认）。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "message": { "type": "string" }
                },
                "required": ["group_id", "message"]
            }),
            "master",
            false,
            true,
        ),
        def(
            "group_leave",
            "让机器人退出指定 QQ 群（高风险，需确认）。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" }
                },
                "required": ["group_id"]
            }),
            "master",
            false,
            true,
        ),
        def(
            "qq_user_lookup",
            "查询指定 QQ 用户的基本信息、共同群、本地历史与群内称呼记录。",
            json!({
                "type": "object",
                "properties": {
                    "user_id": { "type": "string" }
                },
                "required": ["user_id"]
            }),
            "master",
            true,
            false,
        ),
        def(
            "file_send",
            "将本机工作区文件或目录（自动 tar 打包，上限 200MB）发送到当前 QQ 群或私聊。",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["path"]
            }),
            "master",
            false,
            false,
        ),
        def(
            "file_download",
            "通过 OneBot get_file 或直链下载 QQ 文件到工作区 downloads/ 目录。",
            json!({
                "type": "object",
                "properties": {
                    "file_id": { "type": "string" },
                    "url": { "type": "string" },
                    "name": { "type": "string" }
                }
            }),
            "master",
            false,
            false,
        ),
        def(
            "group_file_list",
            "列出 QQ 群文件根目录或指定文件夹中的文件列表。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "folder_id": { "type": "string" }
                }
            }),
            "everyone",
            true,
            false,
        ),
        def(
            "group_file_download",
            "获取 QQ 群文件下载链接并保存到工作区 downloads/ 目录。",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string" },
                    "file_id": { "type": "string" },
                    "busid": { "type": "integer" },
                    "name": { "type": "string" }
                },
                "required": ["file_id"]
            }),
            "master",
            false,
            false,
        ),
    ]
}

fn id_param(s: &str) -> Value {
    s.trim()
        .parse::<i64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::from(s.trim()))
}

fn resolve_group_id(args: &Value, ctx: &PluginToolCallContext) -> Option<String> {
    args.get("group_id")
        .and_then(|v| match v {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .or_else(|| ctx.group_id.clone().filter(|g| !g.trim().is_empty()))
}

async fn download_url_via_host(
    url: &str,
    dest_name: &str,
    ctx: &PluginToolCallContext,
    host: &HostRpcSlot,
    cancel: CancellationToken,
) -> Result<PathBuf, String> {
    let check = host
        .call(
            "host.prepare_download_path",
            json!({ "name": dest_name, "is_master": ctx.is_master }),
        )
        .await
        .map_err(|e| e.to_string())?;
    if check.get("allowed").and_then(Value::as_bool) != Some(true) {
        return Err(check
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("目标下载路径被安全策略拒绝")
            .to_string());
    }
    let resolved = PathBuf::from(
        check
            .get("real_path")
            .and_then(Value::as_str)
            .ok_or_else(|| "宿主机未返回合法下载路径".to_string())?,
    );
    let resp = fetch_http_manual_redirects(
        url,
        &FetchOptions {
            timeout_ms: 30_000,
            max_response_bytes: 50 * 1024 * 1024,
            cancel,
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

/// Executes any of the 20 NapCat QQ tools entirely inside the plugin process using
/// `OneBotTransport` + gated `host.*` RPCs (zero direct SQLite access).
pub async fn execute_napcat_tool(
    name: &str,
    args: Value,
    ctx: &PluginToolCallContext,
    transport: &Arc<dyn OneBotTransport>,
    host: &HostRpcSlot,
    cancel: CancellationToken,
) -> Result<Value, ChannelError> {
    match name {
        "group_chat_context" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            if !ctx.is_master && ctx.group_id.as_deref() != Some(gid.as_str()) {
                return Ok(json!({ "ok": false, "error": "普通成员仅可读取当前群聊记录" }));
            }
            let uid = args.get("user_id").and_then(Value::as_str);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(30).clamp(1, 100);
            let host_res = host
                .call(
                    "host.get_group_message_logs",
                    json!({
                        "group_id": gid,
                        "user_id": uid,
                        "limit": limit,
                        "caller_group_id": ctx.group_id,
                        "is_master": ctx.is_master,
                    }),
                )
                .await?;
            let rows = host_res
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if rows.is_empty()
                && let Ok(live) = transport
                    .call_action(
                        "get_group_msg_history",
                        json!({ "group_id": id_param(&gid), "count": limit }),
                    )
                    .await
            {
                return Ok(json!({
                    "ok": true,
                    "source": "onebot_live",
                    "group_id": gid,
                    "data": live,
                }));
            }
            let lines: Vec<String> = rows
                .iter()
                .map(|r| {
                    let created_at = r.get("created_at").and_then(Value::as_str).unwrap_or("");
                    let nickname = r.get("nickname").and_then(Value::as_str).unwrap_or("");
                    let user_id = r.get("user_id").and_then(Value::as_str).unwrap_or("");
                    let text = r.get("normalized_text").and_then(Value::as_str).unwrap_or("");
                    let img = r
                        .get("image_summary")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| format!(" [图: {s}]"))
                        .unwrap_or_default();
                    format!("[{created_at}] {nickname}({user_id}): {text}{img}")
                })
                .collect();
            Ok(json!({
                "ok": true,
                "group_id": gid,
                "count": lines.len(),
                "text": lines.join("\n"),
            }))
        }
        "group_chat_digest" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            if !ctx.is_master && ctx.group_id.as_deref() != Some(gid.as_str()) {
                return Ok(json!({ "ok": false, "error": "普通成员仅可汇总当前群聊" }));
            }
            let lim = args.get("limit").and_then(Value::as_u64).unwrap_or(200).clamp(10, 500);
            let host_res = host
                .call(
                    "host.get_group_message_logs",
                    json!({
                        "group_id": gid,
                        "limit": lim,
                        "caller_group_id": ctx.group_id,
                        "is_master": ctx.is_master,
                    }),
                )
                .await?;
            let rows = host_res
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut counts: HashMap<String, usize> = HashMap::new();
            for r in &rows {
                let nick = r.get("nickname").and_then(Value::as_str).unwrap_or("");
                let uid = r.get("user_id").and_then(Value::as_str).unwrap_or("");
                *counts.entry(format!("{nick}({uid})")).or_insert(0) += 1;
            }
            let mut top: Vec<(String, usize)> = counts.into_iter().collect();
            top.sort_by_key(|a| std::cmp::Reverse(a.1));
            top.truncate(10);
            let sample: Vec<String> = rows
                .iter()
                .rev()
                .take(40)
                .rev()
                .map(|r| {
                    let created_at = r.get("created_at").and_then(Value::as_str).unwrap_or("");
                    let nick = r.get("nickname").and_then(Value::as_str).unwrap_or("");
                    let text = r.get("normalized_text").and_then(Value::as_str).unwrap_or("");
                    format!("[{created_at}] {nick}: {text}")
                })
                .collect();
            Ok(json!({
                "ok": true,
                "group_id": gid,
                "total_messages": rows.len(),
                "top_speakers": top,
                "recent_sample": sample.join("\n"),
            }))
        }
        "group_member_aliases" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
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
                        return Ok(json!({ "ok": false, "error": "add 需要 target_user_id 与 alias" }));
                    }
                    let is_joke = args.get("is_joke").and_then(Value::as_bool).unwrap_or(false);
                    host.call(
                        "host.save_group_member_alias",
                        json!({
                            "group_id": gid,
                            "target_user_id": target,
                            "alias": alias,
                            "source_user_id": ctx.user_id,
                            "is_joke": is_joke,
                        }),
                    )
                    .await
                }
                "delete" => {
                    host.call(
                        "host.delete_group_member_alias",
                        json!({
                            "group_id": gid,
                            "target_user_id": target,
                            "alias": args.get("alias").and_then(Value::as_str),
                            "is_master": ctx.is_master,
                        }),
                    )
                    .await
                }
                _ => {
                    let target_ids: Vec<&str> = if target.is_empty() { vec![] } else { vec![target] };
                    host.call(
                        "host.get_group_member_aliases",
                        json!({ "group_id": gid, "target_user_ids": target_ids, "limit": 30 }),
                    )
                    .await
                }
            }
        }
        "group_mute" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
            let dur = args.get("duration").and_then(Value::as_i64).unwrap_or(60).clamp(0, 2_592_000);
            if uid.is_empty() {
                return Ok(json!({ "ok": false, "error": "缺少 user_id" }));
            }
            let res = transport
                .call_action(
                    "set_group_ban",
                    json!({ "group_id": id_param(&gid), "user_id": id_param(uid), "duration": dur }),
                )
                .await?;
            Ok(json!({ "ok": true, "group_id": gid, "user_id": uid, "duration": dur, "raw": res }))
        }
        "group_whole_mute" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let enable = args.get("enable").and_then(Value::as_bool).unwrap_or(true);
            let res = transport
                .call_action(
                    "set_group_whole_ban",
                    json!({ "group_id": id_param(&gid), "enable": enable }),
                )
                .await?;
            Ok(json!({ "ok": true, "group_id": gid, "enable": enable, "raw": res }))
        }
        "group_kick" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
            let reject = args.get("reject_add_request").and_then(Value::as_bool).unwrap_or(false);
            if uid.is_empty() {
                return Ok(json!({ "ok": false, "error": "缺少 user_id" }));
            }
            let res = transport
                .call_action(
                    "set_group_kick",
                    json!({ "group_id": id_param(&gid), "user_id": id_param(uid), "reject_add_request": reject }),
                )
                .await?;
            Ok(json!({ "ok": true, "group_id": gid, "user_id": uid, "raw": res }))
        }
        "group_set_card" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
            let card = args.get("card").and_then(Value::as_str).unwrap_or("");
            let res = transport
                .call_action(
                    "set_group_card",
                    json!({ "group_id": id_param(&gid), "user_id": id_param(uid), "card": card }),
                )
                .await?;
            Ok(json!({ "ok": true, "group_id": gid, "user_id": uid, "card": card, "raw": res }))
        }
        "group_set_title" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
            let title = args.get("special_title").and_then(Value::as_str).unwrap_or("");
            let res = transport
                .call_action(
                    "set_group_special_title",
                    json!({ "group_id": id_param(&gid), "user_id": id_param(uid), "special_title": title, "duration": -1 }),
                )
                .await?;
            Ok(json!({ "ok": true, "group_id": gid, "user_id": uid, "special_title": title, "raw": res }))
        }
        "group_essence" => {
            let mid = args.get("message_id").and_then(Value::as_str).unwrap_or("").trim();
            if mid.is_empty() {
                return Ok(json!({ "ok": false, "error": "缺少 message_id" }));
            }
            let action = args.get("action").and_then(Value::as_str).unwrap_or("set");
            let ob_action = if action == "delete" {
                "delete_essence_msg"
            } else {
                "set_essence_msg"
            };
            let res = transport
                .call_action(ob_action, json!({ "message_id": id_param(mid) }))
                .await?;
            Ok(json!({ "ok": true, "action": action, "message_id": mid, "raw": res }))
        }
        "group_member_list" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, 200) as usize;
            let res = transport
                .call_action("get_group_member_list", json!({ "group_id": id_param(&gid) }))
                .await?;
            let recent_joins = host
                .call(
                    "host.get_group_member_joins",
                    json!({ "group_id": gid, "limit": 50, "is_master": ctx.is_master }),
                )
                .await
                .ok()
                .and_then(|v| v.get("joins").cloned())
                .unwrap_or_else(|| json!([]));
            let members = res
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let total = members.len();
            let sliced: Vec<Value> = members.into_iter().take(limit).collect();
            Ok(json!({
                "ok": true,
                "group_id": gid,
                "total": total,
                "members": sliced,
                "recent_joins": recent_joins,
            }))
        }
        "group_member_resolve" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if query.is_empty() {
                return Ok(json!({ "ok": false, "error": "缺少 query" }));
            }
            let alias_hits: Vec<String> = host
                .call(
                    "host.get_group_member_aliases",
                    json!({ "group_id": gid, "target_user_ids": [], "limit": 100 }),
                )
                .await
                .ok()
                .and_then(|v| v.get("records").and_then(Value::as_array).cloned())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|rec| {
                    let alias = rec.get("alias").and_then(Value::as_str)?.to_ascii_lowercase();
                    if alias.contains(&query) {
                        rec.get("target_user_id").and_then(Value::as_str).map(ToString::to_string)
                    } else {
                        None
                    }
                })
                .collect();
            let res = transport
                .call_action("get_group_member_list", json!({ "group_id": id_param(&gid) }))
                .await?;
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
            Ok(json!({ "ok": true, "group_id": gid, "matches": matches }))
        }
        "group_request_list" => {
            let gid = resolve_group_id(&args, ctx);
            host.call(
                "host.get_group_join_requests",
                json!({ "group_id": gid, "limit": 50, "is_master": ctx.is_master }),
            )
            .await
        }
        "group_request_handle" => {
            let flag = args.get("flag").and_then(Value::as_str).unwrap_or("").trim();
            let sub_type = args.get("sub_type").and_then(Value::as_str).unwrap_or("add");
            let approve = args.get("approve").and_then(Value::as_bool).unwrap_or(false);
            let reason = args.get("reason").and_then(Value::as_str).unwrap_or("");
            if flag.is_empty() {
                return Ok(json!({ "ok": false, "error": "缺少 flag" }));
            }
            let res = transport
                .call_action(
                    "set_group_add_request",
                    json!({ "flag": flag, "sub_type": sub_type, "approve": approve, "reason": reason }),
                )
                .await?;
            let _ = host
                .call(
                    "host.delete_group_join_request",
                    json!({ "flag": flag, "is_master": ctx.is_master }),
                )
                .await;
            Ok(json!({ "ok": true, "flag": flag, "approve": approve, "raw": res }))
        }
        "group_send_message" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let msg = args.get("message").and_then(Value::as_str).unwrap_or("").trim();
            if msg.is_empty() {
                return Ok(json!({ "ok": false, "error": "消息内容不能为空" }));
            }
            let res = transport
                .call_action(
                    "send_group_msg",
                    json!({ "group_id": id_param(&gid), "message": [{ "type": "text", "data": { "text": msg } }] }),
                )
                .await?;
            Ok(json!({ "ok": true, "group_id": gid, "raw": res }))
        }
        "group_leave" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let res = transport
                .call_action("set_group_leave", json!({ "group_id": id_param(&gid), "is_dismiss": false }))
                .await?;
            Ok(json!({ "ok": true, "group_id": gid, "raw": res }))
        }
        "qq_user_lookup" => {
            let uid = args.get("user_id").and_then(Value::as_str).unwrap_or("").trim();
            if uid.is_empty() {
                return Ok(json!({ "ok": false, "error": "缺少 user_id" }));
            }
            let stranger = transport
                .call_action("get_stranger_info", json!({ "user_id": id_param(uid), "no_cache": false }))
                .await
                .unwrap_or(Value::Null);
            let group_info = if let Some(ref gid) = ctx.group_id {
                transport
                    .call_action(
                        "get_group_member_info",
                        json!({ "group_id": id_param(gid), "user_id": id_param(uid), "no_cache": false }),
                    )
                    .await
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let local_sources = host
                .call(
                    "host.query_user_sources",
                    json!({ "user_id": uid, "group_id": ctx.group_id, "limit": 30, "is_master": ctx.is_master }),
                )
                .await
                .unwrap_or(Value::Null);
            Ok(json!({
                "ok": true,
                "user_id": uid,
                "stranger_info": stranger,
                "group_member_info": group_info,
                "aliases": local_sources.get("aliases").cloned().unwrap_or_else(|| json!([])),
                "group_logs": local_sources.get("group_logs").cloned().unwrap_or_else(|| json!([])),
                "ai_history_turns": local_sources.get("ai_history_turns").cloned().unwrap_or(json!(0)),
            }))
        }
        "file_send" => {
            let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
            if raw_path.is_empty() {
                return Ok(json!({ "ok": false, "error": "缺少 path" }));
            }
            let check = host
                .call(
                    "host.resolve_workspace_path",
                    json!({ "path": raw_path, "is_master": ctx.is_master }),
                )
                .await?;
            if check.get("allowed").and_then(Value::as_bool) != Some(true) {
                return Ok(json!({
                    "ok": false,
                    "error": check.get("reason").and_then(Value::as_str).unwrap_or("路径不在允许的工作区或命中敏感路径黑名单"),
                }));
            }
            let target_path = PathBuf::from(
                check
                    .get("real_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let (upload_path, display_name, temp_archive) = if target_path.is_dir() {
                let dir_name = target_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("archive");
                let archive_name = format!("{dir_name}.tar");
                let tmp_file = std::env::temp_dir()
                    .join(format!("an0-send-{}-{archive_name}", Uuid::new_v4().simple()));
                let src_dir = target_path.clone();
                let dst_tar = tmp_file.clone();
                let pack_res = tokio::task::spawn_blocking(move || -> Result<u64, String> {
                    let file = fs::File::create(&dst_tar).map_err(|e| e.to_string())?;
                    let mut builder = tar::Builder::new(file);
                    builder.append_dir_all(".", &src_dir).map_err(|e| e.to_string())?;
                    builder.finish().map_err(|e| e.to_string())?;
                    let meta = fs::metadata(&dst_tar).map_err(|e| e.to_string())?;
                    Ok(meta.len())
                })
                .await
                .map_err(|e| ChannelError::Other(e.to_string()))?;
                match pack_res {
                    Ok(sz) if sz <= MAX_TAR_SEND_BYTES => (tmp_file.clone(), archive_name, Some(tmp_file)),
                    Ok(sz) => {
                        let _ = fs::remove_file(&tmp_file);
                        return Ok(json!({
                            "ok": false,
                            "error": format!("打包后体积 {sz} 字节超过 200 MiB 上限")
                        }));
                    }
                    Err(e) => return Ok(json!({ "ok": false, "error": e })),
                }
            } else {
                let meta = fs::metadata(&target_path).map_err(|e| ChannelError::Other(e.to_string()))?;
                if meta.len() > MAX_TAR_SEND_BYTES {
                    return Ok(json!({ "ok": false, "error": "文件超过 200 MiB 上限" }));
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
                transport
                    .call_action(
                        "upload_group_file",
                        json!({ "group_id": id_param(gid), "file": file_str, "name": display_name }),
                    )
                    .await
            } else {
                transport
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
                Ok(raw) => Ok(json!({ "ok": true, "name": display_name, "raw": raw })),
                Err(err) => Ok(json!({
                    "ok": false,
                    "error": format!("{err}（若 NapCat 运行在 Docker 容器中，请确认容器内已挂载该宿主机路径）")
                })),
            }
        }
        "file_download" => {
            let mut url = args.get("url").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if url.is_empty()
                && let Some(fid) = args.get("file_id").and_then(Value::as_str)
                && let Ok(raw) = transport.call_action("get_file", json!({ "file_id": fid })).await
            {
                url = raw
                    .get("data")
                    .and_then(|d| d.get("url").or_else(|| d.get("file")))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
            if url.is_empty() {
                return Ok(json!({ "ok": false, "error": "缺少可下载的 file_id 或 url" }));
            }
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("downloaded_file.bin");
            match download_url_via_host(&url, name, ctx, host, cancel).await {
                Ok(saved) => Ok(json!({ "ok": true, "saved_path": saved.to_string_lossy() })),
                Err(err) => Ok(json!({ "ok": false, "error": err })),
            }
        }
        "group_file_list" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let folder = args
                .get("folder_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let res = if let Some(fid) = folder {
                transport
                    .call_action(
                        "get_group_files_by_folder",
                        json!({ "group_id": id_param(&gid), "folder_id": fid }),
                    )
                    .await
            } else {
                transport
                    .call_action("get_group_root_files", json!({ "group_id": id_param(&gid) }))
                    .await
            }?;
            Ok(json!({ "ok": true, "group_id": gid, "raw": res }))
        }
        "group_file_download" => {
            let Some(gid) = resolve_group_id(&args, ctx) else {
                return Ok(json!({ "ok": false, "error": "缺少 group_id" }));
            };
            let fid = args.get("file_id").and_then(Value::as_str).unwrap_or("").trim();
            let busid = args.get("busid").and_then(Value::as_i64).unwrap_or(102);
            if fid.is_empty() {
                return Ok(json!({ "ok": false, "error": "缺少 file_id" }));
            }
            let res = transport
                .call_action(
                    "get_group_file_url",
                    json!({ "group_id": id_param(&gid), "file_id": fid, "busid": busid }),
                )
                .await?;
            let url = res
                .get("data")
                .and_then(|d| d.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if url.is_empty() {
                return Ok(json!({ "ok": false, "error": "未能获取群文件下载链接", "raw": res }));
            }
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("group_file.bin");
            match download_url_via_host(url, name, ctx, host, cancel).await {
                Ok(saved) => Ok(json!({ "ok": true, "saved_path": saved.to_string_lossy() })),
                Err(err) => Ok(json!({ "ok": false, "error": err })),
            }
        }
        other => Err(ChannelError::Unsupported(format!(
            "unknown napcat QQ tool: {other}"
        ))),
    }
}
