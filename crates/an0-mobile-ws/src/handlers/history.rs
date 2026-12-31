use std::sync::Arc;
use std::time::Duration;

use an0_protocol::{
    ErrorCode, HistoryImageRef, HistorySearchItem, HistoryUsage, MAX_MOBILE_HISTORY_PAGE_CHARS,
    MAX_MOBILE_IMAGES_PER_REQUEST, MAX_MOBILE_SYNC_RANGE_CHARS, MOBILE_HISTORY_MEDIA_CHUNK_BYTES,
    MOBILE_HISTORY_SYNC_BUCKET_SIZE, MOBILE_CHUNK_YIELD_BYTES, MobileHistoryItem, ServerFrame,
    compute_history_sync_buckets, compute_owner_key, estimate_history_item_budget_chars,
    mobile_history_source_code, sanitize_process_steps,
};
use an0_storage::{CreatedAtOffset, HistoryTurnRow, MediaStoreError, mobile_memory_user_id};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use chrono::{DateTime, NaiveDateTime, TimeZone};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use uuid::Uuid;

use crate::state::{ConnHandle, ConnSession, ConnState, ServerInner};

const DEFAULT_HISTORY_LIMIT: usize = 30;
const MAX_HISTORY_LIMIT: usize = 50;
const DEFAULT_HISTORY_SEARCH_LIMIT: usize = 20;
const MAX_HISTORY_SEARCH_QUERY_CHARS: usize = 200;
const MAX_HISTORY_SEARCH_SNIPPET_CHARS: usize = 180;
const MAX_HISTORY_SEARCH_SCAN_ROWS: usize = 5000;
const DEFAULT_HISTORY_AROUND_SIDE: usize = 15;
const MAX_HISTORY_AROUND_SIDE: usize = 25;
const MAX_SYNC_RANGE_SPAN: i64 = 1000;
const DEFAULT_SYNC_RANGE_LIMIT: usize = 100;
const MAX_SYNC_RANGE_LIMIT: usize = 200;
const MAX_MOBILE_HISTORY_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_MOBILE_FRAME_LIMIT_BYTES: usize = 1024 * 1024 * 1024;

static LEADING_SOURCE_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\[(?:来自[^\]]{1,40}|(?:19|20)\d{2}-\d{2}-\d{2}[^\]]{0,32})\]\s*)+")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static QQ_OFFICIAL_ATTACH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[(?:图片|语音|视频|文件|attachment)\s*:[^\]]*\]")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static IMAGE_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|\n)\[本轮附带 \d+ 张图片(?:；[^\]\n]*)?\]$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static MEDIA_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

pub fn strip_leading_history_source_marker(text: &str) -> String {
    LEADING_SOURCE_MARKER_RE.replace(text, "").into_owned()
}

fn extract_turn_text(parts: &Value) -> String {
    let Some(arr) = parts.as_array() else {
        return String::new();
    };
    arr.iter()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_fast_chat_trigger_text(raw: &str) -> String {
    let marker = "\n触发消息：";
    let Some(idx) = raw.find(marker) else {
        return raw.to_string();
    };
    let mut body = &raw[idx + marker.len()..];
    for stop in [
        "\n触发消息图片内容摘要：",
        "\n群聊中其他人的发言保存在群级流水",
        "\n当时最近群聊上下文：",
    ] {
        if let Some(pos) = body.find(stop) {
            body = &body[..pos];
        }
    }
    body.trim().to_string()
}

fn parse_history_timestamp_ms(meta: &Value, created_at: &str, offset: CreatedAtOffset) -> Option<i64> {
    if let Some(ms) = meta.get("created_at_ms").and_then(Value::as_i64)
        && ms >= 946_684_800_000
    {
        return Some(ms);
    }
    let trimmed = created_at.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        let ms = dt.timestamp_millis();
        return (ms >= 946_684_800_000).then_some(ms);
    }
    let normalized = trimmed.replace(' ', "T");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&format!("{normalized}{}", offset.as_str())) {
        let ms = dt.timestamp_millis();
        return (ms >= 946_684_800_000).then_some(ms);
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        let ms = match offset {
            CreatedAtOffset::Utc => chrono::Utc.from_utc_datetime(&naive).timestamp_millis(),
            CreatedAtOffset::Plus08 => chrono::FixedOffset::east_opt(8 * 3600)
                .and_then(|tz| tz.from_local_datetime(&naive).single())
                .map_or(0, |dt| dt.timestamp_millis()),
        };
        return (ms >= 946_684_800_000).then_some(ms);
    }
    None
}

