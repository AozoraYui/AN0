use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::sync::Arc;

use an0_config::{DrawPreset, ModelGroup, RegistrationMode};
use an0_llm::LlmRequestType;
use an0_observability::sanitize_log_text;
use an0_protocol::{
    AdminAccountItem, ClientFrame, DrawPresetItem, ErrorCode, InviteStatusItem, ModelStatusEntry,
    ModelTestTarget, ServerFrame, SystemEventItem,
};
use an0_storage::{
    AccountError, DEFAULT_INVITE_TTL_MS, EventCategory, EventQuery, EventSeverity,
    InviteCreateInput, MAX_INVITE_TTL_MS, MIN_INVITE_TTL_MS, generate_base64url_secret,
    validate_qq, validate_username,
};
use chrono::Utc;
use serde_json::Value;
use subtle::ConstantTimeEq as _;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use crate::state::{ActiveModelTest, AdminChallenge, ConnSession, ConnState, ServerInner, sha256_bytes};

fn require_admin_message<'a>(
    server: &ServerInner,
    conn: &ConnState,
    session: &ConnSession,
    req_id: Option<&'a str>,
) -> Option<&'a str> {
    let Some(rid) = req_id else {
        server.send_error(&conn.handle, false, None, ErrorCode::RequestIdRequired, None);
        return None;
    };
    if !server.is_admin_account(&session.account.id) {
        server.audit("admin_forbidden", &conn.peer);
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::Forbidden,
            Some("仅管理员可执行此操作"),
        );
        return None;
    }
    Some(rid)
}

const MAX_PRESETS: usize = 100;
const MAX_PRESET_COMMAND_CHARS: usize = 32;
const MAX_PRESET_NAME_CHARS: usize = 80;
const MAX_PRESET_PROMPT_CHARS: usize = 16_000;
const MAX_PRESET_ALIASES: usize = 8;

/// `String.prototype.length` semantics (UTF-16 code units) for byte-for-byte limit parity with JS.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn normalize_preset_token(raw: &str) -> String {
    raw.trim().trim_start_matches('#').trim().to_string()
}

/// `/[\s\u0000-\u001F\u007F]/`
fn is_invalid_token_char(c: char) -> bool {
    c.is_whitespace() || c == '\u{FEFF}' || matches!(c, '\u{0000}'..='\u{001F}' | '\u{007F}')
}

/// `/[\u0000-\u001F\u007F]/`
fn is_invalid_name_char(c: char) -> bool {
    matches!(c, '\u{0000}'..='\u{001F}' | '\u{007F}')
}

/// `/[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F]/` (allows `\t`, `\n`, `\r`)
fn is_invalid_prompt_char(c: char) -> bool {
    matches!(c, '\u{0000}'..='\u{0008}' | '\u{000B}' | '\u{000C}' | '\u{000E}'..='\u{001F}' | '\u{007F}')
}

/// Mirrors `getReservedDrawPresetTokens()` in legacy `utils/mobile_ws.js`.
fn reserved_draw_preset_tokens(server: &ServerInner) -> HashSet<String> {
    let cfg = server.config_store.get();
    let raw_chat = cfg.models.features.chat_command.trim().to_lowercase();
    let raw_draw = cfg.models.features.draw_command.trim().to_lowercase();
    let chat_cmd = if raw_chat.is_empty() { "chat".to_string() } else { raw_chat };
    let draw_cmd = if raw_draw.is_empty() { "draw".to_string() } else { raw_draw };
    let mut set: HashSet<String> = [
        "ai", "取消", "画图预设列表", "画图预设list", "画图预设列表pro", "画图预设重载",
        "画图预设添加", "画图预设删除", "添加预设别名", "删除预设别名",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    for p in ["", "f", "p", "u", "flash", "pro", "ultra"] {
        set.insert(format!("{p}{chat_cmd}"));
        set.insert(format!("{p}s{chat_cmd}"));
        set.insert(format!("{p}{draw_cmd}"));
    }
    set
}

fn sanitize_draw_presets(raw: &[DrawPreset]) -> Vec<DrawPresetItem> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in raw {
        let cmd: String = p.command.trim().chars().take(64).collect();
        let prompt: String = p.prompt.trim().chars().take(16_000).collect();
        if cmd.is_empty() || prompt.is_empty() {
            continue;
        }
        if !seen.insert(cmd.to_ascii_lowercase()) {
            continue;
        }
        let name: String = if p.name.trim().is_empty() {
            cmd.clone()
        } else {
            p.name.trim().chars().take(120).collect()
        };
        let mut alias_seen = HashSet::new();
        let mut aliases = Vec::new();
        for a in &p.aliases {
            let clean: String = a.trim().chars().take(64).collect();
            if !clean.is_empty() && alias_seen.insert(clean.to_ascii_lowercase()) {
                aliases.push(clean);
                if aliases.len() >= 8 {
                    break;
                }
            }
        }
        let preview: String = prompt.chars().take(2000).collect();
        out.push(DrawPresetItem {
            command: cmd,
            name,
            aliases,
            prompt,
            prompt_preview: preview,
        });
        if out.len() >= 100 {
            break;
        }
    }
    out
}

fn broadcast_draw_presets(server: &ServerInner, presets: &[DrawPresetItem], except_conn_id: Option<&str>) {
    let now = Utc::now().timestamp_millis();
    for entry in server.connections.iter() {
        let st = entry.value();
        if except_conn_id == Some(st.conn_id.as_str()) || st.session_snapshot().is_none() {
            continue;
        }
        st.handle.send_frame(&ServerFrame::DrawPresets {
            request_id: None,
            generated_at: now,
            presets: presets.to_vec(),
        });
    }
}

