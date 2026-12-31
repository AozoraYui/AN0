use std::sync::LazyLock;

use an0_storage::{
    CheckpointRow, GroupMessageRow, HistoryTurnRow, SummaryCacheRow, UserProfileRow,
    beijing_today_str,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

pub const VECTOR_DOC_MAX_CHARS: usize = 4000;
pub const VECTOR_TEXT_CHUNK_CHARS: usize = 1600;
pub const VECTOR_TEXT_CHUNK_OVERLAP: usize = 180;

const LEGACY_GROUP_CONTEXT_START: &str = "当时最近群聊上下文：";
const LEGACY_GROUP_CONTEXT_END: &str = "注意：这是一段群聊公开上下文记录";

static QUOTED_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\n=== 引用[^\n]*的消息 ===\n[\s\S]*?\n={10,}\n?")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static SPACES_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[ \t]+").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static MULTI_NL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\n{3,}").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static ALL_WS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s+").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorSource {
    UserHistory,
    GroupMessage,
    MemoryCheckpoint,
    SummaryCache,
    UserProfile,
}

impl VectorSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserHistory => "user_history",
            Self::GroupMessage => "group_message",
            Self::MemoryCheckpoint => "memory_checkpoint",
            Self::SummaryCache => "summary_cache",
            Self::UserProfile => "user_profile",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "user_history" => Some(Self::UserHistory),
            "group_message" => Some(Self::GroupMessage),
            "memory_checkpoint" => Some(Self::MemoryCheckpoint),
            "summary_cache" => Some(Self::SummaryCache),
            "user_profile" => Some(Self::UserProfile),
            _ => None,
        }
    }

    pub const fn is_private_personal(self) -> bool {
        matches!(
            self,
            Self::UserHistory | Self::MemoryCheckpoint | Self::SummaryCache | Self::UserProfile
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorDocument {
    pub doc_id: String,
    pub doc_key: String,
    pub bucket_key: String,
    pub source: VectorSource,
    pub user_id: String,
    pub group_id: String,
    pub role: String,
    pub row_id: Option<i64>,
    pub date_str: String,
    pub created_at: String,
    pub chunk_index: usize,
    pub chunk_count: usize,
    pub metadata: Value,
    pub text: String,
}

pub fn sanitize_vector_text(raw: &str, trim: bool) -> String {
    let cleaned = raw.replace('\0', "");
    if trim {
        cleaned.trim().to_string()
    } else {
        cleaned
    }
}

pub fn sha1_hex(text: &str) -> String {
    let clean = sanitize_vector_text(text, false);
    let mut hasher = Sha1::new();
    hasher.update(clean.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn truncate_single_line(text: &str, max_chars: usize) -> String {
    let clean = sanitize_vector_text(text, false);
    let collapsed = ALL_WS_RE.replace_all(&clean, " ");
    let trimmed = collapsed.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(max_chars).collect();
    format!("{prefix}...")
}

pub fn normalize_vector_text(text: &str) -> String {
    let clean = sanitize_vector_text(text, false).replace("\r\n", "\n");
    let single_space = SPACES_RE.replace_all(&clean, " ");
    let collapsed_nl = MULTI_NL_RE.replace_all(&single_space, "\n\n");
    collapsed_nl.trim().to_string()
}

pub fn is_worth_indexing(text: &str) -> bool {
    let trimmed = sanitize_vector_text(text, true);
    trimmed.chars().count() >= 2 && trimmed != "[图片]"
}

pub fn build_doc_id(source: &str, source_id: &str, text: &str) -> String {
    let clean_source = sanitize_vector_text(source, true);
    let clean_id = sanitize_vector_text(source_id, true);
    let base = format!("{clean_source}:{clean_id}");
    if base.chars().count() <= 220 {
        base
    } else {
        let base_hash = sha1_hex(&base);
        let text_hash = sha1_hex(text);
        format!("{clean_source}:{base_hash}:{}", &text_hash[..10])
    }
}

pub fn split_text_chunks(text: &str, max_chars: usize, overlap: usize) -> Vec<String> {
    let normalized = normalize_vector_text(text);
    if normalized.is_empty() {
        return Vec::new();
    }
    if normalized.chars().count() <= max_chars {
        return vec![normalized];
    }

    let step = max_chars.saturating_sub(overlap).max(1);
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();

    let push_current = |cur: &mut String, out: &mut Vec<String>| {
        let t = cur.trim();
        if !t.is_empty() {
            out.push(t.to_string());
        }
        cur.clear();
    };

    for raw_para in normalized.split("\n\n") {
        let para = raw_para.trim();
        if para.is_empty() {
            continue;
        }
        let para_chars: Vec<char> = para.chars().collect();
        if para_chars.len() > max_chars {
            push_current(&mut current, &mut chunks);
            let mut start = 0usize;
            while start < para_chars.len() {
                let end = (start + max_chars).min(para_chars.len());
                let slice: String = para_chars[start..end].iter().collect();
                let trimmed = slice.trim();
                if !trimmed.is_empty() {
                    chunks.push(trimmed.to_string());
                }
                start += step;
            }
            continue;
        }

        let candidate = if current.is_empty() {
            para.to_string()
        } else {
            format!("{current}\n\n{para}")
        };
        if candidate.chars().count() > max_chars {
            push_current(&mut current, &mut chunks);
            current = para.to_string();
        } else {
            current = candidate;
        }
    }
    push_current(&mut current, &mut chunks);
    chunks
}

struct ChunkBuildParams<'a> {
    source: VectorSource,
    source_id: &'a str,
    bucket_key: &'a str,
    user_id: &'a str,
    group_id: &'a str,
    role: &'a str,
    row_id: Option<i64>,
    date_str: &'a str,
    created_at: &'a str,
    body: &'a str,
    extra_meta: Value,
    header_lines: Vec<String>,
}

fn build_chunked_docs(params: ChunkBuildParams<'_>) -> Vec<VectorDocument> {
    let chunks = split_text_chunks(params.body, VECTOR_TEXT_CHUNK_CHARS, VECTOR_TEXT_CHUNK_OVERLAP);
    if chunks.is_empty() {
        return Vec::new();
    }
    let source_str = params.source.as_str();
    let doc_key = format!("{source_str}:{}", params.source_id);
    let total = chunks.len();

    chunks
        .into_iter()
        .enumerate()
        .map(|(idx, chunk)| {
            let id_source = format!("{}:chunk:{idx}", params.source_id);
            let mut lines: Vec<String> = params
                .header_lines
                .iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect();
            if total > 1 {
                lines.push(format!("片段: {}/{total}", idx + 1));
            }
            lines.push(chunk);
            let text = lines.join("\n");
            let doc_id = build_doc_id(source_str, &id_source, &text);

            let mut meta_obj = params
                .extra_meta
                .as_object()
                .cloned()
                .unwrap_or_default();
            meta_obj.insert("source".into(), json!(source_str));
            meta_obj.insert("source_id".into(), json!(params.source_id));
            meta_obj.insert("doc_key".into(), json!(doc_key));
            meta_obj.insert("chunk_index".into(), json!(idx));
            meta_obj.insert("chunk_count".into(), json!(total));
            meta_obj.insert("user_id".into(), json!(params.user_id));
            meta_obj.insert("group_id".into(), json!(params.group_id));
            meta_obj.insert("date_str".into(), json!(params.date_str));
            meta_obj.insert("created_at".into(), json!(params.created_at));

            VectorDocument {
                doc_id,
                doc_key: doc_key.clone(),
                bucket_key: params.bucket_key.to_string(),
                source: params.source,
                user_id: params.user_id.to_string(),
                group_id: params.group_id.to_string(),
                role: params.role.to_string(),
                row_id: params.row_id,
                date_str: params.date_str.to_string(),
                created_at: params.created_at.to_string(),
                chunk_index: idx,
                chunk_count: total,
                metadata: Value::Object(meta_obj),
                text,
            }
        })
        .collect()
}

fn normalize_created_at(value: &str, fallback_date: &str) -> String {
    let trimmed = sanitize_vector_text(value, true);
    if !trimmed.is_empty() {
        return trimmed;
    }
    let fb = sanitize_vector_text(fallback_date, true);
    if !fb.is_empty() {
        return format!("{fb} 12:00:00");
    }
    String::new()
}

fn strip_legacy_group_context(raw: &str) -> String {
    let without_quote = QUOTED_BLOCK_RE.replace_all(raw, "\n");
    let trimmed = without_quote.trim();
    if !trimmed.contains("【畅聊模式记录】") {
        return trimmed.to_string();
    }
    let Some(start) = trimmed.find(LEGACY_GROUP_CONTEXT_START) else {
        return trimmed.to_string();
    };
    let tail = &trimmed[start..];
    let end = tail
        .find(LEGACY_GROUP_CONTEXT_END)
        .map_or(trimmed.len(), |off| start + off);
    format!("{}{}", &trimmed[..start], &trimmed[end..]).trim().to_string()
}

fn extract_turn_text(parts: &Value) -> String {
    let Some(arr) = parts.as_array() else {
        return String::new();
    };
    let joined = arr
        .iter()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    strip_legacy_group_context(joined.trim())
}

fn is_numeric_qq(s: &str) -> bool {
    (5..=12).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_hex32_openid(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn turn_channel_label(meta: &Value) -> &'static str {
    let source = meta.get("source").and_then(Value::as_str).unwrap_or("");
    let scope = meta.get("scope").and_then(Value::as_str).unwrap_or("");
    match source {
        "mobile_chat" => "移动客户端",
        "qq_official_bot" => {
            if scope == "group" {
                "QQ 官方机器人群聊"
            } else {
                "QQ 官方机器人私聊"
            }
        }
        "direct" | "direct_chat" | "fast_chat" => {
            if scope == "group" {
                "QQ 群聊"
            } else {
                "QQ 私聊"
            }
        }
        _ => "",
    }
}

fn turn_speaker_label(role: &str, meta: &Value, ai_name: &str, default_user_id: &str) -> String {
    let speaker_uid = meta
        .get("speaker_user_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let speaker_name = meta
        .get("speaker_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let is_bot = meta
        .get("speaker_is_bot")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let has_meta = !speaker_uid.is_empty() || !speaker_name.is_empty() || is_bot;
    if has_meta {
        if is_bot {
            return if !ai_name.trim().is_empty() {
                ai_name.trim().to_string()
            } else if !speaker_name.is_empty() {
                speaker_name.to_string()
            } else {
                "AI".to_string()
            };
        }
        let disp = if !speaker_name.is_empty() {
            speaker_name.to_string()
        } else if !speaker_uid.is_empty() {
            format!("用户{speaker_uid}")
        } else {
            "未知用户".to_string()
        };
        let suffix = if is_numeric_qq(speaker_uid) {
            format!("(QQ {speaker_uid})")
        } else if is_hex32_openid(speaker_uid) {
            format!("(OpenID {speaker_uid})")
        } else {
            String::new()
        };
        return format!("{disp}{suffix}");
    }

    if role == "model" {
        return if !ai_name.trim().is_empty() {
            ai_name.trim().to_string()
        } else {
            "AI".to_string()
        };
    }
    let fb = default_user_id.trim();
    if !fb.is_empty() {
        let tag = if is_numeric_qq(fb) {
            format!("QQ {fb}")
        } else if is_hex32_openid(fb) {
            format!("OpenID {fb}")
        } else {
            fb.to_string()
        };
        format!("用户({tag})")
    } else {
        "用户(说话人未知)".to_string()
    }
}

/// Source 1: `user_histories` row -> vector documents.
/// Strictly enforces Redline #8: `meta.draw_only == true` is NEVER indexed.
pub fn build_history_row_vector_docs(row: &HistoryTurnRow, ai_name: &str) -> Vec<VectorDocument> {
    if row.meta.get("draw_only").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    let role = if row.role == "model" { "model" } else { "user" };
    let date_str = if row.date_str.trim().is_empty() {
        beijing_today_str()
    } else {
        row.date_str.trim().to_string()
    };
    let raw_text = extract_turn_text(&row.parts);
    if !is_worth_indexing(&raw_text) {
        return Vec::new();
    }
    let source_id = if row.id > 0 {
        row.id.to_string()
    } else {
        let h = sha1_hex(&raw_text);
        format!("{}:{date_str}:{role}:{}", row.user_id, &h[..12])
    };
    let created_at = normalize_created_at(&row.created_at, &date_str);
    let bucket_key = format!("user_history:{}:{date_str}", row.user_id);
    let channel = turn_channel_label(&row.meta);
    let speaker_label = turn_speaker_label(role, &row.meta, ai_name, &row.user_id);

    let mut headers = vec![format!("说话人: {speaker_label}"), format!("日期: {date_str}")];
    if !channel.is_empty() {
        headers.push(format!("聊天渠道: {channel}"));
    }

    build_chunked_docs(ChunkBuildParams {
        source: VectorSource::UserHistory,
        source_id: &source_id,
        bucket_key: &bucket_key,
        user_id: &row.user_id,
        group_id: row
            .meta
            .get("group_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        role,
        row_id: (row.id > 0).then_some(row.id),
        date_str: &date_str,
        created_at: &created_at,
        body: &raw_text,
        extra_meta: json!({
            "role": role,
            "row_id": row.id,
            "bucket_key": bucket_key,
            "channel": channel,
            "scope": row.meta.get("scope").and_then(Value::as_str).unwrap_or("private"),
        }),
        header_lines: headers,
    })
}

/// Source 2: `group_message_logs` row -> vector documents.
pub fn build_group_message_vector_docs(log: &GroupMessageRow) -> Vec<VectorDocument> {
    let img_sum = normalize_vector_text(&log.image_summary);
    let combined = if img_sum.is_empty() {
        normalize_vector_text(&log.normalized_text)
    } else if log.normalized_text.trim().is_empty() {
        format!("图片内容摘要：{img_sum}")
    } else {
        normalize_vector_text(&format!("{}\n图片内容摘要：{img_sum}", log.normalized_text))
    };
    if !is_worth_indexing(&combined) {
        return Vec::new();
    }
    let source_id = if log.id > 0 {
        log.id.to_string()
    } else if !log.message_id.is_empty() {
        format!("{}:{}", log.group_id, log.message_id)
    } else {
        format!("{}:{}", log.group_id, sha1_hex(&combined))
    };
    let created_at = normalize_created_at(&log.created_at, "");
    let img_count = log.image_meta.as_array().map_or(0, Vec::len);

    let mut headers = vec!["群聊消息".to_string()];
    if !log.group_id.is_empty() {
        headers.push(format!("群号: {}", log.group_id));
    }
    if !log.nickname.is_empty() || !log.user_id.is_empty() {
        let disp = if log.nickname.is_empty() { "用户" } else { &log.nickname };
        headers.push(format!("发送者: {disp}({})", log.user_id));
    }
    if !created_at.is_empty() {
        headers.push(format!("时间: {created_at}"));
    }
    if img_count > 0 {
        let suffix = if img_sum.is_empty() { "（仅元信息）" } else { "（已有视觉摘要）" };
        headers.push(format!("图片: {img_count} 张{suffix}"));
    }
    headers.push("内容:".to_string());

    build_chunked_docs(ChunkBuildParams {
        source: VectorSource::GroupMessage,
        source_id: &source_id,
        bucket_key: "",
        user_id: &log.user_id,
        group_id: &log.group_id,
        role: "",
        row_id: (log.id > 0).then_some(log.id),
        date_str: "",
        created_at: &created_at,
        body: &combined,
        extra_meta: json!({
            "nickname": log.nickname,
            "message_id": log.message_id,
            "row_id": log.id,
            "is_command": log.is_command,
            "is_bot": log.is_bot,
        }),
        header_lines: headers,
    })
}

/// Source 3: `memory_checkpoints` row -> vector documents.
pub fn build_checkpoint_row_vector_docs(row: &CheckpointRow) -> Vec<VectorDocument> {
    let body = normalize_vector_text(&row.content);
    if !is_worth_indexing(&body) {
        return Vec::new();
    }
    let suffix = if row.checkpoint_type.trim().is_empty() {
        "default"
    } else {
        row.checkpoint_type.trim()
    };
    let source_id = format!("{}:{}:memory_checkpoint:{suffix}", row.user_id, row.date_str);
    let created_at = normalize_created_at(&row.created_at, &row.date_str);
    let title = if row.checkpoint_type == "full" {
        "全量总结"
    } else {
        "记忆锚点"
    };
    let mut headers = vec![title.to_string()];
    if !row.date_str.is_empty() {
        headers.push(format!("日期: {}", row.date_str));
    }

    build_chunked_docs(ChunkBuildParams {
        source: VectorSource::MemoryCheckpoint,
        source_id: &source_id,
        bucket_key: "",
        user_id: &row.user_id,
        group_id: "",
        role: "",
        row_id: (row.id > 0).then_some(row.id),
        date_str: &row.date_str,
        created_at: &created_at,
        body: &body,
        extra_meta: json!({
            "row_id": row.id,
            "checkpoint_type": row.checkpoint_type,
        }),
        header_lines: headers,
    })
}

/// Source 4: `summary_cache` row -> vector documents.
pub fn build_summary_row_vector_docs(row: &SummaryCacheRow) -> Vec<VectorDocument> {
    let body = normalize_vector_text(&row.content);
    if !is_worth_indexing(&body) {
        return Vec::new();
    }
    let source_id = format!("{}:{}:summary_cache:default", row.user_id, row.date_str);
    let created_at = normalize_created_at(&row.created_at, &row.date_str);
    let mut headers = vec!["增量总结".to_string()];
    if !row.date_str.is_empty() {
        headers.push(format!("日期: {}", row.date_str));
    }

    build_chunked_docs(ChunkBuildParams {
        source: VectorSource::SummaryCache,
        source_id: &source_id,
        bucket_key: "",
        user_id: &row.user_id,
        group_id: "",
        role: "",
        row_id: (row.id > 0).then_some(row.id),
        date_str: &row.date_str,
        created_at: &created_at,
        body: &body,
        extra_meta: json!({
            "row_id": row.id,
            "base_checkpoint_date": row.base_checkpoint_date.clone().unwrap_or_default(),
        }),
        header_lines: headers,
    })
}

/// Source 5: `user_profiles` -> vector documents.
pub fn build_user_profile_vector_docs(
    user_id: &str,
    info: &str,
    last_updated: &str,
) -> Vec<VectorDocument> {
    let body = normalize_vector_text(info);
    if !is_worth_indexing(&body) {
        return Vec::new();
    }
    let source_id = format!("{user_id}:profile");
    let headers = vec!["个人档案".to_string(), format!("用户: {user_id}")];
    build_chunked_docs(ChunkBuildParams {
        source: VectorSource::UserProfile,
        source_id: &source_id,
        bucket_key: "",
        user_id,
        group_id: "",
        role: "",
        row_id: None,
        date_str: "",
        created_at: last_updated,
        body: &body,
        extra_meta: json!({}),
        header_lines: headers,
    })
}

pub fn build_profile_row_vector_docs(row: &UserProfileRow) -> Vec<VectorDocument> {
    build_user_profile_vector_docs(&row.user_id, &row.info, &row.last_updated)
}