fn sanitize_history_images(raw: Option<&Value>) -> Vec<HistoryImageRef> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in arr.iter().take(MAX_MOBILE_IMAGES_PER_REQUEST) {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let mime = entry
            .get("mime_type")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let size = entry.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
        if !MEDIA_ID_RE.is_match(&id)
            || !matches!(mime.as_str(), "image/jpeg" | "image/png" | "image/webp" | "image/gif")
            || size == 0
        {
            continue;
        }
        let caption = entry
            .get("caption")
            .and_then(Value::as_str)
            .map(|s| s.trim().chars().take(240).collect::<String>())
            .filter(|s| !s.is_empty());
        out.push(HistoryImageRef {
            id,
            mime_type: mime,
            size_bytes: size,
            caption,
        });
    }
    out
}

pub fn format_mobile_history_row(
    row: &HistoryTurnRow,
    max_chars: usize,
    offset: CreatedAtOffset,
) -> Option<MobileHistoryItem> {
    if row.id <= 0 {
        return None;
    }
    let is_assistant = row.role == "model";
    let meta = &row.meta;
    let images = sanitize_history_images(meta.get("images"));
    let mut text = strip_leading_history_source_marker(&extract_turn_text(&row.parts));
    if !is_assistant && text.starts_with("【畅聊模式记录】") {
        let extracted = extract_fast_chat_trigger_text(&text);
        text = if extracted.is_empty() { "（群聊消息）".to_string() } else { extracted };
    }
    let raw_before_strip = text.trim().to_string();
    text = QQ_OFFICIAL_ATTACH_RE.replace_all(&raw_before_strip, "").trim().to_string();

    let image_only = meta.get("image_only").and_then(Value::as_bool) == Some(true);
    if !is_assistant && !images.is_empty() {
        text = IMAGE_SUFFIX_RE.replace(&text, "").trim().to_string();
        if image_only
            && matches!(
                text.as_str(),
                "[图片]" | "【用户发送了图片】" | "请观察我附带的图片，并根据图片内容回答。"
            )
        {
            text.clear();
        }
    }
    if is_assistant && !images.is_empty() && image_only && text == "[仅绘图结果]" {
        text.clear();
    }
    if text.is_empty() && images.is_empty() && !raw_before_strip.is_empty() && raw_before_strip != text {
        text = "[图片]".to_string();
    }
    if text.is_empty() && images.is_empty() {
        return None;
    }
    if text.chars().count() > max_chars {
        let prefix: String = text.chars().take(max_chars).collect();
        text = format!("{prefix}\n\n（历史消息过长，已截断）");
    }

    let source = mobile_history_source_code(
        meta.get("source").and_then(Value::as_str).unwrap_or(""),
        meta.get("scope").and_then(Value::as_str).unwrap_or(""),
        meta.get("group_id").and_then(Value::as_str).unwrap_or(""),
    );
    let draw_only = meta.get("draw_only").and_then(Value::as_bool) == Some(true);
    let model_id = if is_assistant {
        meta.get("model_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 160)
            .map(ToString::to_string)
    } else {
        None
    };
    let elapsed_ms = if is_assistant {
        meta.get("elapsed_ms").and_then(Value::as_u64)
    } else {
        None
    };
    let input_tokens = if is_assistant {
        meta.get("input_tokens").and_then(Value::as_u64)
    } else {
        None
    };
    let output_tokens = if is_assistant {
        meta.get("output_tokens").and_then(Value::as_u64)
    } else {
        None
    };
    let usage_incomplete = is_assistant && meta.get("usage_incomplete").and_then(Value::as_bool) == Some(true);
    let usage = if input_tokens.is_some() || output_tokens.is_some() || usage_incomplete {
        Some(HistoryUsage {
            input_tokens,
            output_tokens,
            incomplete: usage_incomplete,
            model_calls: None,
            missing_model_calls: None,
        })
    } else {
        None
    };
    let created_at_ms = parse_history_timestamp_ms(meta, &row.created_at, offset);
    let process_steps = if is_assistant {
        meta.get("process_steps")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .map(sanitize_process_steps)
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    Some(MobileHistoryItem {
        id: row.id,
        role: if is_assistant { "assistant" } else { "user" }.to_string(),
        text,
        format: if is_assistant { "markdown" } else { "plain" }.to_string(),
        date: row.date_str.chars().take(16).collect(),
        created_at: row.created_at.chars().take(32).collect(),
        created_at_ms,
        source: source.to_string(),
        draw_only,
        images,
        process_steps,
        model_id,
        elapsed_ms,
        usage,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_history(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    before_id: Option<u64>,
    after_id: Option<u64>,
    limit: Option<u64>,
    scope: Option<&str>,
) {
    if !server.rate_limiter.allow("history-account", &session.account.id, 60, 60_000) {
        server.send_error(&conn.handle, true, req_id, ErrorCode::RateLimited, None);
        return;
    }
    if (before_id.is_some() && after_id.is_some())
        || before_id == Some(0)
        || after_id == Some(0)
    {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let eff_limit = limit.map_or(DEFAULT_HISTORY_LIMIT, |n| n as usize);
    if eff_limit == 0 || eff_limit > MAX_HISTORY_LIMIT {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let eff_scope = scope.unwrap_or("mobile");
    if !matches!(eff_scope, "mobile" | "all") {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }

    let owner = mobile_memory_user_id(&session.account);
    let mobile_only = eff_scope == "mobile";
    let fetch_limit = eff_limit + 1;
    let rows = match server
        .db
        .get_mobile_history_rows(
            &owner,
            mobile_only,
            before_id.map(|v| v as i64),
            after_id.map(|v| v as i64),
            fetch_limit,
        )
        .await
    {
        Ok(r) => r,
        Err(_) => {
            server.send_error(&conn.handle, true, req_id, ErrorCode::HistoryUnavailable, None);
            return;
        }
    };
    if !conn.handle.is_open() {
        return;
    }

    let db_has_more = rows.len() > eff_limit;
    let slice = if after_id.is_some() {
        &rows[..rows.len().min(eff_limit)]
    } else if db_has_more {
        &rows[rows.len() - eff_limit..]
    } else {
        &rows[..]
    };

    let offset = server.db.created_at_offset();
    let max_out = server.ws_config().max_output_chars;
    let formatted: Vec<MobileHistoryItem> = slice
        .iter()
        .filter_map(|r| format_mobile_history_row(r, max_out, offset))
        .collect();

    if after_id.is_some() {
        let mut bounded = Vec::new();
        let mut total_chars = 0usize;
        let mut trimmed = false;
        for item in formatted {
            let cost = estimate_history_item_budget_chars(&item);
            if !bounded.is_empty() && total_chars + cost > MAX_MOBILE_HISTORY_PAGE_CHARS {
                trimmed = true;
                break;
            }
            total_chars += cost;
            bounded.push(item);
        }
        let has_more = db_has_more || trimmed;
        let next_after_id = if has_more { bounded.last().map(|i| i.id) } else { None };
        conn.handle.send_frame(&ServerFrame::ChatHistory {
            request_id: req_id.map(ToString::to_string),
            items: bounded,
            has_more,
            next_before_id: None,
            next_after_id,
            direction: Some("after".to_string()),
            scope: eff_scope.to_string(),
        });
        return;
    }

    let mut bounded_desc = Vec::new();
    let mut total_chars = 0usize;
    let mut trimmed = false;
    for item in formatted.into_iter().rev() {
        let cost = estimate_history_item_budget_chars(&item);
        if !bounded_desc.is_empty() && total_chars + cost > MAX_MOBILE_HISTORY_PAGE_CHARS {
            trimmed = true;
            break;
        }
        total_chars += cost;
        bounded_desc.push(item);
    }
    bounded_desc.reverse();
    let has_more = db_has_more || trimmed;
    let next_before_id = if has_more { bounded_desc.first().map(|i| i.id) } else { None };
    conn.handle.send_frame(&ServerFrame::ChatHistory {
        request_id: req_id.map(ToString::to_string),
        items: bounded_desc,
        has_more,
        next_before_id,
        next_after_id: None,
        direction: None,
        scope: eff_scope.to_string(),
    });
}

fn build_snippet_around(source: &str, tokens: &[String], max_chars: usize) -> String {
    let compact: String = source.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = compact.chars().collect();
    if chars.len() <= max_chars {
        return compact;
    }
    let lower = compact.to_lowercase();
    let match_char_idx = tokens
        .iter()
        .filter(|t| !t.is_empty())
        .filter_map(|t| lower.find(t.as_str()).map(|byte_idx| lower[..byte_idx].chars().count()))
        .min();

    let mut start = match_char_idx
        .map(|idx| idx.saturating_sub(max_chars / 4))
        .unwrap_or(0);
    let end = (start + max_chars).min(chars.len());
    if end == chars.len() {
        start = end.saturating_sub(max_chars);
    }
    let excerpt: String = chars[start..end].iter().collect();
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        excerpt.trim(),
        if end < chars.len() { "…" } else { "" }
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_history_search(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    query: &str,
    role: Option<&str>,
    scope: Option<&str>,
    before_id: Option<u64>,
    limit: Option<u64>,
) {
    if !server.rate_limiter.allow("history-search-account", &session.account.id, 60, 60_000) {
        server.send_error(&conn.handle, true, req_id, ErrorCode::RateLimited, None);
        return;
    }
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_HISTORY_SEARCH_QUERY_CHARS {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let tokens: Vec<String> = trimmed
        .to_lowercase()
        .split_whitespace()
        .take(6)
        .map(ToString::to_string)
        .collect();
    if tokens.is_empty() {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let eff_role = role.unwrap_or("all");
    if !matches!(eff_role, "all" | "user" | "assistant") {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let eff_scope = scope.unwrap_or("mobile");
    if !matches!(eff_scope, "mobile" | "all") {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    if before_id == Some(0) {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let eff_limit = limit.map_or(DEFAULT_HISTORY_SEARCH_LIMIT, |n| n as usize);
    if eff_limit == 0 || eff_limit > MAX_HISTORY_LIMIT {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }

    let owner = mobile_memory_user_id(&session.account);
    let mobile_only = eff_scope == "mobile";
    let db_role = match eff_role {
        "user" => Some("user"),
        "assistant" => Some("model"),
        _ => None,
    };
    let offset = server.db.created_at_offset();
    let max_out = server.ws_config().max_output_chars;

    let mut cursor = before_id.map(|v| v as i64);
    let mut scanned = 0usize;
    let mut matches: Vec<HistorySearchItem> = Vec::new();
    let mut has_more = false;
    let mut scanned_limit_reached = false;

    while scanned < MAX_HISTORY_SEARCH_SCAN_ROWS {
        let batch_size = (MAX_HISTORY_SEARCH_SCAN_ROWS - scanned).min(250);
        let Ok(rows) = server
            .db
            .get_mobile_history_search_batch(&owner, mobile_only, db_role, cursor, batch_size)
            .await
        else {
            server.send_error(&conn.handle, true, req_id, ErrorCode::HistoryUnavailable, None);
            return;
        };
        if rows.is_empty() {
            break;
        }
        scanned += rows.len();
        cursor = rows.last().map(|r| r.id);

        for row in rows {
            let Some(fmt) = format_mobile_history_row(&row, max_out, offset) else {
                continue;
            };
            let captions = fmt
                .images
                .iter()
                .filter_map(|i| i.caption.as_deref())
                .collect::<Vec<_>>()
                .join("\n");
            let hay = format!("{}\n{captions}", fmt.text).to_lowercase();
            if !tokens.iter().all(|t| hay.contains(t.as_str())) {
                continue;
            }
            if matches.len() >= eff_limit {
                has_more = true;
                break;
            }
            let snippet = if !fmt.text.is_empty()
                && tokens.iter().any(|t| fmt.text.to_lowercase().contains(t.as_str()))
            {
                build_snippet_around(&fmt.text, &tokens, MAX_HISTORY_SEARCH_SNIPPET_CHARS)
            } else if !captions.is_empty() {
                format!(
                    "[图片] {}",
                    build_snippet_around(&captions, &tokens, MAX_HISTORY_SEARCH_SNIPPET_CHARS - 5)
                )
            } else if !fmt.text.is_empty() {
                build_snippet_around(&fmt.text, &tokens, MAX_HISTORY_SEARCH_SNIPPET_CHARS)
            } else {
                format!("[图片 ×{}]", fmt.images.len())
            };
            matches.push(HistorySearchItem {
                id: fmt.id,
                role: fmt.role,
                snippet,
                date: fmt.date,
                created_at: fmt.created_at,
                created_at_ms: fmt.created_at_ms,
                source: fmt.source,
                draw_only: fmt.draw_only.then_some(true),
                image_count: (!fmt.images.is_empty()).then_some(fmt.images.len()),
                model_id: fmt.model_id,
            });
        }
        if has_more {
            break;
        }
        if scanned >= MAX_HISTORY_SEARCH_SCAN_ROWS {
            scanned_limit_reached = true;
            break;
        }
    }

    if !conn.handle.is_open() {
        return;
    }
    let next_before_id = if has_more { matches.last().map(|i| i.id) } else { None };
    conn.handle.send_frame(&ServerFrame::ChatHistorySearch {
        request_id: req_id.map(ToString::to_string),
        query: trimmed.to_string(),
        role: eff_role.to_string(),
        scope: eff_scope.to_string(),
        items: matches,
        has_more,
        next_before_id,
        scanned_limit_reached,
    });
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_history_around(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    target_id: u64,
    scope: Option<&str>,
    before: Option<u64>,
    after: Option<u64>,
) {
    if !server.rate_limiter.allow("history-account", &session.account.id, 60, 60_000) {
        server.send_error(&conn.handle, true, req_id, ErrorCode::RateLimited, None);
        return;
    }
    if target_id == 0 {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let eff_scope = scope.unwrap_or("mobile");
    if !matches!(eff_scope, "mobile" | "all") {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let before_count = before.map_or(DEFAULT_HISTORY_AROUND_SIDE, |v| v as usize);
    let after_count = after.map_or(DEFAULT_HISTORY_AROUND_SIDE, |v| v as usize);
    if before_count > MAX_HISTORY_AROUND_SIDE || after_count > MAX_HISTORY_AROUND_SIDE {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }

    let owner = mobile_memory_user_id(&session.account);
    let Ok((found, rows, db_has_older, db_has_newer)) = server
        .db
        .get_mobile_history_around(
            &owner,
            eff_scope == "mobile",
            target_id as i64,
            before_count,
            after_count,
        )
        .await
    else {
        server.send_error(&conn.handle, true, req_id, ErrorCode::HistoryUnavailable, None);
        return;
    };
    if !conn.handle.is_open() {
        return;
    }

    let offset = server.db.created_at_offset();
    let max_out = server.ws_config().max_output_chars;
    let formatted: Vec<MobileHistoryItem> = rows
        .iter()
        .filter_map(|r| format_mobile_history_row(r, max_out, offset))
        .collect();
    let target_idx = formatted.iter().position(|i| i.id == target_id as i64);
    if !found || target_idx.is_none() {
        conn.handle.send_frame(&ServerFrame::ChatHistoryAround {
            request_id: req_id.map(ToString::to_string),
            target_id: target_id as i64,
            found: false,
            items: Vec::new(),
            has_older: false,
            has_newer: false,
            next_before_id: None,
            next_after_id: None,
            scope: eff_scope.to_string(),
        });
        return;
    }

    let tidx = target_idx.unwrap_or(0);
    let mut left = tidx;
    let mut right = tidx;
    let mut total_chars = estimate_history_item_budget_chars(&formatted[tidx]);
    let mut left_blocked = false;
    let mut right_blocked = false;
    while (left > 0 && !left_blocked) || (right + 1 < formatted.len() && !right_blocked) {
        if left > 0 && !left_blocked {
            let c = estimate_history_item_budget_chars(&formatted[left - 1]);
            if total_chars + c <= MAX_MOBILE_HISTORY_PAGE_CHARS {
                left -= 1;
                total_chars += c;
            } else {
                left_blocked = true;
            }
        }
        if right + 1 < formatted.len() && !right_blocked {
            let c = estimate_history_item_budget_chars(&formatted[right + 1]);
            if total_chars + c <= MAX_MOBILE_HISTORY_PAGE_CHARS {
                right += 1;
                total_chars += c;
            } else {
                right_blocked = true;
            }
        }
    }

    let items = formatted[left..=right].to_vec();
    let has_older = db_has_older || left > 0;
    let has_newer = db_has_newer || right + 1 < formatted.len();
    let next_before_id = if has_older { items.first().map(|i| i.id) } else { None };
    let next_after_id = if has_newer { items.last().map(|i| i.id) } else { None };

    conn.handle.send_frame(&ServerFrame::ChatHistoryAround {
        request_id: req_id.map(ToString::to_string),
        target_id: target_id as i64,
        found: true,
        items,
        has_older,
        has_newer,
        next_before_id,
        next_after_id,
        scope: eff_scope.to_string(),
    });
}

pub async fn handle_history_sync_manifest(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    scope: Option<&str>,
) {
    if !server
        .rate_limiter
        .allow("history-sync-manifest-account", &session.account.id, 30, 60_000)
    {
        server.send_error(&conn.handle, true, req_id, ErrorCode::RateLimited, None);
        return;
    }
    let eff_scope = scope.unwrap_or("all");
    if !matches!(eff_scope, "all" | "mobile") {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }

    let owner = mobile_memory_user_id(&session.account);
    let owner_key = compute_owner_key(&owner);
    let offset = server.db.created_at_offset();
    let max_out = server.ws_config().max_output_chars;

    let mut all_items = Vec::new();
    let mut after_id = 0i64;
    loop {
        let Ok(batch) = server
            .db
            .get_mobile_history_batch(&owner, eff_scope == "mobile", after_id, 500)
            .await
        else {
            server.send_error(&conn.handle, true, req_id, ErrorCode::HistoryUnavailable, None);
            return;
        };
        if batch.is_empty() {
            break;
        }
        after_id = batch.last().map_or(after_id, |r| r.id);
        for row in &batch {
            if let Some(fmt) = format_mobile_history_row(row, max_out, offset) {
                all_items.push(fmt);
            }
        }
        if batch.len() < 500 {
            break;
        }
    }
    if !conn.handle.is_open() {
        return;
    }

    let total_count = all_items.len();
    let mobile_count = all_items.iter().filter(|i| i.source == "mobile").count();
    let qq_count = total_count.saturating_sub(mobile_count);
    let min_id = all_items.first().map(|i| i.id);
    let max_id = all_items.last().map(|i| i.id);
    let buckets = compute_history_sync_buckets(&all_items);

    conn.handle.send_frame(&ServerFrame::ChatHistorySyncManifest {
        request_id: req_id.map(ToString::to_string),
        scope: eff_scope.to_string(),
        owner_key,
        bucket_size: MOBILE_HISTORY_SYNC_BUCKET_SIZE,
        total_count,
        mobile_count,
        qq_count,
        min_id,
        max_id,
        buckets,
    });
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_history_sync_range(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    start_id: u64,
    end_id: u64,
    after_id: Option<u64>,
    limit: Option<u64>,
    scope: Option<&str>,
) {
    if !server
        .rate_limiter
        .allow("history-sync-range-account", &session.account.id, 180, 60_000)
    {
        server.send_error(&conn.handle, true, req_id, ErrorCode::RateLimited, None);
        return;
    }
    let s_id = start_id as i64;
    let e_id = end_id as i64;
    if s_id < 1 || e_id < s_id || (e_id - s_id) > MAX_SYNC_RANGE_SPAN || after_id == Some(0) {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let eff_limit = limit.map_or(DEFAULT_SYNC_RANGE_LIMIT, |v| v as usize);
    if eff_limit == 0 || eff_limit > MAX_SYNC_RANGE_LIMIT {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }
    let eff_scope = scope.unwrap_or("all");
    if !matches!(eff_scope, "all" | "mobile") {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidChatOptions, None);
        return;
    }

    let owner = mobile_memory_user_id(&session.account);
    let Ok(rows) = server
        .db
        .get_mobile_history_sync_range(
            &owner,
            eff_scope == "mobile",
            s_id,
            e_id,
            after_id.map(|v| v as i64),
            eff_limit + 1,
        )
        .await
    else {
        server.send_error(&conn.handle, true, req_id, ErrorCode::HistoryUnavailable, None);
        return;
    };
    if !conn.handle.is_open() {
        return;
    }

    let db_has_more = rows.len() > eff_limit;
    let offset = server.db.created_at_offset();
    let max_out = server.ws_config().max_output_chars;
    let formatted: Vec<MobileHistoryItem> = rows
        .iter()
        .take(eff_limit)
        .filter_map(|r| format_mobile_history_row(r, max_out, offset))
        .collect();

    let mut bounded = Vec::new();
    let mut total_chars = 0usize;
    let mut trimmed = false;
    for item in formatted {
        let cost = estimate_history_item_budget_chars(&item);
        if !bounded.is_empty() && total_chars + cost > MAX_MOBILE_SYNC_RANGE_CHARS {
            trimmed = true;
            break;
        }
        total_chars += cost;
        bounded.push(item);
    }
    let has_more = db_has_more || trimmed;
    let next_after_id = if has_more { bounded.last().map(|i| i.id) } else { None };

    conn.handle.send_frame(&ServerFrame::ChatHistorySyncRange {
        request_id: req_id.map(ToString::to_string),
        scope: eff_scope.to_string(),
        start_id: s_id,
        end_id: e_id,
        items: bounded,
        has_more,
        next_after_id,
    });
}

async fn send_media_chunks(
    handle: &ConnHandle,
    req_id: Option<&str>,
    media_id: &str,
    mime_type: &str,
    bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<(), ()> {
    let total = bytes.len() as u64;
    if !handle.send_frame(&ServerFrame::ChatMediaStart {
        request_id: req_id.map(ToString::to_string),
        media_id: media_id.to_string(),
        mime_type: mime_type.to_string(),
        size_bytes: total,
    }) {
        return Err(());
    }
    let mut offset = 0usize;
    while offset < bytes.len() {
        if cancel.is_cancelled() || !handle.is_open() {
            return Err(());
        }
        while handle.is_open() && handle.queued_bytes() > MOBILE_CHUNK_YIELD_BYTES {
            tokio::select! {
                _ = cancel.cancelled() => return Err(()),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
        let end = (offset + MOBILE_HISTORY_MEDIA_CHUNK_BYTES).min(bytes.len());
        let data = BASE64_STD.encode(&bytes[offset..end]);
        if !handle.send_frame(&ServerFrame::ChatMediaChunk {
            request_id: req_id.map(ToString::to_string),
            media_id: media_id.to_string(),
            offset: offset as u64,
            data,
        }) {
            return Err(());
        }
        offset = end;
    }
    if cancel.is_cancelled() {
        return Err(());
    }
    if !handle.send_frame(&ServerFrame::ChatMediaEnd {
        request_id: req_id.map(ToString::to_string),
        media_id: media_id.to_string(),
        size_bytes: total,
    }) {
        return Err(());
    }
    Ok(())
}

pub async fn handle_media_get(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    media_id: &str,
) {
    if !server.rate_limiter.allow("media-account", &session.account.id, 120, 60_000) {
        server.send_error(&conn.handle, true, req_id, ErrorCode::RateLimited, None);
        return;
    }
    let normalized = media_id.trim().to_ascii_lowercase();
    if !MEDIA_ID_RE.is_match(&normalized) {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidMediaId, None);
        return;
    }
    if conn
        .active_media_transfers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len()
        >= 2
    {
        server.send_error(&conn.handle, true, req_id, ErrorCode::MediaBusy, None);
        return;
    }

    let owner = mobile_memory_user_id(&session.account);
    let max_bytes = MAX_MOBILE_FRAME_LIMIT_BYTES.min(
        MAX_MOBILE_HISTORY_IMAGE_BYTES
            .max(an0_protocol::MAX_MOBILE_OUTPUT_IMAGE_BYTES)
            .max(server.ws_config().max_message_bytes),
    );
    let media_store = Arc::clone(&server.media_store);
    let nid = normalized.clone();
    let loaded = tokio::task::spawn_blocking(move || media_store.read_image(&owner, &nid, max_bytes as u64))
        .await;
    if !conn.handle.is_open() {
        return;
    }
    let media = match loaded {
        Ok(Ok(m)) => m,
        Ok(Err(MediaStoreError::MediaNotFound)) => {
            server.send_error(&conn.handle, true, req_id, ErrorCode::MediaNotFound, None);
            return;
        }
        Ok(Err(MediaStoreError::MediaTooLarge)) => {
            server.send_error(&conn.handle, true, req_id, ErrorCode::MediaTooLarge, None);
            return;
        }
        Ok(Err(MediaStoreError::InvalidMediaId)) => {
            server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidMediaId, None);
            return;
        }
        _ => {
            server.send_error(&conn.handle, true, req_id, ErrorCode::MediaReadFailed, None);
            return;
        }
    };

    let transfer_key = req_id
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{normalized}-{}", Uuid::new_v4()));
    let cancel = CancellationToken::new();
    conn.active_media_transfers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(transfer_key.clone(), cancel.clone());

    let srv = Arc::clone(server);
    let cn = Arc::clone(conn);
    let rid = req_id.map(ToString::to_string);
    tokio::spawn(async move {
        let res = send_media_chunks(
            &cn.handle,
            rid.as_deref(),
            &normalized,
            &media.mime_type,
            &media.bytes,
            &cancel,
        )
        .await;
        if res.is_err() && !cancel.is_cancelled() && cn.handle.is_open() {
            warn!(media_id = %normalized, "failed to stream mobile history media");
            srv.send_error(&cn.handle, true, rid.as_deref(), ErrorCode::MediaTransferFailed, None);
        }
        cn.active_media_transfers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&transfer_key);
    });
}