fn build_model_group_status_maps(
    server: &ServerInner,
    category: &str,
    group_filter: Option<ModelGroup>,
) -> (BTreeMap<String, Vec<ModelStatusEntry>>, BTreeMap<String, Vec<ModelStatusEntry>>) {
    let snap = server.client.model_group_status_snapshot();
    let want_chat = category == "all" || category == "chat";
    let want_draw = category == "all" || category == "draw";
    let draw_allowed = if server.draw_image_available || server.draw_only_available {
        server.available_draw_model_groups.as_slice()
    } else {
        &[]
    };

    let mut chat_groups = BTreeMap::new();
    let mut draw_groups = BTreeMap::new();

    let parse_entries = |arr: Option<&Vec<Value>>| -> Vec<ModelStatusEntry> {
        let Some(items) = arr else {
            return Vec::new();
        };
        items
            .iter()
            .map(|item| {
                let provider_id = item["provider_id"].as_str().unwrap_or("").to_string();
                let model_key = item["id"].as_str().unwrap_or("").to_string();
                let model_id = item["model_id"].as_str().unwrap_or(&model_key).to_string();
                let raw_alias = item["alias"].as_str().unwrap_or("").trim().to_string();
                let alias = (!raw_alias.is_empty() && raw_alias != model_id).then_some(raw_alias);
                let display_name = alias.clone().unwrap_or_else(|| model_id.clone());
                let provider_name = item["provider"].as_str().unwrap_or(&provider_id).to_string();
                let success_count = item["success_count"].as_u64().unwrap_or(0);
                let fail_count = item["fail_count"].as_u64().unwrap_or(0);
                let total_count = success_count + fail_count;
                let success_rate = if total_count > 0 {
                    Some(((success_count as f64 / total_count as f64) * 1000.0).round() / 10.0)
                } else {
                    None
                };
                let avg_latency_ms = item["avg_latency_ms"].as_u64().filter(|&v| v > 0);
                let last_used_ms = item["last_used"].as_i64().filter(|&v| v > 0);
                ModelStatusEntry {
                    provider_id,
                    model_key,
                    model_id,
                    alias,
                    display_name,
                    provider_name,
                    disabled: item["disabled"].as_bool().unwrap_or(false),
                    multimodal: item["multimodal"].as_bool().unwrap_or(true),
                    per_call: item["per_call"].as_bool().unwrap_or(false),
                    success_count,
                    fail_count,
                    total_count,
                    success_rate,
                    avg_latency_ms,
                    last_used_ms,
                    cooldown_remaining_secs: item["cooldown_remaining_secs"].as_u64().unwrap_or(0),
                }
            })
            .collect()
    };

    if want_chat {
        for &g in &server.available_model_groups {
            if group_filter.is_some_and(|f| f != g) {
                continue;
            }
            let key = g.as_str().to_string();
            let list = snap["groups"][&key]["chat"].as_array();
            chat_groups.insert(key, parse_entries(list));
        }
    }
    if want_draw {
        for &g in draw_allowed {
            if group_filter.is_some_and(|f| f != g) {
                continue;
            }
            let key = g.as_str().to_string();
            let list = snap["groups"][&key]["draw"].as_array();
            draw_groups.insert(key, parse_entries(list));
        }
    }
    (chat_groups, draw_groups)
}

fn persist_mobile_ws_yaml_field(
    server: &ServerInner,
    updater: impl FnOnce(&mut serde_yaml_ng::Mapping),
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let path = &server.mobile_ws_config_file;
    if path.exists() {
        let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if !meta.file_type().is_file() || meta.file_type().is_symlink() {
            return Err("invalid mobile_ws config file type".into());
        }
    }
    let raw = if path.exists() {
        fs::read_to_string(path).map_err(|e| e.to_string())?
    } else {
        String::new()
    };
    let mut map: serde_yaml_ng::Mapping = if raw.trim().is_empty() {
        serde_yaml_ng::Mapping::new()
    } else {
        match serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&raw).map_err(|e| e.to_string())? {
            serde_yaml_ng::Value::Mapping(m) => m,
            serde_yaml_ng::Value::Null => serde_yaml_ng::Mapping::new(),
            _ => return Err("mobile_ws.yaml root must be a YAML mapping".into()),
        }
    };
    updater(&mut map);
    let rendered = serde_yaml_ng::to_string(&serde_yaml_ng::Value::Mapping(map))
        .map_err(|e| e.to_string())?;
    an0_config::files::atomic_write_string(path, &rendered).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    if server.config_override.is_none() {
        let _ = server.config_store.reload();
    }
    Ok(())
}

/// Removes an admin account ID from both live state and `mobile_ws.yaml`, revoking its sessions.
pub fn remove_admin_account(server: &ServerInner, account_id: &str) -> Result<bool, String> {
    let norm = account_id.trim().to_ascii_lowercase();
    let (removed, next_admins) = {
        let mut set = server
            .admin_account_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let removed = set.remove(&norm);
        let mut v: Vec<String> = set.iter().cloned().collect();
        v.sort();
        (removed, v)
    };
    if !removed {
        return Ok(false);
    }
    if let Err(err) = persist_mobile_ws_yaml_field(server, |map| {
        map.insert(
            serde_yaml_ng::Value::String("admin_account_ids".into()),
            serde_yaml_ng::Value::Sequence(
                next_admins
                    .iter()
                    .cloned()
                    .map(serde_yaml_ng::Value::String)
                    .collect(),
            ),
        );
    }) {
        server
            .admin_account_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(norm);
        return Err(format!("写入 mobile_ws.yaml 失败: {err}"));
    }
    server.invalidate_sessions(Some(&norm), None, None, false);
    Ok(true)
}

pub async fn handle_admin_frame(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    frame: ClientFrame,
) -> Result<(), AccountError> {
    let now_ms = Utc::now().timestamp_millis();

    match frame {
        ClientFrame::DrawPresets {} => {
            if !server.rate_limiter.allow("draw-presets-account", &session.account.id, 60, 60_000) {
                server.send_error(&conn.handle, false, req_id, ErrorCode::RateLimited, None);
                return Ok(());
            }
            if !server.draw_only_available {
                server.send_error(&conn.handle, false, req_id, ErrorCode::DrawImageUnavailable, None);
                return Ok(());
            }
            let presets = sanitize_draw_presets(&server.get_draw_presets());
            conn.handle.send_frame(&ServerFrame::DrawPresets {
                request_id: req_id.map(ToString::to_string),
                generated_at: now_ms,
                presets,
            });
        }
        ClientFrame::AdminDrawPresetUpsert { original_command, command, name, aliases, prompt } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            if !server.draw_only_available {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::DrawImageUnavailable, Some("当前服务端未启用绘图预设功能"));
                return Ok(());
            }
            if !server.rate_limiter.allow("admin-draw-preset-account", &session.account.id, 30, 60_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            // Mirrors `_handleAdminDrawPresetUpsert` in legacy `utils/mobile_ws.js` exactly:
            // only the submitted entry is validated (existing on-disk presets are trusted as-is),
            // own aliases are de-duplicated case-insensitively, then reserved + cross-preset
            // conflicts are checked against the submitted tokens only.
            let clean_cmd = normalize_preset_token(&command);
            let clean_orig = original_command
                .as_deref()
                .map(normalize_preset_token)
                .filter(|s| !s.is_empty());
            if clean_cmd.is_empty()
                || js_len(&clean_cmd) > MAX_PRESET_COMMAND_CHARS
                || clean_cmd.chars().any(is_invalid_token_char)
            {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidPresetCommand, None);
                return Ok(());
            }
            let clean_name = name.trim().to_string();
            if clean_name.is_empty()
                || js_len(&clean_name) > MAX_PRESET_NAME_CHARS
                || clean_name.chars().any(is_invalid_name_char)
            {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidPresetName, None);
                return Ok(());
            }
            let clean_prompt = prompt.replace("\r\n", "\n").replace('\r', "\n").trim().to_string();
            if clean_prompt.is_empty()
                || js_len(&clean_prompt) > MAX_PRESET_PROMPT_CHARS
                || clean_prompt.chars().any(is_invalid_prompt_char)
            {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidPresetPrompt, None);
                return Ok(());
            }

            let mut own_tokens: Vec<String> = vec![clean_cmd.to_lowercase()];
            let mut clean_aliases: Vec<String> = Vec::new();
            for raw_alias in aliases.unwrap_or_default() {
                let alias = normalize_preset_token(&raw_alias);
                if alias.is_empty() {
                    continue;
                }
                if js_len(&alias) > MAX_PRESET_COMMAND_CHARS || alias.chars().any(is_invalid_token_char) {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidPresetAlias, None);
                    return Ok(());
                }
                let lower = alias.to_lowercase();
                if own_tokens.contains(&lower) {
                    continue;
                }
                own_tokens.push(lower);
                clean_aliases.push(alias);
                if clean_aliases.len() > MAX_PRESET_ALIASES {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidPresetAlias, None);
                    return Ok(());
                }
            }

            let reserved = reserved_draw_preset_tokens(server);
            if own_tokens.iter().any(|t| reserved.contains(t)) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::PresetConflict, None);
                return Ok(());
            }

            let mut current = server.get_draw_presets();
            let edit_idx = if let Some(ref orig) = clean_orig {
                let target = orig.to_lowercase();
                match current.iter().position(|p| p.command.trim().to_lowercase() == target) {
                    Some(idx) => Some(idx),
                    None => {
                        server.send_error(&conn.handle, false, Some(rid), ErrorCode::PresetNotFound, Some(&format!("未找到预设 #{orig}")));
                        return Ok(());
                    }
                }
            } else {
                if current.len() >= MAX_PRESETS {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::PresetLimitReached, None);
                    return Ok(());
                }
                None
            };

            for (i, existing) in current.iter().enumerate() {
                if Some(i) == edit_idx {
                    continue;
                }
                let existing_cmd = existing.command.trim();
                let conflict = (!existing_cmd.is_empty() && own_tokens.contains(&existing_cmd.to_lowercase()))
                    || existing.aliases.iter().any(|a| {
                        let t = a.trim();
                        !t.is_empty() && own_tokens.contains(&t.to_lowercase())
                    });
                if conflict {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::PresetConflict, None);
                    return Ok(());
                }
            }

            let entry = DrawPreset {
                command: clean_cmd.clone(),
                name: clean_name,
                prompt: clean_prompt,
                aliases: clean_aliases,
            };
            let action = if let Some(idx) = edit_idx {
                current[idx] = entry;
                "updated"
            } else {
                current.push(entry);
                "created"
            };

            if let Err(err) = server.save_draw_presets(&current) {
                warn!(error = %err, "failed to save draw presets");
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::PresetWriteFailed, Some("保存作图预设失败"));
                return Ok(());
            }

            let sanitized = sanitize_draw_presets(&current);
            let saved = sanitized
                .iter()
                .find(|p| p.command.eq_ignore_ascii_case(&clean_cmd))
                .cloned()
                .unwrap_or_else(|| DrawPresetItem {
                    command: clean_cmd,
                    name: String::new(),
                    aliases: Vec::new(),
                    prompt: String::new(),
                    prompt_preview: String::new(),
                });
            server.audit(&format!("admin_draw_preset_{action}"), &conn.peer);
            conn.handle.send_frame(&ServerFrame::AdminDrawPresetSaved {
                request_id: rid.to_string(),
                action: action.to_string(),
                preset: saved,
                generated_at: now_ms,
                presets: sanitized.clone(),
            });
            broadcast_draw_presets(server, &sanitized, Some(&conn.conn_id));
        }
        ClientFrame::AdminDrawPresetDelete { command } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            if !server.draw_only_available {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::DrawImageUnavailable, None);
                return Ok(());
            }
            if !server.rate_limiter.allow("admin-draw-preset-account", &session.account.id, 30, 60_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let clean = command.trim().trim_start_matches('#').trim().to_string();
            if clean.is_empty() || clean.chars().count() > 32 {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidPresetCommand, None);
                return Ok(());
            }
            let mut current = server.get_draw_presets();
            let Some(idx) = current.iter().position(|p| p.command.trim().eq_ignore_ascii_case(&clean)) else {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::PresetNotFound, None);
                return Ok(());
            };
            let removed = current.remove(idx);
            if server.save_draw_presets(&current).is_err() {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::PresetWriteFailed, None);
                return Ok(());
            }
            let sanitized = sanitize_draw_presets(&current);
            server.audit("admin_draw_preset_deleted", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AdminDrawPresetDeleted {
                request_id: rid.to_string(),
                command: removed.command,
                generated_at: now_ms,
                presets: sanitized.clone(),
            });
            broadcast_draw_presets(server, &sanitized, Some(&conn.conn_id));
        }
        ClientFrame::ModelsGroupStatus { category, group } => {
            if !server.rate_limiter.allow("models-group-status-account", &session.account.id, 60, 60_000) {
                server.send_error(&conn.handle, false, req_id, ErrorCode::RateLimited, None);
                return Ok(());
            }
            let cat = category.as_deref().unwrap_or("all").trim().to_ascii_lowercase();
            if !matches!(cat.as_str(), "all" | "chat" | "draw") {
                server.send_error(&conn.handle, false, req_id, ErrorCode::InvalidChatOptions, None);
                return Ok(());
            }
            let g_filter = match group.as_deref() {
                None => None,
                Some(raw) => match ModelGroup::parse(raw) {
                    Some(g) => Some(g),
                    None => {
                        server.send_error(&conn.handle, false, req_id, ErrorCode::InvalidChatOptions, None);
                        return Ok(());
                    }
                },
            };
            if let Some(g) = g_filter {
                let draw_ok = (server.draw_image_available || server.draw_only_available)
                    && server.available_draw_model_groups.contains(&g);
                let valid = ((cat == "all" || cat == "chat") && server.available_model_groups.contains(&g))
                    || ((cat == "all" || cat == "draw") && draw_ok);
                if !valid {
                    server.send_error(&conn.handle, false, req_id, ErrorCode::ModelGroupUnavailable, None);
                    return Ok(());
                }
            }
            let (chat_groups, draw_groups) = build_model_group_status_maps(server, &cat, g_filter);
            conn.handle.send_frame(&ServerFrame::ModelsGroupStatus {
                request_id: req_id.map(ToString::to_string),
                generated_at: now_ms,
                chat_groups,
                draw_groups,
            });
        }
        ClientFrame::AdminModelsTest { category, group, provider_id, model_key } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            let cat = category.trim().to_ascii_lowercase();
            let Some(grp) = ModelGroup::parse(&group) else {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidChatOptions, None);
                return Ok(());
            };
            if !matches!(cat.as_str(), "chat" | "draw") {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidChatOptions, None);
                return Ok(());
            }
            let allowed = if cat == "draw" {
                if server.draw_image_available || server.draw_only_available {
                    server.available_draw_model_groups.contains(&grp)
                } else {
                    false
                }
            } else {
                server.available_model_groups.contains(&grp)
            };
            if !allowed {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::ModelGroupUnavailable, None);
                return Ok(());
            }

            let pid = provider_id.as_deref().unwrap_or("").trim().to_string();
            let mkey = model_key.as_deref().unwrap_or("").trim().to_string();
            if pid.is_empty() != mkey.is_empty() {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidChatOptions, None);
                return Ok(());
            }
            if pid.len() > 80 || mkey.len() > 128 {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldLength, None);
                return Ok(());
            }

            if !server.rate_limiter.allow("admin-model-test-account", &session.account.id, 12, 60_000)
                || !server.rate_limiter.allow("admin-model-test-ip", &conn.peer, 20, 60_000)
            {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            if server
                .active_model_tests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&session.account.id)
            {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::ModelTestBusy, None);
                return Ok(());
            }

            let (chat_map, draw_map) = build_model_group_status_maps(server, &cat, Some(grp));
            let group_models = if cat == "draw" {
                draw_map.get(grp.as_str()).cloned().unwrap_or_default()
            } else {
                chat_map.get(grp.as_str()).cloned().unwrap_or_default()
            };

            let targets: Vec<ModelStatusEntry> = if !pid.is_empty() {
                let Some(found) = group_models.into_iter().find(|m| m.provider_id == pid && m.model_key == mkey) else {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::ModelNotFound, None);
                    return Ok(());
                };
                if found.disabled {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::ModelDisabled, None);
                    return Ok(());
                }
                vec![found]
            } else {
                let mut seen = HashSet::new();
                let list: Vec<_> = group_models
                    .into_iter()
                    .filter(|m| !m.disabled && seen.insert(format!("{}/{}", m.provider_id, m.model_key)))
                    .collect();
                if list.is_empty() {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::NoTestableModels, None);
                    return Ok(());
                }
                list
            };

            let test_id = Uuid::new_v4().to_string();
            let cancel = CancellationToken::new();
            let acct_id = session.account.id.clone();
            server
                .active_model_tests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    acct_id.clone(),
                    ActiveModelTest {
                        test_id: test_id.clone(),
                        conn_id: conn.conn_id.clone(),
                        cancel: cancel.clone(),
                    },
                );

            let total = targets.len();
            conn.handle.send_frame(&ServerFrame::AdminModelsTestStarted {
                request_id: rid.to_string(),
                test_id: test_id.clone(),
                category: cat.clone(),
                group: grp.as_str().to_string(),
                total,
                targets: targets
                    .iter()
                    .map(|t| ModelTestTarget {
                        provider_id: t.provider_id.clone(),
                        model_key: t.model_key.clone(),
                        model_id: t.model_id.clone(),
                        display_name: t.display_name.clone(),
                    })
                    .collect(),
            });

            let srv = Arc::clone(server);
            let handle = conn.handle.clone();
            let req_type = if cat == "draw" { LlmRequestType::Image } else { LlmRequestType::Chat };
            let concurrency = if cat == "draw" { 1 } else { 2.min(total) };

            tokio::spawn(async move {
                let queue = Arc::new(tokio::sync::Mutex::new(targets.into_iter().collect::<std::collections::VecDeque<_>>()));
                let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let ok_cnt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let fail_cnt = Arc::new(std::sync::atomic::AtomicUsize::new(0));

                let mut workers = Vec::with_capacity(concurrency);
                for _ in 0..concurrency {
                    let q = Arc::clone(&queue);
                    let s = Arc::clone(&srv);
                    let h = handle.clone();
                    let c = cancel.clone();
                    let tid = test_id.clone();
                    let cat_w = cat.clone();
                    let comp = Arc::clone(&completed);
                    let okc = Arc::clone(&ok_cnt);
                    let failc = Arc::clone(&fail_cnt);
                    workers.push(tokio::spawn(async move {
                        loop {
                            if c.is_cancelled() || s.stopping.load(std::sync::atomic::Ordering::Acquire) {
                                break;
                            }
                            let target = { q.lock().await.pop_front() };
                            let Some(t) = target else {
                                break;
                            };
                            let cur_done = comp.load(std::sync::atomic::Ordering::Acquire);
                            h.send_frame(&ServerFrame::AdminModelsTestProgress {
                                test_id: tid.clone(),
                                category: cat_w.clone(),
                                group: grp.as_str().to_string(),
                                provider_id: t.provider_id.clone(),
                                model_key: t.model_key.clone(),
                                status: "running".into(),
                                completed: cur_done,
                                total,
                            });

                            let reference = format!("{}/{}", t.provider_id, t.model_key);
                            let res = s
                                .client
                                .test_model(&reference, Some(req_type), None, None, c.clone(), true)
                                .await;
                            if res.cancelled || c.is_cancelled() {
                                break;
                            }
                            let now_done = comp.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                            if res.success {
                                okc.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                            } else {
                                failc.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                            }
                            let (cm, dm) = build_model_group_status_maps(&s, &cat_w, Some(grp));
                            let entry = if cat_w == "draw" {
                                dm.get(grp.as_str())
                            } else {
                                cm.get(grp.as_str())
                            }
                            .and_then(|v| {
                                v.iter()
                                    .find(|e| e.provider_id == t.provider_id && e.model_key == t.model_key)
                                    .cloned()
                            });
                            let safe_err = (!res.success).then(|| {
                                sanitize_log_text(res.error.as_deref().unwrap_or("测试失败"))
                                    .chars()
                                    .take(240)
                                    .collect()
                            });
                            h.send_frame(&ServerFrame::AdminModelsTestResult {
                                test_id: tid.clone(),
                                category: cat_w.clone(),
                                group: grp.as_str().to_string(),
                                provider_id: t.provider_id,
                                model_key: t.model_key,
                                model_id: t.model_id,
                                display_name: t.display_name,
                                success: res.success,
                                elapsed_ms: res.elapsed_ms,
                                error: safe_err,
                                entry,
                                completed: now_done,
                                total,
                            });
                        }
                    }));
                }

                for w in workers {
                    let _ = w.await;
                }

                let cancelled = cancel.is_cancelled() || srv.stopping.load(std::sync::atomic::Ordering::Acquire);
                let (chat_groups, draw_groups) = build_model_group_status_maps(&srv, "all", None);
                handle.send_frame(&ServerFrame::AdminModelsTestDone {
                    test_id: test_id.clone(),
                    category: cat,
                    group: grp.as_str().to_string(),
                    cancelled,
                    completed: completed.load(std::sync::atomic::Ordering::Acquire),
                    total,
                    success_count: ok_cnt.load(std::sync::atomic::Ordering::Acquire),
                    fail_count: fail_cnt.load(std::sync::atomic::Ordering::Acquire),
                    generated_at: Utc::now().timestamp_millis(),
                    chat_groups,
                    draw_groups,
                });
                let mut tests = srv.active_model_tests.lock().unwrap_or_else(|e| e.into_inner());
                if tests.get(&acct_id).is_some_and(|t| t.test_id == test_id) {
                    tests.remove(&acct_id);
                }
            });
        }
        ClientFrame::AdminModelsTestCancel { test_id } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            let matched = {
                let tests = server.active_model_tests.lock().unwrap_or_else(|e| e.into_inner());
                tests.get(&session.account.id).and_then(|t| {
                    if test_id.as_deref().is_none_or(|id| id == t.test_id) {
                        t.cancel.cancel();
                        Some(t.test_id.clone())
                    } else {
                        None
                    }
                })
            };
            conn.handle.send_frame(&ServerFrame::AdminModelsTestCancelled {
                request_id: rid.to_string(),
                cancelled: matched.is_some(),
                test_id: matched,
            });
        }
        ClientFrame::AdminEnrollmentRequest {} => {
            let Some(rid) = req_id else {
                server.send_error(&conn.handle, false, None, ErrorCode::RequestIdRequired, None);
                return Ok(());
            };
            let acct_id = session.account.id.to_ascii_lowercase();
            if server.is_admin_account(&acct_id) {
                conn.handle.send_frame(&ServerFrame::AdminEnrollmentAlreadyAdmin {
                    request_id: Some(rid.to_string()),
                    account: server.account_summary(&session.account),
                });
                return Ok(());
            }
            {
                let mut challenges = server.admin_challenges.lock().unwrap_or_else(|e| e.into_inner());
                challenges.retain(|_, ch| ch.expires_at > now_ms);
                if let Some(pending) = challenges.get(&acct_id) {
                    conn.handle.send_frame(&ServerFrame::AdminEnrollmentPending {
                        request_id: Some(rid.to_string()),
                        expires_at: pending.expires_at,
                    });
                    return Ok(());
                }
                if challenges.len() >= 256 {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::ServerBusy, None);
                    return Ok(());
                }
            }
            if !server.rate_limiter.allow("admin-enrollment-account", &acct_id, 1, 300_000)
                || !server.rate_limiter.allow("admin-enrollment-global", "all", 5, 300_000)
            {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let code = generate_base64url_secret(9); // 12 base64url chars
            let expires_at = now_ms + 300_000;
            let digest = sha256_bytes(&code);
            server
                .admin_challenges
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    acct_id.clone(),
                    AdminChallenge {
                        account_id: acct_id.clone(),
                        session_id: session.session_id.clone(),
                        digest,
                        expires_at,
                        attempts: 0,
                    },
                );
            (server.secret_writer)(
                &format!("移动端管理员授权码（账号 {acct_id}，5 分钟有效，一次性）："),
                &code,
            );
            server.audit("admin_enrollment_requested", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AdminEnrollmentPending {
                request_id: Some(rid.to_string()),
                expires_at,
            });
        }
        ClientFrame::AdminEnrollmentConfirm { code } => {
            let Some(rid) = req_id else {
                server.send_error(&conn.handle, false, None, ErrorCode::RequestIdRequired, None);
                return Ok(());
            };
            let acct_id = session.account.id.to_ascii_lowercase();
            if server.is_admin_account(&acct_id) {
                conn.handle.send_frame(&ServerFrame::AdminEnrollmentAlreadyAdmin {
                    request_id: Some(rid.to_string()),
                    account: server.account_summary(&session.account),
                });
                return Ok(());
            }
            if !server.rate_limiter.allow("admin-enrollment-confirm", &acct_id, 5, 300_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let check_result: Result<(), ErrorCode> = {
                let mut challenges = server.admin_challenges.lock().unwrap_or_else(|e| e.into_inner());
                let Some(ch) = challenges.get_mut(&acct_id) else {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidAdminChallenge, None);
                    return Ok(());
                };
                if ch.session_id != session.session_id {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidAdminChallenge, None);
                    return Ok(());
                }
                if ch.expires_at <= now_ms {
                    challenges.remove(&acct_id);
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::AdminChallengeExpired, None);
                    return Ok(());
                }
                let valid_fmt = code.len() == 12
                    && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
                let supplied = sha256_bytes(&code);
                if !valid_fmt || !bool::from(supplied.ct_eq(&ch.digest)) {
                    ch.attempts += 1;
                    let locked = ch.attempts >= 5;
                    if locked {
                        challenges.remove(&acct_id);
                    }
                    Err(if locked {
                        ErrorCode::AdminChallengeLocked
                    } else {
                        ErrorCode::InvalidAdminCode
                    })
                } else {
                    challenges.remove(&acct_id);
                    Ok(())
                }
            };
            if let Err(code_err) = check_result {
                server.audit("admin_enrollment_invalid_code", &conn.peer);
                server.send_error(&conn.handle, false, Some(rid), code_err, None);
                return Ok(());
            }

            let next_admins: Vec<String> = {
                let mut set = server.admin_account_ids.lock().unwrap_or_else(|e| e.into_inner());
                set.insert(acct_id.clone());
                let mut v: Vec<String> = set.iter().cloned().collect();
                v.sort();
                v
            };
            if persist_mobile_ws_yaml_field(server, |map| {
                map.insert(
                    serde_yaml_ng::Value::String("admin_account_ids".into()),
                    serde_yaml_ng::Value::Sequence(
                        next_admins
                            .iter()
                            .cloned()
                            .map(serde_yaml_ng::Value::String)
                            .collect(),
                    ),
                );
            })
            .is_err()
            {
                server
                    .admin_account_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&acct_id);
                server.send_error(
                    &conn.handle,
                    false,
                    Some(rid),
                    ErrorCode::AdminConfigWriteFailed,
                    Some("管理员身份未保存，请检查移动端配置文件权限和 YAML 格式"),
                );
                return Ok(());
            }
            server.audit("admin_enrollment_granted", &conn.peer);
            info!(account = %session.account.username, "mobile admin enrollment completed");
            let summary = server.account_summary(&session.account);
            for entry in server.connections.iter() {
                let st = entry.value();
                if st
                    .session_snapshot()
                    .is_some_and(|s| s.account.id.eq_ignore_ascii_case(&acct_id))
                {
                    st.handle.send_frame(&ServerFrame::AccountRoleChanged {
                        account: summary.clone(),
                    });
                }
            }
            conn.handle.send_frame(&ServerFrame::AdminEnrollmentCompleted {
                request_id: Some(rid.to_string()),
                account: summary,
            });
        }
        ClientFrame::AdminInviteList {} => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            let invites = server.account_store.list_registration_invites().await?;
            let items = invites
                .into_iter()
                .map(|inv| {
                    let status = if inv.revoked_at.is_some() {
                        "revoked"
                    } else if inv.used_count >= inv.max_uses {
                        "exhausted"
                    } else if inv.expires_at <= now_ms {
                        "expired"
                    } else {
                        "active"
                    };
                    InviteStatusItem {
                        id: inv.invite_id,
                        invite_code: None,
                        invite_code_hint: inv.invite_code_hint,
                        access_code: None,
                        access_code_hint: inv.access_code_hint,
                        note: inv.note,
                        bound_qq: (!inv.bound_qq.is_empty()).then_some(inv.bound_qq),
                        max_uses: inv.max_uses,
                        used_count: inv.used_count,
                        created_by: Some(inv.created_by),
                        created_at: inv.created_at,
                        expires_at: inv.expires_at,
                        ttl_seconds: inv.ttl_seconds,
                        revoked_at: inv.revoked_at,
                        status: Some(status.to_string()),
                    }
                })
                .collect();
            conn.handle.send_frame(&ServerFrame::AdminInviteList {
                request_id: rid.to_string(),
                registration_mode: server.registration_mode().as_str().to_string(),
                invite_ttl_seconds: (DEFAULT_INVITE_TTL_MS / 1000) as u64,
                min_invite_ttl_seconds: (MIN_INVITE_TTL_MS / 1000) as u64,
                max_invite_ttl_seconds: (MAX_INVITE_TTL_MS / 1000) as u64,
                invites: items,
            });
        }
        ClientFrame::AdminInviteCreate { note, max_uses, ttl_minutes, ttl_seconds, bound_qq } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            if note.as_ref().is_some_and(|n| n.chars().count() > 40) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldLength, Some("备注最多 40 个字符"));
                return Ok(());
            }
            let bqq = bound_qq.as_deref().map(str::trim).filter(|s| !s.is_empty());
            if let Some(q) = bqq
                && validate_qq(q).is_none()
            {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidQq, Some("预绑定 QQ 号须为 5-12 位数字"));
                return Ok(());
            }
            let mu = max_uses.unwrap_or(1);
            if !(1..=10).contains(&mu) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldValue, Some("可用次数须为 1-10"));
                return Ok(());
            }
            if bqq.is_some() && mu != 1 {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldValue, Some("预绑定 QQ 的邀请码仅限单次使用（1 次）"));
                return Ok(());
            }
            let ttl_ms = if let Some(mins) = ttl_minutes {
                let max_mins = (MAX_INVITE_TTL_MS / 60_000) as u64;
                if !(1..=max_mins).contains(&mins) {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldValue, None);
                    return Ok(());
                }
                (mins as i64) * 60_000
            } else if let Some(secs) = ttl_seconds {
                let min_s = (MIN_INVITE_TTL_MS / 1000) as u64;
                let max_s = (MAX_INVITE_TTL_MS / 1000) as u64;
                if !(min_s..=max_s).contains(&secs) {
                    server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldValue, None);
                    return Ok(());
                }
                (secs as i64) * 1000
            } else {
                DEFAULT_INVITE_TTL_MS
            };
            if !server.rate_limiter.allow("admin-invite-create", &session.account.id, 20, 600_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let created = server
                .account_store
                .create_registration_invite(
                    InviteCreateInput {
                        created_by: session.account.id.clone(),
                        note: note.unwrap_or_default(),
                        max_uses: mu,
                        ttl_ms,
                        bound_qq: bqq.map(ToString::to_string),
                    },
                    now_ms,
                )
                .await?;
            server.audit("invite_created", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AdminInviteCreated {
                request_id: rid.to_string(),
                registration_mode: server.registration_mode().as_str().to_string(),
                invite: InviteStatusItem {
                    id: created.invite_id,
                    invite_code: created.invite_code,
                    invite_code_hint: created.invite_code_hint,
                    access_code: created.access_code,
                    access_code_hint: created.access_code_hint,
                    note: created.note,
                    bound_qq: (!created.bound_qq.is_empty()).then_some(created.bound_qq),
                    max_uses: created.max_uses,
                    used_count: created.used_count,
                    created_by: None,
                    created_at: created.created_at,
                    expires_at: created.expires_at,
                    ttl_seconds: created.ttl_seconds,
                    revoked_at: None,
                    status: None,
                },
            });
        }
        ClientFrame::AdminInviteRevoke { invite_id } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            if invite_id.len() > 64 {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldValue, None);
                return Ok(());
            }
            let revoked_at = server
                .account_store
                .revoke_registration_invite(&invite_id, now_ms)
                .await?;
            server.close_onboarding_sockets(Some(&invite_id));
            server.audit("invite_revoked", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AdminInviteRevoked {
                request_id: rid.to_string(),
                invite_id,
                revoked_at,
            });
        }
        ClientFrame::AdminInviteDelete { invite_id } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            if invite_id.len() > 64 {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldValue, None);
                return Ok(());
            }
            if !server.rate_limiter.allow("admin-invite-delete", &session.account.id, 30, 600_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            server
                .account_store
                .delete_registration_invite(&invite_id, now_ms)
                .await?;
            server.audit("invite_deleted", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AdminInviteDeleted {
                request_id: rid.to_string(),
                invite_id,
            });
        }
        ClientFrame::AdminInvitePruneExpired {} => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            if !server.rate_limiter.allow("admin-invite-prune", &session.account.id, 15, 600_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let deleted_count = server.account_store.prune_expired_invites(now_ms).await?;
            server.audit("invite_expired_pruned", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AdminInvitePruned {
                request_id: rid.to_string(),
                deleted_count,
            });
        }
        ClientFrame::AdminInviteSetMode { registration_mode } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            let Some(mode) = RegistrationMode::parse(&registration_mode) else {
                server.send_error(
                    &conn.handle,
                    false,
                    Some(rid),
                    ErrorCode::InvalidFieldValue,
                    Some("注册模式仅支持 invite_only、open、closed"),
                );
                return Ok(());
            };
            *server
                .registration_mode_override
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(mode);
            let _ = persist_mobile_ws_yaml_field(server, |map| {
                map.insert(
                    serde_yaml_ng::Value::String("registration_mode".into()),
                    serde_yaml_ng::Value::String(mode.as_str().to_string()),
                );
                map.insert(
                    serde_yaml_ng::Value::String("registration_enabled".into()),
                    serde_yaml_ng::Value::Bool(mode != RegistrationMode::Closed),
                );
            });
            server.audit("registration_mode_changed", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AdminInviteModeUpdated {
                request_id: rid.to_string(),
                registration_mode: mode.as_str().to_string(),
            });
        }
        ClientFrame::AdminAccountList {} => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            if !server.rate_limiter.allow("admin-account-list", &session.account.id, 30, 60_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let accounts = server.account_store.list_accounts(200).await?;
            let online_ids = server.online_account_ids();
            let online_vers = server.online_account_client_versions();
            let items = accounts
                .into_iter()
                .map(|a| {
                    let ver = online_vers
                        .get(&a.id)
                        .map(|(l, _)| l.clone())
                        .or_else(|| (!a.last_client_version.is_empty()).then_some(a.last_client_version));
                    AdminAccountItem {
                        is_admin: server.is_admin_account(&a.id),
                        online: online_ids.contains(&a.id),
                        qq_user_id: (!a.qq_user_id.is_empty()).then_some(a.qq_user_id),
                        id: a.id,
                        username: a.username,
                        created_at: Some(a.created_at),
                        last_seen_at: a.last_seen_at,
                        last_client_version: ver,
                        bound_at: a.bound_at,
                    }
                })
                .collect();
            conn.handle.send_frame(&ServerFrame::AdminAccountList {
                request_id: rid.to_string(),
                accounts: items,
            });
        }
        ClientFrame::AdminAccountBindQq { account_id, qq } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            if account_id.len() > 64 || qq.len() > 24 {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldLength, None);
                return Ok(());
            }
            if !server.rate_limiter.allow("admin-account-bind", &session.account.id, 30, 600_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let updated = server
                .account_store
                .admin_bind_qq(&account_id, qq.trim(), now_ms)
                .await?;
            server.notify_account_bound(&updated, None);
            server.audit("admin_qq_bound", &conn.peer);
            let online_ids = server.online_account_ids();
            conn.handle.send_frame(&ServerFrame::AdminAccountQqBound {
                request_id: rid.to_string(),
                account: AdminAccountItem {
                    is_admin: server.is_admin_account(&updated.id),
                    online: online_ids.contains(&updated.id),
                    qq_user_id: (!updated.qq_user_id.is_empty()).then_some(updated.qq_user_id),
                    id: updated.id,
                    username: updated.username,
                    created_at: None,
                    last_seen_at: None,
                    last_client_version: None,
                    bound_at: None,
                },
            });
        }
        ClientFrame::AdminAccountUnbindQq { account_id } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            if account_id.len() > 64 {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldLength, None);
                return Ok(());
            }
            if !server.rate_limiter.allow("admin-account-bind", &session.account.id, 30, 600_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let (updated, changed, _) = server
                .account_store
                .admin_unbind_qq_keep_sessions(&account_id)
                .await?;
            if changed {
                server.notify_account_bound(&updated, None);
            }
            server.audit("admin_qq_unbound", &conn.peer);
            let online_ids = server.online_account_ids();
            conn.handle.send_frame(&ServerFrame::AdminAccountQqUnbound {
                request_id: rid.to_string(),
                account: AdminAccountItem {
                    is_admin: server.is_admin_account(&updated.id),
                    online: online_ids.contains(&updated.id),
                    qq_user_id: None,
                    id: updated.id,
                    username: updated.username,
                    created_at: None,
                    last_seen_at: None,
                    last_client_version: None,
                    bound_at: None,
                },
            });
        }
        ClientFrame::AdminAccountRename { account_id, username } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            let target_id = account_id.trim().to_ascii_lowercase();
            if Uuid::parse_str(&target_id).is_err() {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::AccountNotFound, Some("目标用户不存在"));
                return Ok(());
            }
            if validate_username(&username).is_none() {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidUsername, Some("用户名须为 3-32 位字母、数字或 ._-"));
                return Ok(());
            }
            let is_self = target_id.eq_ignore_ascii_case(&session.account.id);
            if !is_self && server.is_admin_account(&target_id) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::CannotModifyAdmin, Some("不能直接修改其他管理员的用户名"));
                return Ok(());
            }
            if !server.rate_limiter.allow("admin-account-rename", &session.account.id, 20, 600_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let (updated, prev) = server
                .account_store
                .rename_account(&target_id, &username)
                .await?;
            if is_self {
                let mut sg = conn.session.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut s) = *sg {
                    s.account.username = updated.username.clone();
                }
            }
            server.notify_account_profile_updated(&updated, is_self.then_some(conn.conn_id.as_str()));
            server.audit("admin_account_renamed", &conn.peer);
            let online_ids = server.online_account_ids();
            let online_vers = server.online_account_client_versions();
            conn.handle.send_frame(&ServerFrame::AdminAccountRenamed {
                request_id: rid.to_string(),
                previous_username: prev,
                account: AdminAccountItem {
                    is_admin: server.is_admin_account(&updated.id),
                    online: online_ids.contains(&updated.id),
                    qq_user_id: (!updated.qq_user_id.is_empty()).then_some(updated.qq_user_id),
                    last_client_version: online_vers.get(&updated.id).map(|(l, _)| l.clone()),
                    id: updated.id,
                    username: updated.username,
                    created_at: None,
                    last_seen_at: None,
                    bound_at: None,
                },
            });
        }
        ClientFrame::AdminAccountDelete { account_id } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            let target_id = account_id.trim().to_ascii_lowercase();
            if Uuid::parse_str(&target_id).is_err() {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::AccountNotFound, Some("目标用户不存在"));
                return Ok(());
            }
            if target_id.eq_ignore_ascii_case(&session.account.id) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::CannotDeleteSelf, Some("不能删除当前登录的管理员账号"));
                return Ok(());
            }
            if server.is_admin_account(&target_id) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::CannotDeleteAdmin, Some("不能直接删除管理员账号"));
                return Ok(());
            }
            if !server.rate_limiter.allow("admin-account-delete", &session.account.id, 15, 600_000) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let deleted = server.account_store.delete_account(&target_id).await?;
            server
                .last_seen_written_at
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&deleted.id);
            server
                .admin_challenges
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&deleted.id.to_ascii_lowercase());
            server.invalidate_sessions(Some(&deleted.id), None, None, false);
            server.audit("admin_account_deleted", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AdminAccountDeleted {
                request_id: rid.to_string(),
                account_id: deleted.id,
                username: deleted.username,
            });
        }
        ClientFrame::AdminEventsList {
            limit,
            category,
            severity,
            min_severity,
            unacked_only,
            keyword,
            since_minutes,
        } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            let Some(ref bus) = server.event_bus else {
                conn.handle.send_frame(&ServerFrame::AdminEventsListResult {
                    request_id: Some(rid.to_string()),
                    events: Vec::new(),
                    total: 0,
                    unacked_total: 0,
                    unacked_alert_count: 0,
                });
                return Ok(());
            };
            let parsed_category = match category.as_deref().map(str::trim) {
                None | Some("") | Some("all") => None,
                Some(raw) => match EventCategory::parse(raw) {
                    Some(c) => Some(c),
                    None => {
                        server.send_error(
                            &conn.handle,
                            false,
                            Some(rid),
                            ErrorCode::InvalidFieldValue,
                            Some("不支持的事件类别"),
                        );
                        return Ok(());
                    }
                },
            };
            let parsed_severity = match severity.as_deref().map(str::trim) {
                None | Some("") | Some("all") => None,
                Some(raw) => match EventSeverity::parse(raw) {
                    Some(s) => Some(s),
                    None => {
                        server.send_error(
                            &conn.handle,
                            false,
                            Some(rid),
                            ErrorCode::InvalidFieldValue,
                            Some("不支持的事件级别"),
                        );
                        return Ok(());
                    }
                },
            };
            let parsed_min_severity = match min_severity.as_deref().map(str::trim) {
                None | Some("") | Some("all") => None,
                Some(raw) => match EventSeverity::parse(raw) {
                    Some(s) => Some(s),
                    None => {
                        server.send_error(
                            &conn.handle,
                            false,
                            Some(rid),
                            ErrorCode::InvalidFieldValue,
                            Some("不支持的最低事件级别"),
                        );
                        return Ok(());
                    }
                },
            };
            let since_ms = since_minutes
                .filter(|&m| m > 0)
                .map(|m| now_ms.saturating_sub(m.min(129_600) * 60 * 1000));
            let query = EventQuery {
                since_ms,
                category: parsed_category,
                severity: parsed_severity,
                min_severity: parsed_min_severity,
                unacked_only: unacked_only.unwrap_or(false),
                keyword: keyword.and_then(|k| {
                    let t = k.trim().to_string();
                    (!t.is_empty()).then_some(t)
                }),
                limit: limit.unwrap_or(50).clamp(1, 200) as usize,
            };
            let bus_c = Arc::clone(bus);
            let queried = tokio::task::spawn_blocking(move || {
                let rows = bus_c.query(&query)?;
                let stats = bus_c.stats(None)?;
                Ok::<_, an0_storage::EventStoreError>((rows, stats))
            })
            .await;
            match queried {
                Ok(Ok((rows, stats))) => {
                    let events = rows
                        .into_iter()
                        .map(|r| SystemEventItem {
                            id: r.id,
                            ts_ms: r.ts_ms,
                            last_ts_ms: r.last_ts_ms,
                            category: r.category,
                            severity: r.severity,
                            source: r.source,
                            count: r.count,
                            summary: r.summary,
                            payload_json: r.payload_json,
                            acked_at_ms: r.acked_at_ms,
                            acked_by: r.acked_by,
                        })
                        .collect();
                    conn.handle.send_frame(&ServerFrame::AdminEventsListResult {
                        request_id: Some(rid.to_string()),
                        events,
                        total: stats.total,
                        unacked_total: stats.unacked_total,
                        unacked_alert_count: stats.unacked_alert_count,
                    });
                }
                _ => {
                    server.send_error(
                        &conn.handle,
                        false,
                        Some(rid),
                        ErrorCode::InternalError,
                        Some("读取系统事件失败"),
                    );
                }
            }
        }
        ClientFrame::AdminEventsAck { event_id, ack_all, category } => {
            let Some(rid) = require_admin_message(server, conn, session, req_id) else {
                return Ok(());
            };
            let Some(ref bus) = server.event_bus else {
                conn.handle.send_frame(&ServerFrame::AdminEventsAckResult {
                    request_id: Some(rid.to_string()),
                    acked_count: 0,
                    unacked_total: 0,
                    unacked_alert_count: 0,
                });
                return Ok(());
            };
            let parsed_category = match category.as_deref().map(str::trim) {
                None | Some("") | Some("all") => None,
                Some(raw) => match EventCategory::parse(raw) {
                    Some(c) => Some(c),
                    None => {
                        server.send_error(
                            &conn.handle,
                            false,
                            Some(rid),
                            ErrorCode::InvalidFieldValue,
                            Some("不支持的事件类别"),
                        );
                        return Ok(());
                    }
                },
            };
            let do_all = ack_all.unwrap_or(false);
            if !do_all && event_id.is_none() {
                server.send_error(
                    &conn.handle,
                    false,
                    Some(rid),
                    ErrorCode::InvalidFieldValue,
                    Some("请提供 event_id 或 ack_all=true"),
                );
                return Ok(());
            }
            let actor = session.account.username.clone();
            let bus_c = Arc::clone(bus);
            let res = tokio::task::spawn_blocking(move || {
                let acked = if do_all {
                    bus_c.ack_all(parsed_category, &actor)?
                } else if let Some(id) = event_id {
                    usize::from(bus_c.ack_by_id(id, &actor)?)
                } else {
                    0
                };
                let stats = bus_c.stats(None)?;
                Ok::<_, an0_storage::EventStoreError>((acked, stats))
            })
            .await;
            match res {
                Ok(Ok((acked_count, stats))) => {
                    conn.handle.send_frame(&ServerFrame::AdminEventsAckResult {
                        request_id: Some(rid.to_string()),
                        acked_count,
                        unacked_total: stats.unacked_total,
                        unacked_alert_count: stats.unacked_alert_count,
                    });
                }
                _ => {
                    server.send_error(
                        &conn.handle,
                        false,
                        Some(rid),
                        ErrorCode::InternalError,
                        Some("确认系统事件失败"),
                    );
                }
            }
        }
        _ => {}
    }

    Ok(())
}
