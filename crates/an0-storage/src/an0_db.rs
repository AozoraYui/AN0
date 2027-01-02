use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use chrono_tz::Asia::Shanghai;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

const LEGACY_DB_FILES: &[&str] = &["ai_plugin.db", "ai_assistant.db"];
const MAX_APPEND_TURNS_PER_CALL: usize = 32;

const SQL_EXCLUDE_DRAW_ONLY: &str = "(CASE WHEN json_valid(meta) = 1 THEN CASE WHEN json_type(meta, '$.draw_only') = 'true' THEN 0 ELSE 1 END ELSE 1 END = 1)";

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("task join error: {0}")]
    Join(String),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("optimistic lock conflict on agent_task {task_id}")]
    OptimisticLockConflict { task_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreatedAtOffset {
    Utc,
    Plus08,
}

impl CreatedAtOffset {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Utc => "Z",
            Self::Plus08 => "+08:00",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyMigrationOutcome {
    pub migrated: bool,
    pub from: Option<PathBuf>,
    pub target: PathBuf,
}

/// Escape `%`, `_`, and `\` for SQLite `LIKE ... ESCAPE '\'`.
pub fn escape_like_pattern(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn move_file_cross_device(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(18) => {
            fs::copy(from, to)?;
            fs::remove_file(from)?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Lossless migration from `ai_plugin.db` / `ai_assistant.db` (including `-wal` and `-shm`) to `an0.db`.
/// NEVER overwrites an existing target `an0.db`.
pub fn migrate_legacy_database(
    target_db_file: &Path,
    legacy_dirs: &[PathBuf],
) -> Result<LegacyMigrationOutcome, StorageError> {
    if let Some(parent) = target_db_file.parent() {
        fs::create_dir_all(parent)?;
    }
    if target_db_file.exists() {
        return Ok(LegacyMigrationOutcome {
            migrated: false,
            from: None,
            target: target_db_file.to_path_buf(),
        });
    }
    for dir in legacy_dirs {
        for legacy_name in LEGACY_DB_FILES {
            let candidate = dir.join(legacy_name);
            if candidate == target_db_file || !candidate.exists() {
                continue;
            }
            for suffix in ["", "-wal", "-shm"] {
                let from = PathBuf::from(format!("{}{suffix}", candidate.display()));
                if !from.exists() {
                    continue;
                }
                let to = PathBuf::from(format!("{}{suffix}", target_db_file.display()));
                move_file_cross_device(&from, &to)?;
            }
            return Ok(LegacyMigrationOutcome {
                migrated: true,
                from: Some(candidate),
                target: target_db_file.to_path_buf(),
            });
        }
    }
    Ok(LegacyMigrationOutcome {
        migrated: false,
        from: None,
        target: target_db_file.to_path_buf(),
    })
}

pub fn beijing_today_str() -> String {
    Utc::now().with_timezone(&Shanghai).format("%Y-%m-%d").to_string()
}

pub fn db_utc_timestamp() -> String {
    Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryTurnInput {
    pub role: String,
    pub parts: Value,
    pub meta: Value,
    pub date_str: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryTurnRow {
    pub id: i64,
    pub user_id: String,
    pub role: String,
    pub parts: Value,
    pub meta: Value,
    pub created_at: String,
    pub date_str: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectMessageRow {
    pub id: i64,
    pub user_id: String,
    pub group_id: Option<String>,
    pub scope_type: String,
    pub message_id: String,
    pub seq: Option<i64>,
    pub nickname: String,
    pub normalized_text: String,
    pub image_meta: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboundForwardRow {
    pub id: i64,
    pub group_id: String,
    pub message_id: String,
    pub nodes_json: String,
    pub normalized_text: String,
    pub image_meta: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupMemberAliasRow {
    pub id: i64,
    pub group_id: String,
    pub target_user_id: String,
    pub alias: String,
    pub source_user_id: String,
    pub source_nickname: String,
    pub note: String,
    pub is_joke: bool,
    pub confidence: f64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryStateRow {
    pub delivery_key: String,
    pub status: String,
    pub result_json: String,
    pub error: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewAgentTask<'a> {
    pub task_id: &'a str,
    pub user_id: &'a str,
    pub group_id: Option<&'a str>,
    pub objective: &'a str,
    pub risk_level: &'a str,
    pub plan_json: Option<&'a str>,
    pub scene_id: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct AgentTaskUpdate<'a> {
    pub task_id: &'a str,
    pub expected_version: i64,
    pub status: &'a str,
    pub risk_level: &'a str,
    pub summary: Option<&'a str>,
    pub last_observation: Option<&'a str>,
    pub plan_json: Option<&'a str>,
    pub current_step_id: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTaskRow {
    pub task_id: String,
    pub user_id: String,
    pub group_id: Option<String>,
    pub objective: String,
    pub status: String,
    pub risk_level: String,
    pub summary: Option<String>,
    pub last_observation: Option<String>,
    pub plan_json: Option<String>,
    pub current_step_id: Option<String>,
    pub version: i64,
    pub scene_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    // Stage D.1: Goal state machine fields
    #[serde(default)]
    pub goal_phase: String,
    #[serde(default)]
    pub rounds_started: i64,
    #[serde(default)]
    pub max_goal_rounds: i64,
    #[serde(default)]
    pub trigger_source: String,
    #[serde(default)]
    pub blocked_reason_code: Option<String>,
    #[serde(default)]
    pub blocked_reason_message: Option<String>,
    #[serde(default)]
    pub checkpoint_messages_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct GoalTaskCreate<'a> {
    pub task_id: &'a str,
    pub user_id: &'a str,
    pub group_id: Option<&'a str>,
    pub objective: &'a str,
    pub risk_level: &'a str,
    pub max_goal_rounds: i64,
    pub trigger_source: &'a str,
    pub plan_json: Option<&'a str>,
    pub scene_id: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct GoalTaskTransition<'a> {
    pub task_id: &'a str,
    pub expected_version: i64,
    pub goal_phase: &'a str,
    pub rounds_started: i64,
    pub summary: Option<&'a str>,
    pub last_observation: Option<&'a str>,
    pub blocked_reason_code: Option<&'a str>,
    pub blocked_reason_message: Option<&'a str>,
    pub checkpoint_messages_json: Option<&'a str>,
    pub plan_json: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledTaskRow {
    pub schedule_id: String,
    pub owner_user_id: String,
    pub name: String,
    pub prompt: String,
    pub rule_kind: String,
    pub rule_expr: String,
    pub timezone: String,
    pub enabled: bool,
    pub read_only: bool,
    pub next_run_ms: Option<i64>,
    pub last_run_ms: Option<i64>,
    pub run_count: i64,
    pub receipts_json: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NewScheduledTask {
    pub schedule_id: String,
    pub owner_user_id: String,
    pub name: String,
    pub prompt: String,
    pub rule_kind: String,
    pub rule_expr: String,
    pub timezone: String,
    pub enabled: bool,
    pub read_only: bool,
    pub next_run_ms: Option<i64>,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodicLessonRow {
    pub id: i64,
    pub domain: String,
    pub trigger_pattern: String,
    pub lesson_text: String,
    pub evidence_event_id: Option<i64>,
    pub status: String,
    pub hit_count: i64,
    pub reviewed_by: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NewEpisodicLesson<'a> {
    pub domain: &'a str,
    pub trigger_pattern: &'a str,
    pub lesson_text: &'a str,
    pub evidence_event_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStepRow {
    pub id: i64,
    pub task_id: String,
    pub step_index: i64,
    pub step_type: String,
    pub tool_name: Option<String>,
    pub tool_args: String,
    pub status: String,
    pub content: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingActionRow {
    pub pending_id: String,
    pub user_id: String,
    pub group_id: Option<String>,
    pub action_type: String,
    pub risk_level: String,
    pub payload_json: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub claimed_until: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupJoinRequestRow {
    pub group_id: String,
    pub user_id: String,
    pub flag: String,
    pub sub_type: String,
    pub source: String,
    pub comment: String,
    pub nickname: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMemberJoinRow {
    pub group_id: String,
    pub user_id: String,
    pub operator_id: Option<String>,
    pub nickname: Option<String>,
    pub join_time_ms: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorSourceCount {
    pub count: i64,
    pub max_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorSourceCounts {
    pub user_histories: VectorSourceCount,
    pub group_message_logs: VectorSourceCount,
    pub memory_checkpoints: VectorSourceCount,
    pub summary_cache: VectorSourceCount,
    pub user_profiles: VectorSourceCount,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupMessageRow {
    pub id: i64,
    pub group_id: String,
    pub message_id: String,
    pub seq: Option<String>,
    pub user_id: String,
    pub nickname: String,
    pub normalized_text: String,
    pub image_meta: Value,
    pub image_summary: String,
    pub is_command: bool,
    pub is_bot: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRow {
    pub id: i64,
    pub user_id: String,
    pub content: String,
    pub date_str: String,
    pub message_count: i64,
    pub checkpoint_type: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryCacheRow {
    pub id: i64,
    pub user_id: String,
    pub content: String,
    pub date_str: String,
    pub base_checkpoint_date: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserProfileRow {
    pub user_id: String,
    pub info: String,
    pub last_updated: String,
}

pub struct An0Db {
    conn: Arc<Mutex<Connection>>,
    db_path: PathBuf,
    created_at_offset: CreatedAtOffset,
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3040}'..='\u{30FF}'
    )
}

fn quote_fts5_term(term: &str) -> String {
    format!("\"{}\"", term.replace('\0', "").replace('"', "\"\""))
}

fn extract_raw_query_tokens(raw: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric()
            || is_cjk_char(ch)
            || matches!(ch, '_' | '-' | '.' | ':' | '/')
        {
            cur.push(ch);
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn build_fts5_match_query(raw: &str) -> String {
    let tokens = extract_raw_query_tokens(raw);
    let mut seen = std::collections::HashSet::new();
    let mut quoted: Vec<String> = Vec::new();
    for tok in tokens {
        let len = tok.chars().count();
        if len < 3 {
            continue;
        }
        // Long unspaced CJK sentences are better handled via trigram expansion below;
        // keep concise tokens (<= 14 chars) or ASCII/code tokens verbatim.
        let has_cjk = tok.chars().any(is_cjk_char);
        if has_cjk && len > 14 {
            continue;
        }
        if seen.insert(tok.clone()) {
            quoted.push(quote_fts5_term(&tok));
            if quoted.len() >= 10 {
                break;
            }
        }
    }
    quoted.join(" OR ")
}

const CJK_STOP_TRIGRAMS: &[&str] = &[
    "帮我查", "帮我看", "帮我找", "帮我记", "查一下", "看一下", "找一下", "问一下",
    "回忆一", "忆一下", "是怎么", "是什么", "怎么解", "怎么回", "能不能", "可以吗",
    "有没有", "之前说", "上次说", "刚才说", "告诉我", "的笔记", "的问题", "的时候",
];

/// Generate sliding 3-char CJK windows (+ >=3-char ASCII tokens) for natural-language
/// Chinese queries that don't contain spaces (e.g. "帮我回忆一下千禧年研讨会讨论过什么").
fn build_fts5_cjk_expansion_query(raw: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut quoted: Vec<String> = Vec::new();

    // Include any ASCII/code tokens >= 3 chars first (ports, error codes, identifiers)
    for tok in extract_raw_query_tokens(raw) {
        if !tok.chars().any(is_cjk_char) && tok.chars().count() >= 3 && seen.insert(tok.clone()) {
            quoted.push(quote_fts5_term(&tok));
            if quoted.len() >= 6 {
                break;
            }
        }
    }

    // Extract contiguous CJK runs and emit sliding 3-char windows
    let mut run: Vec<char> = Vec::new();
    let flush_run = |buf: &mut Vec<char>,
                     seen: &mut std::collections::HashSet<String>,
                     quoted: &mut Vec<String>| {
        if buf.len() >= 3 {
            let step = if buf.len() <= 14 { 1 } else { 2 };
            let mut idx = 0;
            while idx + 3 <= buf.len() && quoted.len() < 14 {
                let tri: String = buf[idx..idx + 3].iter().collect();
                if !CJK_STOP_TRIGRAMS.contains(&tri.as_str()) && seen.insert(tri.clone()) {
                    quoted.push(quote_fts5_term(&tri));
                }
                idx += step;
            }
        }
        buf.clear();
    };

    for ch in raw.chars() {
        if is_cjk_char(ch) {
            run.push(ch);
        } else if !run.is_empty() {
            flush_run(&mut run, &mut seen, &mut quoted);
        }
    }
    if !run.is_empty() {
        flush_run(&mut run, &mut seen, &mut quoted);
    }

    quoted.join(" OR ")
}

fn extract_short_like_terms(raw: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for tok in extract_raw_query_tokens(raw) {
        let len = tok.chars().count();
        if len >= 2 && seen.insert(tok.clone()) {
            out.push(tok);
            if out.len() >= 4 {
                break;
            }
        }
    }
    if out.is_empty() {
        let trimmed = raw.trim();
        if trimmed.chars().count() >= 2 {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn extract_readable_parts_text(parts_json: &str) -> String {
    match serde_json::from_str::<Value>(parts_json) {
        Ok(Value::Array(arr)) => {
            let mut out = Vec::new();
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    out.push(t.trim().to_string());
                }
            }
            out.join("\n")
        }
        Ok(Value::String(s)) => s.trim().to_string(),
        Ok(_) => String::new(),
        Err(_) => parts_json.trim().to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtsMemoryHit {
    pub source: String,
    pub row_id: i64,
    pub user_id: String,
    pub date_str: String,
    pub text: String,
    pub rank: f64,
}

impl An0Db {
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(&db_path)?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA wal_autocheckpoint = 1000;",
        )?;
        init_an0_tables(&mut conn)?;
        let created_at_offset = detect_user_histories_created_at_offset(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path,
            created_at_offset,
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Hybrid FTS5 exact/keyword search across `user_histories`, `summary_cache`, and `memory_checkpoints`.
    /// Uses SQLite `trigram` tokenizer for unspaced Chinese + code/error-code substring matching,
    /// with automatic CJK window expansion for long natural-language prompts and scoped `LIKE`
    /// fallback for 2-character queries.
    /// When `user_id_filter` is `Some(uid)`, strictly isolates results to that user.
    pub async fn search_memory_fts(
        &self,
        raw_query: &str,
        user_id_filter: Option<String>,
        limit: usize,
    ) -> Result<Vec<FtsMemoryHit>, StorageError> {
        let trimmed = raw_query.trim().to_string();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let primary_query = build_fts5_match_query(&trimmed);
        let expansion_query = build_fts5_cjk_expansion_query(&trimmed);
        let short_terms = extract_short_like_terms(&trimmed);
        let max_rows = limit.clamp(1, 50) as i64;
        self.with_conn(move |conn| {
            let run_fts_query = |fts_query: &str| -> Result<Vec<FtsMemoryHit>, StorageError> {
                if fts_query.is_empty() {
                    return Ok(Vec::new());
                }
                let mut hits = Vec::new();

                // 1. Search user_histories_fts (standalone plain_text trigram index)
                if let Some(ref uid) = user_id_filter {
                    let mut stmt = conn.prepare(
                        "SELECT h.id, h.user_id, h.date_str, f.plain_text, bm25(user_histories_fts) AS score
                         FROM user_histories_fts f
                         JOIN user_histories h ON h.id = f.rowid
                         WHERE user_histories_fts MATCH ?1 AND h.user_id = ?2
                         ORDER BY score ASC
                         LIMIT ?3",
                    )?;
                    let rows = stmt.query_map(params![fts_query, uid, max_rows], |r| {
                        Ok(FtsMemoryHit {
                            source: "user_history".into(),
                            row_id: r.get(0)?,
                            user_id: r.get(1)?,
                            date_str: r.get(2)?,
                            text: r.get(3)?,
                            rank: r.get::<_, f64>(4).unwrap_or(0.0),
                        })
                    })?;
                    for row in rows.flatten() {
                        if !row.text.trim().is_empty() {
                            hits.push(row);
                        }
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT h.id, h.user_id, h.date_str, f.plain_text, bm25(user_histories_fts) AS score
                         FROM user_histories_fts f
                         JOIN user_histories h ON h.id = f.rowid
                         WHERE user_histories_fts MATCH ?1
                         ORDER BY score ASC
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map(params![fts_query, max_rows], |r| {
                        Ok(FtsMemoryHit {
                            source: "user_history".into(),
                            row_id: r.get(0)?,
                            user_id: r.get(1)?,
                            date_str: r.get(2)?,
                            text: r.get(3)?,
                            rank: r.get::<_, f64>(4).unwrap_or(0.0),
                        })
                    })?;
                    for row in rows.flatten() {
                        if !row.text.trim().is_empty() {
                            hits.push(row);
                        }
                    }
                }

                // 2. Search summary_cache_fts
                if let Some(ref uid) = user_id_filter {
                    let mut stmt = conn.prepare(
                        "SELECT s.id, s.user_id, s.date_str, s.content, bm25(summary_cache_fts) AS score
                         FROM summary_cache_fts f
                         JOIN summary_cache s ON s.id = f.rowid
                         WHERE summary_cache_fts MATCH ?1 AND s.user_id = ?2
                         ORDER BY score ASC
                         LIMIT ?3",
                    )?;
                    let rows = stmt.query_map(params![fts_query, uid, max_rows], |r| {
                        Ok(FtsMemoryHit {
                            source: "summary_cache".into(),
                            row_id: r.get(0)?,
                            user_id: r.get(1)?,
                            date_str: r.get(2)?,
                            text: r.get(3)?,
                            rank: r.get::<_, f64>(4).unwrap_or(0.0),
                        })
                    })?;
                    for row in rows.flatten() {
                        if !row.text.trim().is_empty() {
                            hits.push(row);
                        }
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT s.id, s.user_id, s.date_str, s.content, bm25(summary_cache_fts) AS score
                         FROM summary_cache_fts f
                         JOIN summary_cache s ON s.id = f.rowid
                         WHERE summary_cache_fts MATCH ?1
                         ORDER BY score ASC
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map(params![fts_query, max_rows], |r| {
                        Ok(FtsMemoryHit {
                            source: "summary_cache".into(),
                            row_id: r.get(0)?,
                            user_id: r.get(1)?,
                            date_str: r.get(2)?,
                            text: r.get(3)?,
                            rank: r.get::<_, f64>(4).unwrap_or(0.0),
                        })
                    })?;
                    for row in rows.flatten() {
                        if !row.text.trim().is_empty() {
                            hits.push(row);
                        }
                    }
                }

                // 3. Search memory_checkpoints_fts
                if let Some(ref uid) = user_id_filter {
                    let mut stmt = conn.prepare(
                        "SELECT c.id, c.user_id, c.date_str, c.content, bm25(memory_checkpoints_fts) AS score
                         FROM memory_checkpoints_fts f
                         JOIN memory_checkpoints c ON c.id = f.rowid
                         WHERE memory_checkpoints_fts MATCH ?1 AND c.user_id = ?2
                         ORDER BY score ASC
                         LIMIT ?3",
                    )?;
                    let rows = stmt.query_map(params![fts_query, uid, max_rows], |r| {
                        Ok(FtsMemoryHit {
                            source: "memory_checkpoint".into(),
                            row_id: r.get(0)?,
                            user_id: r.get(1)?,
                            date_str: r.get(2)?,
                            text: r.get(3)?,
                            rank: r.get::<_, f64>(4).unwrap_or(0.0),
                        })
                    })?;
                    for row in rows.flatten() {
                        if !row.text.trim().is_empty() {
                            hits.push(row);
                        }
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT c.id, c.user_id, c.date_str, c.content, bm25(memory_checkpoints_fts) AS score
                         FROM memory_checkpoints_fts f
                         JOIN memory_checkpoints c ON c.id = f.rowid
                         WHERE memory_checkpoints_fts MATCH ?1
                         ORDER BY score ASC
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map(params![fts_query, max_rows], |r| {
                        Ok(FtsMemoryHit {
                            source: "memory_checkpoint".into(),
                            row_id: r.get(0)?,
                            user_id: r.get(1)?,
                            date_str: r.get(2)?,
                            text: r.get(3)?,
                            rank: r.get::<_, f64>(4).unwrap_or(0.0),
                        })
                    })?;
                    for row in rows.flatten() {
                        if !row.text.trim().is_empty() {
                            hits.push(row);
                        }
                    }
                }

                // Lower BM25 score = better match in SQLite FTS5
                hits.sort_by(|a, b| a.rank.total_cmp(&b.rank));
                hits.truncate(max_rows as usize);
                Ok(hits)
            };

            // Stage 1: exact trigram phrase/token match
            let mut hits = run_fts_query(&primary_query)?;

            // Stage 2: sliding 3-char CJK window expansion for long natural-language prompts
            if hits.is_empty()
                && !expansion_query.is_empty()
                && expansion_query != primary_query
            {
                hits = run_fts_query(&expansion_query)?;
            }

            // Stage 3: 2-character short-token fallback (trigram index requires >= 3 chars)
            if hits.is_empty()
                && primary_query.is_empty()
                && expansion_query.is_empty()
                && let Some(term) = short_terms.first()
            {
                let pat = format!("%{}%", escape_like_pattern(term));
                let mut seen = std::collections::HashSet::new();
                if let Some(ref uid) = user_id_filter {
                    let mut stmt = conn.prepare(
                        "SELECT h.id, h.user_id, h.date_str, f.plain_text
                         FROM user_histories_fts f
                         JOIN user_histories h ON h.id = f.rowid
                         WHERE h.user_id = ?1 AND f.plain_text LIKE ?2 ESCAPE '\\'
                         ORDER BY h.id DESC LIMIT ?3",
                    )?;
                    for row in stmt
                        .query_map(params![uid, &pat, max_rows], |r| {
                            Ok(FtsMemoryHit {
                                source: "user_history".into(),
                                row_id: r.get(0)?,
                                user_id: r.get(1)?,
                                date_str: r.get(2)?,
                                text: r.get(3)?,
                                rank: -1.0,
                            })
                        })?
                        .flatten()
                    {
                        if seen.insert((row.source.clone(), row.row_id)) {
                            hits.push(row);
                        }
                    }

                    let mut stmt = conn.prepare(
                        "SELECT id, user_id, date_str, content
                         FROM summary_cache
                         WHERE user_id = ?1 AND content LIKE ?2 ESCAPE '\\'
                         ORDER BY id DESC LIMIT ?3",
                    )?;
                    for row in stmt
                        .query_map(params![uid, &pat, max_rows], |r| {
                            Ok(FtsMemoryHit {
                                source: "summary_cache".into(),
                                row_id: r.get(0)?,
                                user_id: r.get(1)?,
                                date_str: r.get(2)?,
                                text: r.get(3)?,
                                rank: -0.9,
                            })
                        })?
                        .flatten()
                    {
                        if seen.insert((row.source.clone(), row.row_id)) {
                            hits.push(row);
                        }
                    }

                    let mut stmt = conn.prepare(
                        "SELECT id, user_id, date_str, content
                         FROM memory_checkpoints
                         WHERE user_id = ?1 AND content LIKE ?2 ESCAPE '\\'
                         ORDER BY id DESC LIMIT ?3",
                    )?;
                    for row in stmt
                        .query_map(params![uid, &pat, max_rows], |r| {
                            Ok(FtsMemoryHit {
                                source: "memory_checkpoint".into(),
                                row_id: r.get(0)?,
                                user_id: r.get(1)?,
                                date_str: r.get(2)?,
                                text: r.get(3)?,
                                rank: -0.8,
                            })
                        })?
                        .flatten()
                    {
                        if seen.insert((row.source.clone(), row.row_id)) {
                            hits.push(row);
                        }
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT h.id, h.user_id, h.date_str, f.plain_text
                         FROM user_histories_fts f
                         JOIN user_histories h ON h.id = f.rowid
                         WHERE f.plain_text LIKE ?1 ESCAPE '\\'
                         ORDER BY h.id DESC LIMIT ?2",
                    )?;
                        for row in stmt
                            .query_map(params![&pat, max_rows], |r| {
                                Ok(FtsMemoryHit {
                                    source: "user_history".into(),
                                    row_id: r.get(0)?,
                                    user_id: r.get(1)?,
                                    date_str: r.get(2)?,
                                    text: r.get(3)?,
                                    rank: -1.0,
                                })
                            })?
                            .flatten()
                        {
                            if seen.insert((row.source.clone(), row.row_id)) {
                                hits.push(row);
                            }
                        }

                        let mut stmt = conn.prepare(
                            "SELECT id, user_id, date_str, content
                             FROM summary_cache
                             WHERE content LIKE ?1 ESCAPE '\\'
                             ORDER BY id DESC LIMIT ?2",
                        )?;
                        for row in stmt
                            .query_map(params![&pat, max_rows], |r| {
                                Ok(FtsMemoryHit {
                                    source: "summary_cache".into(),
                                    row_id: r.get(0)?,
                                    user_id: r.get(1)?,
                                    date_str: r.get(2)?,
                                    text: r.get(3)?,
                                    rank: -0.9,
                                })
                            })?
                            .flatten()
                        {
                            if seen.insert((row.source.clone(), row.row_id)) {
                                hits.push(row);
                            }
                        }

                        let mut stmt = conn.prepare(
                            "SELECT id, user_id, date_str, content
                             FROM memory_checkpoints
                             WHERE content LIKE ?1 ESCAPE '\\'
                             ORDER BY id DESC LIMIT ?2",
                        )?;
                        for row in stmt
                            .query_map(params![&pat, max_rows], |r| {
                                Ok(FtsMemoryHit {
                                    source: "memory_checkpoint".into(),
                                    row_id: r.get(0)?,
                                    user_id: r.get(1)?,
                                    date_str: r.get(2)?,
                                    text: r.get(3)?,
                                    rank: -0.8,
                                })
                            })?
                            .flatten()
                        {
                            if seen.insert((row.source.clone(), row.row_id)) {
                                hits.push(row);
                            }
                        }
                }
                hits.truncate(max_rows as usize);
            }

            Ok(hits)
        })
        .await
    }

    pub fn created_at_offset(&self) -> CreatedAtOffset {
        self.created_at_offset
    }

    async fn with_conn<F, R>(&self, f: F) -> Result<R, StorageError>
    where
        F: FnOnce(&mut Connection) -> Result<R, StorageError> + Send + 'static,
        R: Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut guard)
        })
        .await
        .map_err(|e| StorageError::Join(e.to_string()))?
    }

    /// Atomically append 1..=32 conversation turns inside `BEGIN IMMEDIATE`.
    pub async fn append_conversation_turns(
        &self,
        user_id: &str,
        turns: Vec<HistoryTurnInput>,
    ) -> Result<Vec<i64>, StorageError> {
        if turns.is_empty() {
            return Ok(Vec::new());
        }
        if turns.len() > MAX_APPEND_TURNS_PER_CALL {
            return Err(StorageError::Validation(format!(
                "append_conversation_turns max {MAX_APPEND_TURNS_PER_CALL} turns per call"
            )));
        }
        let user_id = user_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut ids = Vec::with_capacity(turns.len());
            for turn in turns {
                if turn.role.trim().is_empty() {
                    return Err(StorageError::Validation("turn role must not be empty".into()));
                }
                let parts_json = serde_json::to_string(&strip_inline_data(&turn.parts))?;
                let meta_json = serde_json::to_string(&turn.meta)?;
                let date_str = turn.date_str.unwrap_or_else(beijing_today_str);
                let created_at = turn.created_at.unwrap_or_else(db_utc_timestamp);
                tx.execute(
                    "INSERT INTO user_histories (user_id, role, parts, meta, created_at, date_str)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![user_id, turn.role, parts_json, meta_json, created_at, date_str],
                )?;
                let row_id = tx.last_insert_rowid();
                let is_draw_only = turn
                    .meta
                    .get("draw_only")
                    .and_then(Value::as_bool)
                    == Some(true);
                if !is_draw_only {
                    let plain = extract_readable_parts_text(&parts_json);
                    if !plain.is_empty() {
                        tx.execute(
                            "INSERT INTO user_histories_fts(rowid, plain_text) VALUES (?1, ?2)",
                            params![row_id, plain],
                        )?;
                    }
                }
                ids.push(row_id);
            }
            tx.commit()?;
            Ok(ids)
        })
        .await
    }

    /// Atomically replace a date's history for `user_id`.
    /// Preserves existing `draw_only: true` rows when `turns` contains no `draw_only` entries.
    pub async fn save_conversation_for_date(
        &self,
        user_id: &str,
        date_str: &str,
        turns: Vec<HistoryTurnInput>,
    ) -> Result<(), StorageError> {
        let user_id = user_id.to_string();
        let date_str = date_str.to_string();
        self.with_conn(move |conn| {
            let has_draw_only = turns.iter().any(|t| {
                t.meta.get("draw_only").and_then(Value::as_bool) == Some(true)
            });
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if has_draw_only {
                tx.execute(
                    "DELETE FROM user_histories WHERE user_id = ?1 AND date_str = ?2",
                    params![user_id, date_str],
                )?;
            } else {
                let sql = format!(
                    "DELETE FROM user_histories WHERE user_id = ?1 AND date_str = ?2 AND {SQL_EXCLUDE_DRAW_ONLY}"
                );
                tx.execute(&sql, params![user_id, date_str])?;
            }
            for turn in turns {
                if turn.role.trim().is_empty() {
                    return Err(StorageError::Validation("turn role must not be empty".into()));
                }
                let parts_json = serde_json::to_string(&strip_inline_data(&turn.parts))?;
                let meta_json = serde_json::to_string(&turn.meta)?;
                let created_at = turn.created_at.unwrap_or_else(db_utc_timestamp);
                tx.execute(
                    "INSERT INTO user_histories (user_id, role, parts, meta, created_at, date_str)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![user_id, turn.role, parts_json, meta_json, created_at, date_str],
                )?;
                let row_id = tx.last_insert_rowid();
                let is_draw_only = turn
                    .meta
                    .get("draw_only")
                    .and_then(Value::as_bool)
                    == Some(true);
                if !is_draw_only {
                    let plain = extract_readable_parts_text(&parts_json);
                    if !plain.is_empty() {
                        tx.execute(
                            "INSERT INTO user_histories_fts(rowid, plain_text) VALUES (?1, ?2)",
                            params![row_id, plain],
                        )?;
                    }
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Context-eligible conversation history (excludes `meta.draw_only == true`).
    pub async fn get_conversation_history(
        &self,
        user_id: &str,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let user_id = user_id.to_string();
        self.with_conn(move |conn| {
            let sql = format!(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND {SQL_EXCLUDE_DRAW_ONLY}
                 ORDER BY id ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![user_id], map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_user_message_count(&self, user_id: &str) -> Result<i64, StorageError> {
        let user_id = user_id.to_string();
        self.with_conn(move |conn| {
            let sql = format!(
                "SELECT COUNT(*) FROM user_histories WHERE user_id = ?1 AND {SQL_EXCLUDE_DRAW_ONLY}"
            );
            let count: i64 = conn.query_row(&sql, params![user_id], |r| r.get(0))?;
            Ok(count)
        })
        .await
    }

    /// Mobile history rows (INCLUDES `draw_only: true` rows; optional `mobile_only` filter).
    pub async fn get_mobile_history_rows(
        &self,
        user_id: &str,
        mobile_only: bool,
        before_id: Option<i64>,
        after_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let user_id = user_id.to_string();
        self.with_conn(move |conn| {
            let source_clause = if mobile_only {
                " AND json_valid(meta) = 1 AND json_extract(meta, '$.source') = 'mobile_chat'"
            } else {
                ""
            };
            let rows = if let Some(after) = after_id {
                let sql = format!(
                    "SELECT id, user_id, role, parts, meta, created_at, date_str
                     FROM user_histories
                     WHERE user_id = ?1 AND id > ?2{source_clause}
                     ORDER BY id ASC LIMIT ?3"
                );
                let mut stmt = conn.prepare(&sql)?;
                stmt.query_map(params![user_id, after, limit as i64], map_history_row)?
                    .collect::<Result<Vec<_>, _>>()?
            } else if let Some(before) = before_id {
                let sql = format!(
                    "SELECT id, user_id, role, parts, meta, created_at, date_str
                     FROM user_histories
                     WHERE user_id = ?1 AND id < ?2{source_clause}
                     ORDER BY id DESC LIMIT ?3"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut desc = stmt
                    .query_map(params![user_id, before, limit as i64], map_history_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                desc.reverse();
                desc
            } else {
                let sql = format!(
                    "SELECT id, user_id, role, parts, meta, created_at, date_str
                     FROM user_histories
                     WHERE user_id = ?1{source_clause}
                     ORDER BY id DESC LIMIT ?2"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut desc = stmt
                    .query_map(params![user_id, limit as i64], map_history_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                desc.reverse();
                desc
            };
            Ok(rows)
        })
        .await
    }

    pub async fn search_history_like(
        &self,
        user_id: &str,
        needle: &str,
        limit: usize,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let user_id = user_id.to_string();
        let pattern = format!("%{}%", escape_like_pattern(needle));
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND parts LIKE ?2 ESCAPE '\\'
                 ORDER BY id DESC LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![user_id, pattern, limit as i64], map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn upsert_user_profile(&self, user_id: &str, info: &str) -> Result<(), StorageError> {
        let user_id = user_id.to_string();
        let info = info.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO user_profiles (user_id, info, last_updated)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(user_id) DO UPDATE SET info = excluded.info, last_updated = excluded.last_updated",
                params![user_id, info, db_utc_timestamp()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_user_profile(&self, user_id: &str) -> Result<Option<String>, StorageError> {
        let user_id = user_id.to_string();
        self.with_conn(move |conn| {
            let res = conn
                .query_row(
                    "SELECT info FROM user_profiles WHERE user_id = ?1",
                    params![user_id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(res)
        })
        .await
    }

    pub async fn save_checkpoint(
        &self,
        user_id: &str,
        content: &str,
        date_str: &str,
        message_count: i64,
        checkpoint_type: &str,
    ) -> Result<(), StorageError> {
        let uid = user_id.to_string();
        let body = content.to_string();
        let date = date_str.to_string();
        let kind = checkpoint_type.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO memory_checkpoints (user_id, content, date_str, message_count, checkpoint_type, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(user_id, date_str) DO UPDATE SET
                   content = excluded.content,
                   message_count = excluded.message_count,
                   checkpoint_type = excluded.checkpoint_type,
                   created_at = excluded.created_at",
                params![uid, body, date, message_count, kind, db_utc_timestamp()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_latest_checkpoint(
        &self,
        user_id: &str,
        checkpoint_type: Option<&str>,
    ) -> Result<Option<(String, String)>, StorageError> {
        let uid = user_id.to_string();
        let kind = checkpoint_type.map(ToString::to_string);
        self.with_conn(move |conn| {
            let row = if let Some(k) = kind {
                conn.query_row(
                    "SELECT date_str, content FROM memory_checkpoints
                     WHERE user_id = ?1 AND checkpoint_type = ?2
                     ORDER BY date_str DESC, id DESC LIMIT 1",
                    params![uid, k],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?
            } else {
                conn.query_row(
                    "SELECT date_str, content FROM memory_checkpoints
                     WHERE user_id = ?1
                     ORDER BY date_str DESC, id DESC LIMIT 1",
                    params![uid],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?
            };
            Ok(row)
        })
        .await
    }

    pub async fn save_summary_cache(
        &self,
        user_id: &str,
        content: &str,
        date_str: &str,
        base_checkpoint_date: Option<&str>,
    ) -> Result<(), StorageError> {
        let uid = user_id.to_string();
        let body = content.to_string();
        let date = date_str.to_string();
        let base = base_checkpoint_date.map(ToString::to_string);
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO summary_cache (user_id, content, date_str, base_checkpoint_date, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(user_id, date_str) DO UPDATE SET
                   content = excluded.content,
                   base_checkpoint_date = excluded.base_checkpoint_date,
                   created_at = excluded.created_at",
                params![uid, body, date, base, db_utc_timestamp()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_mobile_history_sync_range(
        &self,
        user_id: &str,
        mobile_only: bool,
        start_id: i64,
        end_id: i64,
        after_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let uid = user_id.to_string();
        let lower = after_id.map(|a| a.max(start_id - 1)).unwrap_or(start_id - 1);
        self.with_conn(move |conn| {
            let source_clause = if mobile_only {
                " AND json_valid(meta) = 1 AND json_extract(meta, '$.source') = 'mobile_chat'"
            } else {
                ""
            };
            let sql = format!(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND id > ?2 AND id <= ?3{source_clause}
                 ORDER BY id ASC LIMIT ?4"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![uid, lower, end_id, limit as i64], map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_mobile_history_batch(
        &self,
        user_id: &str,
        mobile_only: bool,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let uid = user_id.to_string();
        self.with_conn(move |conn| {
            let source_clause = if mobile_only {
                " AND json_valid(meta) = 1 AND json_extract(meta, '$.source') = 'mobile_chat'"
            } else {
                ""
            };
            let sql = format!(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND id > ?2{source_clause}
                 ORDER BY id ASC LIMIT ?3"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![uid, after_id, limit as i64], map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_mobile_history_around(
        &self,
        user_id: &str,
        mobile_only: bool,
        target_id: i64,
        before_count: usize,
        after_count: usize,
    ) -> Result<(bool, Vec<HistoryTurnRow>, bool, bool), StorageError> {
        let uid = user_id.to_string();
        self.with_conn(move |conn| {
            let source_clause = if mobile_only {
                " AND json_valid(meta) = 1 AND json_extract(meta, '$.source') = 'mobile_chat'"
            } else {
                ""
            };
            let target_sql = format!(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND id = ?2{source_clause}"
            );
            let target = conn.query_row(&target_sql, params![uid, target_id], map_history_row).optional()?;
            let Some(target_row) = target else {
                return Ok((false, Vec::new(), false, false));
            };

            let older_sql = format!(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND id < ?2{source_clause}
                 ORDER BY id DESC LIMIT ?3"
            );
            let mut older_stmt = conn.prepare(&older_sql)?;
            let mut older: Vec<HistoryTurnRow> = older_stmt
                .query_map(params![uid, target_id, (before_count + 1) as i64], map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            let has_older = older.len() > before_count;
            older.truncate(before_count);
            older.reverse();

            let newer_sql = format!(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND id > ?2{source_clause}
                 ORDER BY id ASC LIMIT ?3"
            );
            let mut newer_stmt = conn.prepare(&newer_sql)?;
            let mut newer: Vec<HistoryTurnRow> = newer_stmt
                .query_map(params![uid, target_id, (after_count + 1) as i64], map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            let has_newer = newer.len() > after_count;
            newer.truncate(after_count);

            let mut combined = Vec::with_capacity(older.len() + 1 + newer.len());
            combined.extend(older);
            combined.push(target_row);
            combined.extend(newer);
            Ok((true, combined, has_older, has_newer))
        })
        .await
    }

    pub async fn get_mobile_history_search_batch(
        &self,
        user_id: &str,
        mobile_only: bool,
        role_filter: Option<&str>,
        before_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let uid = user_id.to_string();
        let role = role_filter.map(ToString::to_string);
        self.with_conn(move |conn| {
            let source_clause = if mobile_only {
                " AND json_valid(meta) = 1 AND json_extract(meta, '$.source') = 'mobile_chat'"
            } else {
                ""
            };
            let role_clause = if role.is_some() { " AND role = ?2" } else { "" };
            let before_clause = if before_id.is_some() {
                if role.is_some() { " AND id < ?3" } else { " AND id < ?2" }
            } else {
                ""
            };
            let limit_idx = 2 + usize::from(role.is_some()) + usize::from(before_id.is_some());
            let sql = format!(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1{source_clause}{role_clause}{before_clause}
                 ORDER BY id DESC LIMIT ?{limit_idx}"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = match (role, before_id) {
                (Some(r), Some(b)) => stmt
                    .query_map(params![uid, r, b, limit as i64], map_history_row)?
                    .collect::<Result<Vec<_>, _>>()?,
                (Some(r), None) => stmt
                    .query_map(params![uid, r, limit as i64], map_history_row)?
                    .collect::<Result<Vec<_>, _>>()?,
                (None, Some(b)) => stmt
                    .query_map(params![uid, b, limit as i64], map_history_row)?
                    .collect::<Result<Vec<_>, _>>()?,
                (None, None) => stmt
                    .query_map(params![uid, limit as i64], map_history_row)?
                    .collect::<Result<Vec<_>, _>>()?,
            };
            Ok(rows)
        })
        .await
    }

    // ---- Zero-Redis Auto-Summary Counters ----

    pub async fn advance_auto_summary_counter(
        &self,
        user_id: &str,
        increment: i64,
        ttl_ms: i64,
        now_ms: i64,
    ) -> Result<i64, StorageError> {
        let user_id = user_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT count, expires_at FROM auto_summary_counters WHERE user_id = ?1",
                    params![user_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let next_count = match current {
                Some((cnt, exp)) if exp > now_ms => cnt + increment,
                _ => increment,
            };
            let next_exp = now_ms + ttl_ms.max(1000);
            tx.execute(
                "INSERT INTO auto_summary_counters (user_id, count, expires_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(user_id) DO UPDATE SET count = excluded.count, expires_at = excluded.expires_at",
                params![user_id, next_count, next_exp],
            )?;
            tx.commit()?;
            Ok(next_count)
        })
        .await
    }

    pub async fn reset_auto_summary_counter(
        &self,
        user_id: &str,
        ttl_ms: i64,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let user_id = user_id.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO auto_summary_counters (user_id, count, expires_at)
                 VALUES (?1, 0, ?2)
                 ON CONFLICT(user_id) DO UPDATE SET count = 0, expires_at = excluded.expires_at",
                params![user_id, now_ms + ttl_ms.max(1000)],
            )?;
            Ok(())
        })
        .await
    }

    // ---- Zero-Redis Pending Actions ----

    pub async fn save_pending_action(&self, row: PendingActionRow) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM pending_actions WHERE expires_at <= ?1",
                params![row.created_at],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO pending_actions
                 (pending_id, user_id, group_id, action_type, risk_level, payload_json, created_at, expires_at, claimed_until)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    row.pending_id,
                    row.user_id,
                    row.group_id,
                    row.action_type,
                    row.risk_level,
                    row.payload_json,
                    row.created_at,
                    row.expires_at,
                    row.claimed_until
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn get_latest_pending_action(
        &self,
        user_id: &str,
        now_ms: i64,
    ) -> Result<Option<PendingActionRow>, StorageError> {
        let user_id = user_id.to_string();
        self.with_conn(move |conn| {
            let row = conn
                .query_row(
                    "SELECT pending_id, user_id, group_id, action_type, risk_level, payload_json, created_at, expires_at, claimed_until
                     FROM pending_actions
                     WHERE user_id = ?1 AND expires_at > ?2
                     ORDER BY created_at DESC LIMIT 1",
                    params![user_id, now_ms],
                    |r| {
                        Ok(PendingActionRow {
                            pending_id: r.get(0)?,
                            user_id: r.get(1)?,
                            group_id: r.get(2)?,
                            action_type: r.get(3)?,
                            risk_level: r.get(4)?,
                            payload_json: r.get(5)?,
                            created_at: r.get(6)?,
                            expires_at: r.get(7)?,
                            claimed_until: r.get(8)?,
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    /// Atomic compare-and-set claim replacing Redis `SET ... NX EX`.
    pub async fn claim_pending_action(
        &self,
        pending_id: &str,
        now_ms: i64,
        claim_ttl_ms: i64,
    ) -> Result<bool, StorageError> {
        let pending_id = pending_id.to_string();
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE pending_actions
                 SET claimed_until = ?1
                 WHERE pending_id = ?2 AND expires_at > ?3 AND (claimed_until IS NULL OR claimed_until <= ?3)",
                params![now_ms + claim_ttl_ms, pending_id, now_ms],
            )?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn clear_pending_action(&self, pending_id: &str) -> Result<(), StorageError> {
        let pending_id = pending_id.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM pending_actions WHERE pending_id = ?1", params![pending_id])?;
            Ok(())
        })
        .await
    }

    // ---- Optimistic-Locked Agent Tasks ----

    pub async fn create_agent_task(&self, input: NewAgentTask<'_>) -> Result<(), StorageError> {
        let task_id = input.task_id.to_string();
        let user_id = input.user_id.to_string();
        let group_id = input.group_id.map(ToString::to_string);
        let objective = input.objective.to_string();
        let risk_level = input.risk_level.to_string();
        let plan_json = input.plan_json.map(ToString::to_string);
        let scene_id = input.scene_id.map(ToString::to_string);
        self.with_conn(move |conn| {
            let now = db_utc_timestamp();
            conn.execute(
                "INSERT INTO agent_tasks
                 (task_id, user_id, group_id, objective, status, risk_level, plan_json, version, scene_id, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?6, 1, ?7, ?8, ?8)",
                params![task_id, user_id, group_id, objective, risk_level, plan_json, scene_id, now],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn update_agent_task_optimistic(
        &self,
        input: AgentTaskUpdate<'_>,
    ) -> Result<i64, StorageError> {
        let task_id = input.task_id.to_string();
        let expected_version = input.expected_version;
        let status = input.status.to_string();
        let risk_level = input.risk_level.to_string();
        let summary = input.summary.map(ToString::to_string);
        let last_observation = input.last_observation.map(ToString::to_string);
        let plan_json = input.plan_json.map(ToString::to_string);
        let current_step_id = input.current_step_id.map(ToString::to_string);
        self.with_conn(move |conn| {
            let now = db_utc_timestamp();
            let completed_at = matches!(status.as_str(), "completed" | "blocked" | "cancelled")
                .then(|| now.clone());
            let goal_phase = match status.as_str() {
                "completed" => "complete",
                "blocked" | "failed" | "cancelled" => "blocked",
                "waiting" => "paused",
                _ => "active",
            };
            // Enforce optimistic version check AND refuse overwriting terminal states with a different status
            let changed = conn.execute(
                "UPDATE agent_tasks
                 SET status = ?1, risk_level = ?2, summary = ?3, last_observation = ?4,
                     plan_json = ?5, current_step_id = ?6, version = version + 1,
                     updated_at = ?7, completed_at = COALESCE(?8, completed_at),
                     goal_phase = ?11
                 WHERE task_id = ?9 AND version = ?10
                   AND (status NOT IN ('completed', 'blocked', 'cancelled') OR status = ?1)",
                params![
                    status,
                    risk_level,
                    summary,
                    last_observation,
                    plan_json,
                    current_step_id,
                    now,
                    completed_at,
                    task_id,
                    expected_version,
                    goal_phase
                ],
            )?;
            if changed == 0 {
                return Err(StorageError::OptimisticLockConflict { task_id });
            }
            Ok(expected_version + 1)
        })
        .await
    }

    // ---- Outbound Delivery States (Idempotency) ----

    pub async fn upsert_delivery_state(&self, row: DeliveryStateRow) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            let result_json = if row.result_json.len() > 20_000 {
                String::new()
            } else {
                row.result_json
            };
            let error: String = row.error.chars().take(2000).collect();
            conn.execute(
                "INSERT INTO outbound_delivery_states
                 (delivery_key, status, result_json, error, created_at, updated_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(delivery_key) DO UPDATE SET
                   status = excluded.status,
                   result_json = excluded.result_json,
                   error = excluded.error,
                   updated_at = excluded.updated_at,
                   expires_at = excluded.expires_at",
                params![
                    row.delivery_key,
                    row.status,
                    result_json,
                    error,
                    row.created_at,
                    row.updated_at,
                    row.expires_at
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_delivery_state(
        &self,
        delivery_key: &str,
    ) -> Result<Option<DeliveryStateRow>, StorageError> {
        let key = delivery_key.to_string();
        self.with_conn(move |conn| {
            let row = conn
                .query_row(
                    "SELECT delivery_key, status, result_json, error, created_at, updated_at, expires_at
                     FROM outbound_delivery_states WHERE delivery_key = ?1",
                    params![key],
                    |r| {
                        Ok(DeliveryStateRow {
                            delivery_key: r.get(0)?,
                            status: r.get(1)?,
                            result_json: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                            error: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                            created_at: r.get(4)?,
                            updated_at: r.get(5)?,
                            expires_at: r.get(6)?,
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    // ---- Zero-Redis Group Join Requests & Member Joins ----

    pub async fn save_group_join_request(
        &self,
        row: GroupJoinRequestRow,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO group_join_requests
                 (group_id, user_id, flag, sub_type, source, comment, nickname, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    row.group_id,
                    row.user_id,
                    row.flag,
                    row.sub_type,
                    row.source,
                    row.comment,
                    row.nickname,
                    row.created_at,
                    row.expires_at
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn record_group_member_join(
        &self,
        row: GroupMemberJoinRow,
    ) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO group_member_joins
                 (group_id, user_id, operator_id, nickname, join_time_ms, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    row.group_id,
                    row.user_id,
                    row.operator_id,
                    row.nickname,
                    row.join_time_ms,
                    row.expires_at
                ],
            )?;
            Ok(())
        })
        .await
    }

    // ---- M2: Vector Indexing, Summary Scheduler, Profile & Agent Step Accessors ----

    pub async fn get_user_profile_row(
        &self,
        user_id: &str,
    ) -> Result<Option<UserProfileRow>, StorageError> {
        let uid = user_id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT user_id, info, COALESCE(last_updated, '') FROM user_profiles WHERE user_id = ?1",
                params![uid],
                |r| {
                    Ok(UserProfileRow {
                        user_id: r.get(0)?,
                        info: r.get(1)?,
                        last_updated: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(StorageError::from)
        })
        .await
    }

    pub async fn delete_user_profile(&self, user_id: &str) -> Result<bool, StorageError> {
        let uid = user_id.to_string();
        self.with_conn(move |conn| {
            let changed = conn.execute("DELETE FROM user_profiles WHERE user_id = ?1", params![uid])?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn get_latest_summary_cache(
        &self,
        user_id: &str,
    ) -> Result<Option<SummaryCacheRow>, StorageError> {
        let uid = user_id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, user_id, content, date_str, base_checkpoint_date, COALESCE(created_at, '')
                 FROM summary_cache
                 WHERE user_id = ?1
                 ORDER BY date_str DESC, id DESC LIMIT 1",
                params![uid],
                |r| {
                    Ok(SummaryCacheRow {
                        id: r.get(0)?,
                        user_id: r.get(1)?,
                        content: r.get(2)?,
                        date_str: r.get(3)?,
                        base_checkpoint_date: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(StorageError::from)
        })
        .await
    }

    pub async fn get_conversation_history_by_date(
        &self,
        user_id: &str,
        date_str: &str,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let uid = user_id.to_string();
        let date = date_str.to_string();
        self.with_conn(move |conn| {
            let sql = format!(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND date_str = ?2 AND {SQL_EXCLUDE_DRAW_ONLY}
                 ORDER BY id ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(params![uid, date], map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_conversation_history_by_date_range(
        &self,
        user_id: &str,
        after_date_exclusive: Option<&str>,
        up_to_date_inclusive: Option<&str>,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let uid = user_id.to_string();
        let after = after_date_exclusive.map(ToString::to_string);
        let up_to = up_to_date_inclusive.map(ToString::to_string);
        self.with_conn(move |conn| {
            let mut sql = format!(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND {SQL_EXCLUDE_DRAW_ONLY}"
            );
            let mut p: Vec<rusqlite::types::Value> = vec![uid.into()];
            if let Some(a) = after {
                sql.push_str(&format!(" AND date_str > ?{}", p.len() + 1));
                p.push(a.into());
            }
            if let Some(u) = up_to {
                sql.push_str(&format!(" AND date_str <= ?{}", p.len() + 1));
                p.push(u.into());
            }
            sql.push_str(" ORDER BY id ASC");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(p), map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_all_user_ids_by_date_range(
        &self,
        start_date_inclusive: Option<&str>,
        end_date_inclusive: Option<&str>,
    ) -> Result<Vec<String>, StorageError> {
        let start = start_date_inclusive.map(ToString::to_string);
        let end = end_date_inclusive.map(ToString::to_string);
        self.with_conn(move |conn| {
            let mut sql = format!(
                "SELECT DISTINCT user_id FROM user_histories WHERE {SQL_EXCLUDE_DRAW_ONLY}"
            );
            let mut p: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(s) = start {
                sql.push_str(&format!(" AND date_str >= ?{}", p.len() + 1));
                p.push(s.into());
            }
            if let Some(e) = end {
                sql.push_str(&format!(" AND date_str <= ?{}", p.len() + 1));
                p.push(e.into());
            }
            sql.push_str(" ORDER BY user_id ASC");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(p), |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_agent_step(
        &self,
        task_id: &str,
        step_index: i64,
        step_type: &str,
        tool_name: Option<&str>,
        tool_args: &str,
        status: &str,
        content: Option<&str>,
    ) -> Result<i64, StorageError> {
        let tid = task_id.to_string();
        let stype = step_type.to_string();
        let tname = tool_name.map(ToString::to_string);
        let targs = tool_args.to_string();
        let stat = status.to_string();
        let body = content.map(ToString::to_string);
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO agent_steps
                 (task_id, step_index, step_type, tool_name, tool_args, status, content, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![tid, step_index.max(1), stype, tname, targs, stat, body, db_utc_timestamp()],
            )?;
            Ok(conn.last_insert_rowid())
        })
        .await
    }

    pub async fn get_active_agent_task(
        &self,
        user_id: &str,
        group_id: Option<&str>,
    ) -> Result<Option<AgentTaskRow>, StorageError> {
        let uid = user_id.to_string();
        let gid = group_id.map(ToString::to_string).filter(|s| !s.is_empty());
        self.with_conn(move |conn| {
            let row = if let Some(g) = gid {
                conn.query_row(
                    "SELECT task_id, user_id, group_id, objective, status, COALESCE(risk_level, 'low'),
                            summary, last_observation, plan_json, current_step_id, version, scene_id,
                            COALESCE(created_at, ''), COALESCE(updated_at, ''), completed_at,
                            COALESCE(goal_phase, 'active'), COALESCE(rounds_started, 0),
                            COALESCE(max_goal_rounds, 6), COALESCE(trigger_source, 'user'),
                            blocked_reason_code, blocked_reason_message, checkpoint_messages_json
                     FROM agent_tasks
                     WHERE user_id = ?1 AND group_id = ?2 AND status IN ('active', 'waiting')
                     ORDER BY updated_at DESC, rowid DESC LIMIT 1",
                    params![uid, g],
                    map_agent_task_row,
                )
                .optional()?
            } else {
                conn.query_row(
                    "SELECT task_id, user_id, group_id, objective, status, COALESCE(risk_level, 'low'),
                            summary, last_observation, plan_json, current_step_id, version, scene_id,
                            COALESCE(created_at, ''), COALESCE(updated_at, ''), completed_at,
                            COALESCE(goal_phase, 'active'), COALESCE(rounds_started, 0),
                            COALESCE(max_goal_rounds, 6), COALESCE(trigger_source, 'user'),
                            blocked_reason_code, blocked_reason_message, checkpoint_messages_json
                     FROM agent_tasks
                     WHERE user_id = ?1 AND status IN ('active', 'waiting')
                     ORDER BY updated_at DESC, rowid DESC LIMIT 1",
                    params![uid],
                    map_agent_task_row,
                )
                .optional()?
            };
            Ok(row)
        })
        .await
    }

    // ---- Stage D.1: Recoverable Goal State Machine ----

    pub async fn create_goal_task(&self, input: GoalTaskCreate<'_>) -> Result<(), StorageError> {
        let task_id = input.task_id.to_string();
        let user_id = input.user_id.to_string();
        let group_id = input.group_id.map(ToString::to_string);
        let objective = input.objective.to_string();
        let risk_level = input.risk_level.to_string();
        let max_goal_rounds = input.max_goal_rounds.clamp(1, 50);
        let trigger_source = input.trigger_source.to_string();
        let plan_json = input.plan_json.map(ToString::to_string);
        let scene_id = input.scene_id.map(ToString::to_string);
        self.with_conn(move |conn| {
            let now = db_utc_timestamp();
            conn.execute(
                "INSERT INTO agent_tasks
                 (task_id, user_id, group_id, objective, status, risk_level, plan_json, version, scene_id,
                  goal_phase, rounds_started, max_goal_rounds, trigger_source, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?6, 1, ?7, 'active', 0, ?8, ?9, ?10, ?10)",
                params![
                    task_id,
                    user_id,
                    group_id,
                    objective,
                    risk_level,
                    plan_json,
                    scene_id,
                    max_goal_rounds,
                    trigger_source,
                    now
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_agent_task(&self, task_id: &str) -> Result<Option<AgentTaskRow>, StorageError> {
        let tid = task_id.to_string();
        self.with_conn(move |conn| {
            let row = conn
                .query_row(
                    "SELECT task_id, user_id, group_id, objective, status, COALESCE(risk_level, 'low'),
                            summary, last_observation, plan_json, current_step_id, version, scene_id,
                            COALESCE(created_at, ''), COALESCE(updated_at, ''), completed_at,
                            COALESCE(goal_phase, 'active'), COALESCE(rounds_started, 0),
                            COALESCE(max_goal_rounds, 6), COALESCE(trigger_source, 'user'),
                            blocked_reason_code, blocked_reason_message, checkpoint_messages_json
                     FROM agent_tasks
                     WHERE task_id = ?1",
                    params![tid],
                    map_agent_task_row,
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    pub async fn list_goal_tasks(
        &self,
        user_id: Option<&str>,
        phase_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentTaskRow>, StorageError> {
        let uid = user_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let phase = phase_filter
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let cap = limit.clamp(1, 100) as i64;
        self.with_conn(move |conn| {
            let mut clauses: Vec<String> = Vec::new();
            let mut vals: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(u) = uid {
                clauses.push(format!("user_id = ?{}", vals.len() + 1));
                vals.push(u.into());
            }
            if let Some(p) = phase {
                clauses.push(format!("COALESCE(goal_phase, 'active') = ?{}", vals.len() + 1));
                vals.push(p.into());
            }
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", clauses.join(" AND "))
            };
            let sql = format!(
                "SELECT task_id, user_id, group_id, objective, status, COALESCE(risk_level, 'low'),
                        summary, last_observation, plan_json, current_step_id, version, scene_id,
                        COALESCE(created_at, ''), COALESCE(updated_at, ''), completed_at,
                        COALESCE(goal_phase, 'active'), COALESCE(rounds_started, 0),
                        COALESCE(max_goal_rounds, 6), COALESCE(trigger_source, 'user'),
                        blocked_reason_code, blocked_reason_message, checkpoint_messages_json
                 FROM agent_tasks
                 {where_sql}
                 ORDER BY updated_at DESC, rowid DESC
                 LIMIT ?{}",
                vals.len() + 1
            );
            vals.push(cap.into());
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(vals), map_agent_task_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn transition_goal_task_cas(
        &self,
        input: GoalTaskTransition<'_>,
    ) -> Result<i64, StorageError> {
        let task_id = input.task_id.to_string();
        let expected_version = input.expected_version;
        let goal_phase = input.goal_phase.to_string();
        let status = match goal_phase.as_str() {
            "complete" => "completed",
            "blocked" => "blocked",
            "paused" => "waiting",
            _ => "active",
        }
        .to_string();
        let rounds_started = input.rounds_started.max(0);
        let summary = input.summary.map(ToString::to_string);
        let last_observation = input.last_observation.map(ToString::to_string);
        let blocked_code = input.blocked_reason_code.map(ToString::to_string);
        let blocked_msg = input.blocked_reason_message.map(ToString::to_string);
        let checkpoint_json = input.checkpoint_messages_json.map(ToString::to_string);
        let plan_json = input.plan_json.map(ToString::to_string);
        self.with_conn(move |conn| {
            let now = db_utc_timestamp();
            let completed_at = matches!(goal_phase.as_str(), "complete" | "blocked")
                .then(|| now.clone());
            let changed = conn.execute(
                "UPDATE agent_tasks
                 SET status = ?1, goal_phase = ?2, rounds_started = ?3,
                     summary = COALESCE(?4, summary),
                     last_observation = COALESCE(?5, last_observation),
                     blocked_reason_code = ?6,
                     blocked_reason_message = ?7,
                     checkpoint_messages_json = COALESCE(?8, checkpoint_messages_json),
                     plan_json = COALESCE(?9, plan_json),
                     version = version + 1,
                     updated_at = ?10,
                     completed_at = COALESCE(?11, completed_at)
                 WHERE task_id = ?12 AND version = ?13
                   AND (goal_phase != 'complete' OR ?2 = 'complete')",
                params![
                    status,
                    goal_phase,
                    rounds_started,
                    summary,
                    last_observation,
                    blocked_code,
                    blocked_msg,
                    checkpoint_json,
                    plan_json,
                    now,
                    completed_at,
                    task_id,
                    expected_version
                ],
            )?;
            if changed == 0 {
                return Err(StorageError::OptimisticLockConflict { task_id });
            }
            Ok(expected_version + 1)
        })
        .await
    }

    /// On server startup, transition any stale `active` tasks to `paused` with
    /// `blocked_reason_code = 'server_restarted'` so side-effectful turns are never
    /// silently replayed without admin confirmation.
    pub async fn pause_stale_active_goals_on_startup(&self) -> Result<Vec<AgentTaskRow>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT task_id, user_id, group_id, objective, status, COALESCE(risk_level, 'low'),
                        summary, last_observation, plan_json, current_step_id, version, scene_id,
                        COALESCE(created_at, ''), COALESCE(updated_at, ''), completed_at,
                        COALESCE(goal_phase, 'active'), COALESCE(rounds_started, 0),
                        COALESCE(max_goal_rounds, 6), COALESCE(trigger_source, 'user'),
                        blocked_reason_code, blocked_reason_message, checkpoint_messages_json
                 FROM agent_tasks
                 WHERE status = 'active' AND COALESCE(goal_phase, 'active') = 'active'",
            )?;
            let rows: Vec<AgentTaskRow> = stmt
                .query_map([], map_agent_task_row)?
                .collect::<Result<_, _>>()?;
            let now = db_utc_timestamp();
            for row in &rows {
                let _ = conn.execute(
                    "UPDATE agent_tasks
                     SET status = 'waiting',
                         goal_phase = 'paused',
                         blocked_reason_code = 'server_restarted',
                         blocked_reason_message = '服务端已重启，任务已安全暂停，请确认后手动续跑或关闭',
                         version = version + 1,
                         updated_at = ?1
                     WHERE task_id = ?2 AND version = ?3",
                    params![now, row.task_id, row.version],
                );
            }
            Ok(rows)
        })
        .await
    }

    // ---- Stage D.3: Generic Host Scheduled Tasks ----

    pub async fn create_scheduled_task(&self, input: NewScheduledTask) -> Result<(), StorageError> {
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO scheduled_tasks
                 (schedule_id, owner_user_id, name, prompt, rule_kind, rule_expr, timezone,
                  enabled, read_only, next_run_ms, last_run_ms, run_count, receipts_json,
                  created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, 0, '[]', ?11, ?11)",
                params![
                    input.schedule_id,
                    input.owner_user_id,
                    input.name,
                    input.prompt,
                    input.rule_kind,
                    input.rule_expr,
                    input.timezone,
                    i32::from(input.enabled),
                    i32::from(input.read_only),
                    input.next_run_ms,
                    input.now_ms,
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_scheduled_task(
        &self,
        schedule_id: &str,
    ) -> Result<Option<ScheduledTaskRow>, StorageError> {
        let sid = schedule_id.to_string();
        self.with_conn(move |conn| {
            let row = conn
                .query_row(
                    "SELECT schedule_id, owner_user_id, name, prompt, rule_kind, rule_expr, timezone,
                            enabled, read_only, next_run_ms, last_run_ms, run_count, receipts_json,
                            created_at_ms, updated_at_ms
                     FROM scheduled_tasks WHERE schedule_id = ?1",
                    params![sid],
                    map_scheduled_task_row,
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    pub async fn list_scheduled_tasks(
        &self,
        owner_user_id: Option<&str>,
    ) -> Result<Vec<ScheduledTaskRow>, StorageError> {
        let owner = owner_user_id.map(ToString::to_string);
        self.with_conn(move |conn| {
            let mut rows = Vec::new();
            if let Some(uid) = owner {
                let mut stmt = conn.prepare(
                    "SELECT schedule_id, owner_user_id, name, prompt, rule_kind, rule_expr, timezone,
                            enabled, read_only, next_run_ms, last_run_ms, run_count, receipts_json,
                            created_at_ms, updated_at_ms
                     FROM scheduled_tasks
                     WHERE owner_user_id = ?1
                     ORDER BY created_at_ms DESC",
                )?;
                for r in stmt.query_map(params![uid], map_scheduled_task_row)? {
                    rows.push(r?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT schedule_id, owner_user_id, name, prompt, rule_kind, rule_expr, timezone,
                            enabled, read_only, next_run_ms, last_run_ms, run_count, receipts_json,
                            created_at_ms, updated_at_ms
                     FROM scheduled_tasks
                     ORDER BY created_at_ms DESC",
                )?;
                for r in stmt.query_map([], map_scheduled_task_row)? {
                    rows.push(r?);
                }
            }
            Ok(rows)
        })
        .await
    }

    pub async fn list_due_scheduled_tasks(&self, now_ms: i64) -> Result<Vec<ScheduledTaskRow>, StorageError> {
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT schedule_id, owner_user_id, name, prompt, rule_kind, rule_expr, timezone,
                        enabled, read_only, next_run_ms, last_run_ms, run_count, receipts_json,
                        created_at_ms, updated_at_ms
                 FROM scheduled_tasks
                 WHERE enabled = 1 AND next_run_ms IS NOT NULL AND next_run_ms <= ?1
                 ORDER BY next_run_ms ASC",
            )?;
            let rows = stmt
                .query_map(params![now_ms], map_scheduled_task_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_scheduled_task(
        &self,
        schedule_id: &str,
        name: Option<&str>,
        prompt: Option<&str>,
        rule_kind: Option<&str>,
        rule_expr: Option<&str>,
        timezone: Option<&str>,
        enabled: Option<bool>,
        read_only: Option<bool>,
        next_run_ms: Option<Option<i64>>,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        let sid = schedule_id.to_string();
        let name = name.map(ToString::to_string);
        let prompt = prompt.map(ToString::to_string);
        let rule_kind = rule_kind.map(ToString::to_string);
        let rule_expr = rule_expr.map(ToString::to_string);
        let timezone = timezone.map(ToString::to_string);
        let enabled_int = enabled.map(i32::from);
        let ro_int = read_only.map(i32::from);
        self.with_conn(move |conn| {
            let existing: Option<ScheduledTaskRow> = conn
                .query_row(
                    "SELECT schedule_id, owner_user_id, name, prompt, rule_kind, rule_expr, timezone,
                            enabled, read_only, next_run_ms, last_run_ms, run_count, receipts_json,
                            created_at_ms, updated_at_ms
                     FROM scheduled_tasks WHERE schedule_id = ?1",
                    params![sid],
                    map_scheduled_task_row,
                )
                .optional()?;
            let Some(cur) = existing else {
                return Ok(false);
            };
            let final_next = match next_run_ms {
                Some(v) => v,
                None => cur.next_run_ms,
            };
            let changed = conn.execute(
                "UPDATE scheduled_tasks
                 SET name = ?1, prompt = ?2, rule_kind = ?3, rule_expr = ?4, timezone = ?5,
                     enabled = ?6, read_only = ?7, next_run_ms = ?8, updated_at_ms = ?9
                 WHERE schedule_id = ?10",
                params![
                    name.unwrap_or(cur.name),
                    prompt.unwrap_or(cur.prompt),
                    rule_kind.unwrap_or(cur.rule_kind),
                    rule_expr.unwrap_or(cur.rule_expr),
                    timezone.unwrap_or(cur.timezone),
                    enabled_int.unwrap_or(i32::from(cur.enabled)),
                    ro_int.unwrap_or(i32::from(cur.read_only)),
                    final_next,
                    now_ms,
                    cur.schedule_id,
                ],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn record_scheduled_task_delivery(
        &self,
        schedule_id: &str,
        run_ms: i64,
        next_run_ms: Option<i64>,
        enabled_after: bool,
        receipt: Value,
    ) -> Result<bool, StorageError> {
        let sid = schedule_id.to_string();
        self.with_conn(move |conn| {
            let cur_receipts: Option<String> = conn
                .query_row(
                    "SELECT receipts_json FROM scheduled_tasks WHERE schedule_id = ?1",
                    params![sid],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(raw) = cur_receipts else {
                return Ok(false);
            };
            let mut list: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
            list.push(receipt);
            if list.len() > 50 {
                let drop_n = list.len() - 50;
                list.drain(0..drop_n);
            }
            let updated_json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            let changed = conn.execute(
                "UPDATE scheduled_tasks
                 SET last_run_ms = ?1, next_run_ms = ?2, enabled = ?3,
                     run_count = run_count + 1, receipts_json = ?4, updated_at_ms = ?1
                 WHERE schedule_id = ?5",
                params![run_ms, next_run_ms, i32::from(enabled_after), updated_json, sid],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn delete_scheduled_task(&self, schedule_id: &str) -> Result<bool, StorageError> {
        let sid = schedule_id.to_string();
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "DELETE FROM scheduled_tasks WHERE schedule_id = ?1",
                params![sid],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    // ---- Stage D.6: Approval-Gated Episodic Lessons ----

    pub async fn propose_episodic_lesson(
        &self,
        input: NewEpisodicLesson<'_>,
    ) -> Result<i64, StorageError> {
        let domain = input.domain.trim().to_string();
        let trigger_pattern = input.trigger_pattern.trim().to_string();
        let lesson_text = input.lesson_text.trim().to_string();
        let evidence_event_id = input.evidence_event_id;
        self.with_conn(move |conn| {
            let now_ms = Utc::now().timestamp_millis();
            conn.execute(
                "INSERT INTO episodic_lessons
                 (domain, trigger_pattern, lesson_text, evidence_event_id, status, hit_count, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 'proposed', 0, ?5, ?5)",
                params![domain, trigger_pattern, lesson_text, evidence_event_id, now_ms],
            )?;
            Ok(conn.last_insert_rowid())
        })
        .await
    }

    pub async fn set_episodic_lesson_status(
        &self,
        id: i64,
        status: &str,
        reviewed_by: Option<&str>,
    ) -> Result<bool, StorageError> {
        let normalized = match status.trim().to_ascii_lowercase().as_str() {
            "approved" => "approved",
            "rejected" => "rejected",
            "retired" => "retired",
            _ => "proposed",
        }
        .to_string();
        let reviewer = reviewed_by.map(ToString::to_string);
        self.with_conn(move |conn| {
            let now_ms = Utc::now().timestamp_millis();
            let changed = conn.execute(
                "UPDATE episodic_lessons
                 SET status = ?1, reviewed_by = COALESCE(?2, reviewed_by), updated_at_ms = ?3
                 WHERE id = ?4",
                params![normalized, reviewer, now_ms, id],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    /// Recall ONLY `approved` episodic lessons matching optional domain/query tokens.
    pub async fn recall_approved_episodic_lessons(
        &self,
        domain: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<EpisodicLessonRow>, StorageError> {
        let dom = domain.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let q_lower = query.trim().to_ascii_lowercase();
        let cap = limit.clamp(1, 50);
        self.with_conn(move |conn| {
            let mut stmt = if dom.is_some() {
                conn.prepare(
                    "SELECT id, domain, trigger_pattern, lesson_text, evidence_event_id,
                            status, hit_count, reviewed_by, created_at_ms, updated_at_ms
                     FROM episodic_lessons
                     WHERE status = 'approved' AND domain = ?1
                     ORDER BY hit_count DESC, updated_at_ms DESC",
                )?
            } else {
                conn.prepare(
                    "SELECT id, domain, trigger_pattern, lesson_text, evidence_event_id,
                            status, hit_count, reviewed_by, created_at_ms, updated_at_ms
                     FROM episodic_lessons
                     WHERE status = 'approved'
                     ORDER BY hit_count DESC, updated_at_ms DESC",
                )?
            };
            let all: Vec<EpisodicLessonRow> = if let Some(d) = dom {
                stmt.query_map(params![d], map_episodic_lesson_row)?
                    .collect::<Result<_, _>>()?
            } else {
                stmt.query_map([], map_episodic_lesson_row)?
                    .collect::<Result<_, _>>()?
            };
            let matched: Vec<EpisodicLessonRow> = if q_lower.is_empty() {
                all.into_iter().take(cap).collect()
            } else {
                all.into_iter()
                    .filter(|row| {
                        let pat = row.trigger_pattern.to_ascii_lowercase();
                        let txt = row.lesson_text.to_ascii_lowercase();
                        let dom_l = row.domain.to_ascii_lowercase();
                        if !pat.is_empty() && (q_lower.contains(&pat) || pat.contains(&q_lower)) {
                            return true;
                        }
                        if pat
                            .split([',', '，', '|', ';', '；', '\n', '\t', ' '])
                            .map(str::trim)
                            .filter(|tok| tok.chars().count() >= 2)
                            .any(|tok| q_lower.contains(tok))
                        {
                            return true;
                        }
                        if !dom_l.is_empty() && dom_l.chars().count() >= 2 && q_lower.contains(&dom_l) {
                            return true;
                        }
                        q_lower.chars().count() >= 2 && txt.contains(&q_lower)
                    })
                    .take(cap)
                    .collect()
            };
            for row in &matched {
                let _ = conn.execute(
                    "UPDATE episodic_lessons SET hit_count = hit_count + 1 WHERE id = ?1",
                    params![row.id],
                );
            }
            Ok(matched)
        })
        .await
    }

    pub async fn list_episodic_lessons(
        &self,
        status_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EpisodicLessonRow>, StorageError> {
        let sf = status_filter.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let cap = limit.clamp(1, 200) as i64;
        self.with_conn(move |conn| {
            let rows = if let Some(st) = sf {
                let mut stmt = conn.prepare(
                    "SELECT id, domain, trigger_pattern, lesson_text, evidence_event_id,
                            status, hit_count, reviewed_by, created_at_ms, updated_at_ms
                     FROM episodic_lessons
                     WHERE status = ?1
                     ORDER BY updated_at_ms DESC LIMIT ?2",
                )?;
                stmt.query_map(params![st, cap], map_episodic_lesson_row)?
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                let mut stmt = conn.prepare(
                    "SELECT id, domain, trigger_pattern, lesson_text, evidence_event_id,
                            status, hit_count, reviewed_by, created_at_ms, updated_at_ms
                     FROM episodic_lessons
                     ORDER BY updated_at_ms DESC LIMIT ?1",
                )?;
                stmt.query_map(params![cap], map_episodic_lesson_row)?
                    .collect::<Result<Vec<_>, _>>()?
            };
            Ok(rows)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn save_group_message_log(
        &self,
        group_id: &str,
        message_id: &str,
        seq: Option<&str>,
        user_id: &str,
        nickname: &str,
        normalized_text: &str,
        image_meta: &Value,
        image_summary: Option<&str>,
        is_command: bool,
        is_bot: bool,
    ) -> Result<Option<i64>, StorageError> {
        let gid = group_id.to_string();
        let mid = message_id.to_string();
        let sq = seq.map(ToString::to_string);
        let uid = user_id.to_string();
        let nick = nickname.to_string();
        let text = normalized_text.to_string();
        let imeta = serde_json::to_string(image_meta)?;
        let isum = image_summary.map(ToString::to_string);
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "INSERT OR IGNORE INTO group_message_logs
                 (group_id, message_id, seq, user_id, nickname, normalized_text, image_meta, image_summary, is_command, is_bot, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    gid,
                    mid,
                    sq,
                    uid,
                    nick,
                    text,
                    imeta,
                    isum,
                    i32::from(is_command),
                    i32::from(is_bot),
                    db_utc_timestamp()
                ],
            )?;
            Ok((changed > 0).then(|| conn.last_insert_rowid()))
        })
        .await
    }

    pub async fn get_vector_source_counts(&self) -> Result<VectorSourceCounts, StorageError> {
        self.with_conn(|conn| {
            let query_pair = |table: &str| -> rusqlite::Result<VectorSourceCount> {
                let sql = format!("SELECT COUNT(*), COALESCE(MAX(id), 0) FROM {table}");
                conn.query_row(&sql, [], |r| {
                    Ok(VectorSourceCount {
                        count: r.get(0)?,
                        max_id: r.get(1)?,
                    })
                })
            };
            let profile_count: i64 =
                conn.query_row("SELECT COUNT(*) FROM user_profiles", [], |r| r.get(0))?;
            Ok(VectorSourceCounts {
                user_histories: query_pair("user_histories")?,
                group_message_logs: query_pair("group_message_logs")?,
                memory_checkpoints: query_pair("memory_checkpoints")?,
                summary_cache: query_pair("summary_cache")?,
                user_profiles: VectorSourceCount { count: profile_count, max_id: 0 },
            })
        })
        .await
    }

    pub async fn get_vector_history_rows_after(
        &self,
        last_id: i64,
        limit: usize,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let lim = limit.max(1) as i64;
        let lid = last_id.max(0);
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE id > ?1
                 ORDER BY id ASC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![lid, lim], map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_vector_history_rows_by_user_date(
        &self,
        user_id: &str,
        date_str: &str,
    ) -> Result<Vec<HistoryTurnRow>, StorageError> {
        let uid = user_id.to_string();
        let date = date_str.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, user_id, role, parts, meta, created_at, date_str
                 FROM user_histories
                 WHERE user_id = ?1 AND date_str = ?2
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map(params![uid, date], map_history_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_vector_group_message_rows_after(
        &self,
        last_id: i64,
        limit: usize,
    ) -> Result<Vec<GroupMessageRow>, StorageError> {
        let lim = limit.max(1) as i64;
        let lid = last_id.max(0);
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, group_id, message_id, seq, user_id, COALESCE(nickname, ''),
                        normalized_text, COALESCE(image_meta, '[]'), COALESCE(image_summary, ''),
                        COALESCE(is_command, 0), COALESCE(is_bot, 0), COALESCE(created_at, '')
                 FROM group_message_logs
                 WHERE id > ?1
                 ORDER BY id ASC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![lid, lim], |r| {
                    let imeta_raw: String = r.get(7)?;
                    Ok(GroupMessageRow {
                        id: r.get(0)?,
                        group_id: r.get(1)?,
                        message_id: r.get(2)?,
                        seq: r.get(3)?,
                        user_id: r.get(4)?,
                        nickname: r.get(5)?,
                        normalized_text: r.get(6)?,
                        image_meta: serde_json::from_str(&imeta_raw)
                            .unwrap_or_else(|_| Value::Array(Vec::new())),
                        image_summary: r.get(8)?,
                        is_command: r.get::<_, i64>(9)? != 0,
                        is_bot: r.get::<_, i64>(10)? != 0,
                        created_at: r.get(11)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_vector_checkpoint_rows_after(
        &self,
        last_id: i64,
        limit: usize,
    ) -> Result<Vec<CheckpointRow>, StorageError> {
        let lim = limit.max(1) as i64;
        let lid = last_id.max(0);
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, user_id, content, date_str, COALESCE(message_count, 0),
                        COALESCE(checkpoint_type, 'incremental'), COALESCE(created_at, '')
                 FROM memory_checkpoints
                 WHERE id > ?1
                 ORDER BY id ASC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![lid, lim], |r| {
                    Ok(CheckpointRow {
                        id: r.get(0)?,
                        user_id: r.get(1)?,
                        content: r.get(2)?,
                        date_str: r.get(3)?,
                        message_count: r.get(4)?,
                        checkpoint_type: r.get(5)?,
                        created_at: r.get(6)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_vector_summary_rows_after(
        &self,
        last_id: i64,
        limit: usize,
    ) -> Result<Vec<SummaryCacheRow>, StorageError> {
        let lim = limit.max(1) as i64;
        let lid = last_id.max(0);
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, user_id, content, date_str, base_checkpoint_date, COALESCE(created_at, '')
                 FROM summary_cache
                 WHERE id > ?1
                 ORDER BY id ASC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![lid, lim], |r| {
                    Ok(SummaryCacheRow {
                        id: r.get(0)?,
                        user_id: r.get(1)?,
                        content: r.get(2)?,
                        date_str: r.get(3)?,
                        base_checkpoint_date: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_vector_profile_rows(&self) -> Result<Vec<UserProfileRow>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT user_id, info, COALESCE(last_updated, '')
                 FROM user_profiles
                 ORDER BY user_id ASC",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(UserProfileRow {
                        user_id: r.get(0)?,
                        info: r.get(1)?,
                        last_updated: r.get(2)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_all_user_ids(&self) -> Result<Vec<String>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT user_id FROM user_histories ORDER BY user_id ASC",
            )?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn get_full_checkpoint_by_date(
        &self,
        user_id: &str,
        date_str: &str,
    ) -> Result<Option<(String, String)>, StorageError> {
        let uid = user_id.to_string();
        let date = date_str.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT date_str, content FROM memory_checkpoints
                 WHERE user_id = ?1 AND date_str = ?2 AND checkpoint_type = 'full'
                 ORDER BY id DESC LIMIT 1",
                params![uid, date],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(StorageError::from)
        })
        .await
    }

    pub async fn get_summary_caches_after(
        &self,
        user_id: &str,
        after_date: Option<&str>,
    ) -> Result<Vec<SummaryCacheRow>, StorageError> {
        let uid = user_id.to_string();
        let after = after_date.map(ToString::to_string);
        self.with_conn(move |conn| {
            let mut rows = Vec::new();
            if let Some(after_d) = after {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, content, date_str, base_checkpoint_date, COALESCE(created_at, '')
                     FROM summary_cache
                     WHERE user_id = ?1 AND date_str > ?2
                     ORDER BY date_str ASC, id ASC",
                )?;
                for r in stmt.query_map(params![uid, after_d], |r| {
                    Ok(SummaryCacheRow {
                        id: r.get(0)?,
                        user_id: r.get(1)?,
                        content: r.get(2)?,
                        date_str: r.get(3)?,
                        base_checkpoint_date: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                })? {
                    rows.push(r?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, content, date_str, base_checkpoint_date, COALESCE(created_at, '')
                     FROM summary_cache
                     WHERE user_id = ?1
                     ORDER BY date_str ASC, id ASC",
                )?;
                for r in stmt.query_map(params![uid], |r| {
                    Ok(SummaryCacheRow {
                        id: r.get(0)?,
                        user_id: r.get(1)?,
                        content: r.get(2)?,
                        date_str: r.get(3)?,
                        base_checkpoint_date: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                })? {
                    rows.push(r?);
                }
            }
            Ok(rows)
        })
        .await
    }

    pub async fn get_group_message_logs(
        &self,
        group_id: Option<&str>,
        user_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<GroupMessageRow>, StorageError> {
        let gid = group_id.map(ToString::to_string);
        let uid = user_id.map(ToString::to_string);
        let lim = limit.clamp(1, 500) as i64;
        self.with_conn(move |conn| {
            let mut sql = String::from(
                "SELECT id, group_id, message_id, seq, user_id, COALESCE(nickname, ''),
                        normalized_text, COALESCE(image_meta, '[]'), COALESCE(image_summary, ''),
                        COALESCE(is_command, 0), COALESCE(is_bot, 0), COALESCE(created_at, '')
                 FROM group_message_logs WHERE 1=1",
            );
            let mut binds: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(g) = gid {
                sql.push_str(" AND group_id = ?");
                binds.push(rusqlite::types::Value::Text(g));
            }
            if let Some(u) = uid {
                sql.push_str(" AND user_id = ?");
                binds.push(rusqlite::types::Value::Text(u));
            }
            sql.push_str(" ORDER BY id DESC LIMIT ?");
            binds.push(rusqlite::types::Value::Integer(lim));

            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt
                .query_map(rusqlite::params_from_iter(binds), |r| {
                    let imeta_raw: String = r.get(7)?;
                    Ok(GroupMessageRow {
                        id: r.get(0)?,
                        group_id: r.get(1)?,
                        message_id: r.get(2)?,
                        seq: r.get(3)?,
                        user_id: r.get(4)?,
                        nickname: r.get(5)?,
                        normalized_text: r.get(6)?,
                        image_meta: serde_json::from_str(&imeta_raw)
                            .unwrap_or_else(|_| Value::Array(Vec::new())),
                        image_summary: r.get(8)?,
                        is_command: r.get::<_, i64>(9)? != 0,
                        is_bot: r.get::<_, i64>(10)? != 0,
                        created_at: r.get(11)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.reverse();
            Ok(rows)
        })
        .await
    }

    // ---- M3: Channel Direct Logs, Outbound Forwards, Aliases, Join Requests & Resets ----

    #[allow(clippy::too_many_arguments)]
    pub async fn save_direct_message_log(
        &self,
        user_id: &str,
        group_id: Option<&str>,
        scope_type: &str,
        message_id: &str,
        seq: Option<i64>,
        nickname: &str,
        normalized_text: &str,
        image_meta: &Value,
    ) -> Result<(), StorageError> {
        let uid = user_id.to_string();
        let gid = group_id.map(ToString::to_string);
        let stype = scope_type.to_string();
        let mid = message_id.to_string();
        let nick = nickname.to_string();
        let text = normalized_text.to_string();
        let imeta = serde_json::to_string(image_meta)?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO direct_message_logs
                 (user_id, group_id, scope_type, message_id, seq, nickname, normalized_text, image_meta, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![uid, gid, stype, mid, seq, nick, text, imeta, db_utc_timestamp()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn save_outbound_forward_message(
        &self,
        group_id: &str,
        message_id: &str,
        nodes_json: &str,
        normalized_text: &str,
        image_meta: &Value,
    ) -> Result<(), StorageError> {
        let gid = group_id.to_string();
        let mid = message_id.to_string();
        let nodes = nodes_json.to_string();
        let text = normalized_text.to_string();
        let imeta = serde_json::to_string(image_meta)?;
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO outbound_forward_messages
                 (group_id, message_id, nodes_json, normalized_text, image_meta, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![gid, mid, nodes, text, imeta, db_utc_timestamp()],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_outbound_forward_message(
        &self,
        group_id: &str,
        message_id: &str,
    ) -> Result<Option<OutboundForwardRow>, StorageError> {
        let gid = group_id.to_string();
        let mid = message_id.to_string();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, group_id, message_id, nodes_json, normalized_text, COALESCE(image_meta, '[]'), COALESCE(created_at, '')
                 FROM outbound_forward_messages WHERE group_id = ?1 AND message_id = ?2",
                params![gid, mid],
                |r| {
                    let imeta_raw: String = r.get(5)?;
                    Ok(OutboundForwardRow {
                        id: r.get(0)?,
                        group_id: r.get(1)?,
                        message_id: r.get(2)?,
                        nodes_json: r.get(3)?,
                        normalized_text: r.get(4)?,
                        image_meta: serde_json::from_str(&imeta_raw)
                            .unwrap_or_else(|_| Value::Array(Vec::new())),
                        created_at: r.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(StorageError::from)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn save_group_member_alias(
        &self,
        group_id: &str,
        target_user_id: &str,
        alias: &str,
        source_user_id: &str,
        source_nickname: &str,
        note: &str,
        is_joke: bool,
        confidence: f64,
    ) -> Result<(), StorageError> {
        let gid = group_id.to_string();
        let tid = target_user_id.to_string();
        let al = alias.to_string();
        let suid = source_user_id.to_string();
        let snick = source_nickname.to_string();
        let n = note.to_string();
        self.with_conn(move |conn| {
            let now = db_utc_timestamp();
            conn.execute(
                "INSERT INTO group_member_aliases
                 (group_id, target_user_id, alias, source_user_id, source_nickname, note, is_joke, confidence, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
                 ON CONFLICT(group_id, target_user_id, alias) DO UPDATE SET
                   source_user_id = excluded.source_user_id,
                   source_nickname = excluded.source_nickname,
                   note = excluded.note,
                   is_joke = excluded.is_joke,
                   confidence = MAX(group_member_aliases.confidence, excluded.confidence),
                   updated_at = excluded.updated_at",
                params![gid, tid, al, suid, snick, n, i64::from(is_joke), confidence, now],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_group_member_aliases(
        &self,
        group_id: &str,
        target_user_ids: &[String],
        limit: usize,
    ) -> Result<Vec<GroupMemberAliasRow>, StorageError> {
        let gid = group_id.to_string();
        let tids = target_user_ids.to_vec();
        let lim = limit.clamp(1, 200) as i64;
        self.with_conn(move |conn| {
            let mut sql = String::from(
                "SELECT id, group_id, target_user_id, alias, COALESCE(source_user_id, ''),
                        COALESCE(source_nickname, ''), COALESCE(note, ''), COALESCE(is_joke, 0),
                        COALESCE(confidence, 0.5), COALESCE(created_at, ''), COALESCE(updated_at, '')
                 FROM group_member_aliases WHERE group_id = ?",
            );
            let mut binds: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(gid)];
            if !tids.is_empty() {
                let placeholders: Vec<&str> = tids.iter().map(|_| "?").collect();
                sql.push_str(&format!(" AND target_user_id IN ({})", placeholders.join(",")));
                for t in tids {
                    binds.push(rusqlite::types::Value::Text(t));
                }
            }
            sql.push_str(" ORDER BY updated_at DESC, id DESC LIMIT ?");
            binds.push(rusqlite::types::Value::Integer(lim));
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(binds), |r| {
                    Ok(GroupMemberAliasRow {
                        id: r.get(0)?,
                        group_id: r.get(1)?,
                        target_user_id: r.get(2)?,
                        alias: r.get(3)?,
                        source_user_id: r.get(4)?,
                        source_nickname: r.get(5)?,
                        note: r.get(6)?,
                        is_joke: r.get::<_, i64>(7)? != 0,
                        confidence: r.get(8)?,
                        created_at: r.get(9)?,
                        updated_at: r.get(10)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn delete_group_member_alias(
        &self,
        group_id: &str,
        target_user_id: &str,
        alias: Option<&str>,
    ) -> Result<usize, StorageError> {
        let gid = group_id.to_string();
        let tid = target_user_id.to_string();
        let al = alias.map(ToString::to_string);
        self.with_conn(move |conn| {
            let changed = if let Some(a) = al {
                conn.execute(
                    "DELETE FROM group_member_aliases WHERE group_id = ?1 AND target_user_id = ?2 AND alias = ?3",
                    params![gid, tid, a],
                )?
            } else {
                conn.execute(
                    "DELETE FROM group_member_aliases WHERE group_id = ?1 AND target_user_id = ?2",
                    params![gid, tid],
                )?
            };
            Ok(changed)
        })
        .await
    }

    pub async fn get_group_join_requests(
        &self,
        group_id: Option<&str>,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<GroupJoinRequestRow>, StorageError> {
        let gid = group_id.map(ToString::to_string);
        let lim = limit.clamp(1, 200) as i64;
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM group_join_requests WHERE expires_at <= ?1", params![now_ms])?;
            let (sql, binds): (&str, Vec<rusqlite::types::Value>) = if let Some(g) = gid {
                (
                    "SELECT group_id, user_id, flag, sub_type, source, comment, nickname, created_at, expires_at
                     FROM group_join_requests WHERE group_id = ?1 AND expires_at > ?2
                     ORDER BY created_at DESC LIMIT ?3",
                    vec![g.into(), now_ms.into(), lim.into()],
                )
            } else {
                (
                    "SELECT group_id, user_id, flag, sub_type, source, comment, nickname, created_at, expires_at
                     FROM group_join_requests WHERE expires_at > ?1
                     ORDER BY created_at DESC LIMIT ?2",
                    vec![now_ms.into(), lim.into()],
                )
            };
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(binds), |r| {
                    Ok(GroupJoinRequestRow {
                        group_id: r.get(0)?,
                        user_id: r.get(1)?,
                        flag: r.get(2)?,
                        sub_type: r.get(3)?,
                        source: r.get(4)?,
                        comment: r.get(5)?,
                        nickname: r.get(6)?,
                        created_at: r.get(7)?,
                        expires_at: r.get(8)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn delete_group_join_request(&self, flag: &str) -> Result<usize, StorageError> {
        let fl = flag.to_string();
        self.with_conn(move |conn| {
            let changed = conn.execute("DELETE FROM group_join_requests WHERE flag = ?1", params![fl])?;
            Ok(changed)
        })
        .await
    }

    pub async fn get_group_member_joins(
        &self,
        group_id: &str,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<GroupMemberJoinRow>, StorageError> {
        let gid = group_id.to_string();
        let lim = limit.clamp(1, 500) as i64;
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM group_member_joins WHERE expires_at <= ?1", params![now_ms])?;
            let mut stmt = conn.prepare(
                "SELECT group_id, user_id, operator_id, nickname, join_time_ms, expires_at
                 FROM group_member_joins
                 WHERE group_id = ?1 AND expires_at > ?2
                 ORDER BY join_time_ms DESC LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![gid, now_ms, lim], |r| {
                    Ok(GroupMemberJoinRow {
                        group_id: r.get(0)?,
                        user_id: r.get(1)?,
                        operator_id: r.get(2)?,
                        nickname: r.get(3)?,
                        join_time_ms: r.get(4)?,
                        expires_at: r.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn update_group_message_image_summary(
        &self,
        group_id: &str,
        message_id: &str,
        image_summary: &str,
    ) -> Result<bool, StorageError> {
        let gid = group_id.to_string();
        let mid = message_id.to_string();
        let summary = image_summary.to_string();
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE group_message_logs SET image_summary = ?1 WHERE group_id = ?2 AND message_id = ?3",
                params![summary, gid, mid],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn clear_user_memory(&self, user_id: &str) -> Result<usize, StorageError> {
        let uid = user_id.to_string();
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let h = tx.execute("DELETE FROM user_histories WHERE user_id = ?1", params![uid])?;
            tx.execute("DELETE FROM memory_checkpoints WHERE user_id = ?1", params![uid])?;
            tx.execute("DELETE FROM summary_cache WHERE user_id = ?1", params![uid])?;
            tx.execute("DELETE FROM user_profiles WHERE user_id = ?1", params![uid])?;
            tx.execute("DELETE FROM auto_summary_counters WHERE user_id = ?1", params![uid])?;
            tx.commit()?;
            Ok(h)
        })
        .await
    }
}

fn map_agent_task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentTaskRow> {
    Ok(AgentTaskRow {
        task_id: r.get(0)?,
        user_id: r.get(1)?,
        group_id: r.get(2)?,
        objective: r.get(3)?,
        status: r.get(4)?,
        risk_level: r.get(5)?,
        summary: r.get(6)?,
        last_observation: r.get(7)?,
        plan_json: r.get(8)?,
        current_step_id: r.get(9)?,
        version: r.get(10)?,
        scene_id: r.get(11)?,
        created_at: r.get(12)?,
        updated_at: r.get(13)?,
        completed_at: r.get(14)?,
        goal_phase: r.get(15).unwrap_or_else(|_| "active".to_string()),
        rounds_started: r.get(16).unwrap_or(0),
        max_goal_rounds: r.get(17).unwrap_or(6),
        trigger_source: r.get(18).unwrap_or_else(|_| "user".to_string()),
        blocked_reason_code: r.get(19).ok().flatten(),
        blocked_reason_message: r.get(20).ok().flatten(),
        checkpoint_messages_json: r.get(21).ok().flatten(),
    })
}

fn map_scheduled_task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledTaskRow> {
    Ok(ScheduledTaskRow {
        schedule_id: r.get(0)?,
        owner_user_id: r.get(1)?,
        name: r.get(2)?,
        prompt: r.get(3)?,
        rule_kind: r.get(4)?,
        rule_expr: r.get(5)?,
        timezone: r.get(6)?,
        enabled: r.get::<_, i32>(7)? != 0,
        read_only: r.get::<_, i32>(8)? != 0,
        next_run_ms: r.get(9)?,
        last_run_ms: r.get(10)?,
        run_count: r.get(11)?,
        receipts_json: r.get(12)?,
        created_at_ms: r.get(13)?,
        updated_at_ms: r.get(14)?,
    })
}

fn map_episodic_lesson_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EpisodicLessonRow> {
    Ok(EpisodicLessonRow {
        id: r.get(0)?,
        domain: r.get(1)?,
        trigger_pattern: r.get(2)?,
        lesson_text: r.get(3)?,
        evidence_event_id: r.get(4)?,
        status: r.get(5)?,
        hit_count: r.get(6)?,
        reviewed_by: r.get(7)?,
        created_at_ms: r.get(8)?,
        updated_at_ms: r.get(9)?,
    })
}

fn strip_inline_data(parts: &Value) -> Value {
    match parts {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .filter_map(|p| {
                    if let Some(obj) = p.as_object()
                        && (obj.contains_key("inline_data") || obj.contains_key("inlineData"))
                    {
                        return None;
                    }
                    Some(p.clone())
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn map_history_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryTurnRow> {
    let parts_raw: String = row.get(3)?;
    let meta_raw: String = row.get(4)?;
    Ok(HistoryTurnRow {
        id: row.get(0)?,
        user_id: row.get(1)?,
        role: row.get(2)?,
        parts: serde_json::from_str(&parts_raw).unwrap_or_else(|_| Value::Array(Vec::new())),
        meta: serde_json::from_str(&meta_raw).unwrap_or_else(|_| Value::Object(Default::default())),
        created_at: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
        date_str: row.get(6)?,
    })
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool, rusqlite::Error> {
    let found: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![name],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    col: &str,
    definition: &str,
) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    if !cols.iter().any(|c| c == col) {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {definition}"), [])?;
    }
    Ok(())
}

fn detect_user_histories_created_at_offset(
    conn: &Connection,
) -> Result<CreatedAtOffset, rusqlite::Error> {
    let mut stmt = conn.prepare("PRAGMA table_info(user_histories)")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == "created_at" {
            let dflt: String = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            let lower = dflt.to_ascii_lowercase();
            if lower.contains("+8 hours") || lower.contains("+ 8 hours") {
                return Ok(CreatedAtOffset::Plus08);
            }
        }
    }
    Ok(CreatedAtOffset::Utc)
}

fn init_an0_tables(conn: &mut Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_checkpoints (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id TEXT NOT NULL,
            content TEXT NOT NULL,
            date_str TEXT NOT NULL,
            message_count INTEGER DEFAULT 0,
            checkpoint_type TEXT DEFAULT 'incremental',
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(user_id, date_str)
        );
        CREATE INDEX IF NOT EXISTS idx_checkpoints_user_date ON memory_checkpoints(user_id, date_str);

        CREATE TABLE IF NOT EXISTS summary_cache (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id TEXT NOT NULL,
            content TEXT NOT NULL,
            date_str TEXT NOT NULL,
            base_checkpoint_date TEXT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(user_id, date_str)
        );
        CREATE INDEX IF NOT EXISTS idx_summary_user_date ON summary_cache(user_id, date_str);

        CREATE TABLE IF NOT EXISTS group_message_logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            group_id TEXT NOT NULL,
            message_id TEXT,
            seq TEXT,
            user_id TEXT NOT NULL,
            nickname TEXT,
            normalized_text TEXT NOT NULL,
            image_meta TEXT,
            image_summary TEXT,
            is_command BOOLEAN DEFAULT 0,
            is_bot BOOLEAN DEFAULT 0,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(group_id, message_id)
        );
        CREATE INDEX IF NOT EXISTS idx_group_logs_group_created ON group_message_logs(group_id, created_at);
        CREATE INDEX IF NOT EXISTS idx_group_logs_group_user    ON group_message_logs(group_id, user_id);
        CREATE INDEX IF NOT EXISTS idx_group_logs_user_created  ON group_message_logs(user_id, created_at);
        CREATE INDEX IF NOT EXISTS idx_group_logs_created       ON group_message_logs(created_at);
        CREATE INDEX IF NOT EXISTS idx_group_logs_user_recent   ON group_message_logs(user_id, id);
        CREATE INDEX IF NOT EXISTS idx_group_logs_group_recent  ON group_message_logs(group_id, id);

        CREATE TABLE IF NOT EXISTS direct_message_logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id TEXT NOT NULL,
            group_id TEXT,
            scope_type TEXT NOT NULL DEFAULT 'friend',
            message_id TEXT NOT NULL,
            seq TEXT,
            nickname TEXT,
            normalized_text TEXT NOT NULL,
            image_meta TEXT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(scope_type, user_id, message_id)
        );
        CREATE INDEX IF NOT EXISTS idx_direct_logs_user_created ON direct_message_logs(user_id, created_at);
        CREATE INDEX IF NOT EXISTS idx_direct_logs_scope_group  ON direct_message_logs(scope_type, group_id, created_at);

        CREATE TABLE IF NOT EXISTS outbound_forward_messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            group_id TEXT NOT NULL,
            message_id TEXT NOT NULL,
            nodes_json TEXT NOT NULL,
            normalized_text TEXT,
            image_meta TEXT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(group_id, message_id)
        );
        CREATE INDEX IF NOT EXISTS idx_outbound_forward_group_message ON outbound_forward_messages(group_id, message_id);
        CREATE INDEX IF NOT EXISTS idx_outbound_forward_created       ON outbound_forward_messages(created_at);

        CREATE TABLE IF NOT EXISTS outbound_delivery_states (
            delivery_key TEXT PRIMARY KEY,
            status TEXT NOT NULL,
            result_json TEXT,
            error TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_outbound_delivery_expires        ON outbound_delivery_states(expires_at);
        CREATE INDEX IF NOT EXISTS idx_outbound_delivery_status_updated ON outbound_delivery_states(status, updated_at);

        CREATE TABLE IF NOT EXISTS group_member_aliases (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            group_id TEXT NOT NULL,
            target_user_id TEXT NOT NULL,
            alias TEXT NOT NULL,
            source_user_id TEXT,
            source_nickname TEXT,
            note TEXT,
            is_joke BOOLEAN DEFAULT 1,
            confidence REAL DEFAULT 0.6,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(group_id, target_user_id, alias)
        );
        CREATE INDEX IF NOT EXISTS idx_group_aliases_group_target ON group_member_aliases(group_id, target_user_id);
        CREATE INDEX IF NOT EXISTS idx_group_aliases_group_alias  ON group_member_aliases(group_id, alias);

        CREATE TABLE IF NOT EXISTS user_profiles (
            user_id TEXT PRIMARY KEY,
            info TEXT NOT NULL,
            last_updated DATETIME DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS agent_tasks (
            task_id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            group_id TEXT,
            objective TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'active',
            risk_level TEXT DEFAULT 'low',
            summary TEXT,
            last_observation TEXT,
            plan_json TEXT,
            current_step_id TEXT,
            version INTEGER NOT NULL DEFAULT 1,
            scene_id TEXT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            completed_at DATETIME
        );
        CREATE INDEX IF NOT EXISTS idx_agent_tasks_user_status  ON agent_tasks(user_id, status, updated_at);
        CREATE INDEX IF NOT EXISTS idx_agent_tasks_group_status ON agent_tasks(group_id, status, updated_at);

        CREATE TABLE IF NOT EXISTS agent_steps (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id TEXT NOT NULL,
            step_index INTEGER NOT NULL,
            step_type TEXT NOT NULL,
            tool_name TEXT,
            tool_args TEXT,
            status TEXT NOT NULL DEFAULT 'ok',
            content TEXT,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY(task_id) REFERENCES agent_tasks(task_id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_agent_steps_task ON agent_steps(task_id, step_index, id);

        CREATE TABLE IF NOT EXISTS migration_status (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            json_migrated BOOLEAN DEFAULT 0,
            checkpoints_migrated BOOLEAN DEFAULT 0,
            summary_migrated BOOLEAN DEFAULT 0,
            migration_time DATETIME
        );

        -- 4 lightweight zero-Redis state tables
        CREATE TABLE IF NOT EXISTS auto_summary_counters (
            user_id TEXT PRIMARY KEY,
            count INTEGER NOT NULL DEFAULT 0,
            expires_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS pending_actions (
            pending_id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            group_id TEXT,
            action_type TEXT NOT NULL,
            risk_level TEXT NOT NULL DEFAULT 'low',
            payload_json TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            claimed_until INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_pending_actions_user_exp ON pending_actions(user_id, expires_at);

        CREATE TABLE IF NOT EXISTS group_join_requests (
            group_id TEXT NOT NULL,
            user_id TEXT NOT NULL,
            flag TEXT NOT NULL,
            sub_type TEXT NOT NULL DEFAULT 'add',
            source TEXT NOT NULL DEFAULT 'qq',
            comment TEXT NOT NULL DEFAULT '',
            nickname TEXT,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            PRIMARY KEY(group_id, user_id, flag)
        );
        CREATE INDEX IF NOT EXISTS idx_group_join_req_exp ON group_join_requests(group_id, expires_at);

        CREATE TABLE IF NOT EXISTS group_member_joins (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            group_id TEXT NOT NULL,
            user_id TEXT NOT NULL,
            operator_id TEXT,
            nickname TEXT,
            join_time_ms INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_group_member_joins_group ON group_member_joins(group_id, join_time_ms DESC);",
    )?;

    // Legacy table/column upgrades matching utils/database.js
    add_column_if_missing(conn, "memory_checkpoints", "checkpoint_type", "TEXT DEFAULT 'incremental'")?;
    conn.execute("UPDATE memory_checkpoints SET checkpoint_type = 'incremental' WHERE checkpoint_type IS NULL", [])?;
    add_column_if_missing(conn, "memory_checkpoints", "message_count", "INTEGER DEFAULT 0")?;
    add_column_if_missing(conn, "summary_cache", "base_checkpoint_date", "TEXT")?;
    add_column_if_missing(conn, "group_message_logs", "image_summary", "TEXT")?;
    add_column_if_missing(conn, "agent_tasks", "plan_json", "TEXT")?;
    add_column_if_missing(conn, "agent_tasks", "current_step_id", "TEXT")?;
    add_column_if_missing(conn, "agent_tasks", "version", "INTEGER NOT NULL DEFAULT 1")?;
    add_column_if_missing(conn, "agent_tasks", "scene_id", "TEXT")?;
    // Stage D.1: Recoverable Goal state machine columns
    add_column_if_missing(conn, "agent_tasks", "goal_phase", "TEXT NOT NULL DEFAULT 'active'")?;
    add_column_if_missing(conn, "agent_tasks", "rounds_started", "INTEGER NOT NULL DEFAULT 0")?;
    add_column_if_missing(conn, "agent_tasks", "max_goal_rounds", "INTEGER NOT NULL DEFAULT 6")?;
    add_column_if_missing(conn, "agent_tasks", "trigger_source", "TEXT NOT NULL DEFAULT 'user'")?;
    add_column_if_missing(conn, "agent_tasks", "blocked_reason_code", "TEXT")?;
    add_column_if_missing(conn, "agent_tasks", "blocked_reason_message", "TEXT")?;
    add_column_if_missing(conn, "agent_tasks", "checkpoint_messages_json", "TEXT")?;
    // Backfill legacy terminal rows whose default `goal_phase` stayed `'active'` on column migration,
    // so startup recovery never corrupts completed/failed/cancelled historical tasks.
    conn.execute_batch(
        "UPDATE agent_tasks SET goal_phase = 'complete' WHERE status = 'completed' AND goal_phase = 'active';
         UPDATE agent_tasks SET goal_phase = 'blocked' WHERE status IN ('failed', 'cancelled') AND goal_phase = 'active';
         UPDATE agent_tasks SET goal_phase = 'paused' WHERE status = 'waiting' AND goal_phase = 'active';",
    )?;

    // Stage D.3: Generic host scheduled_tasks table
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS scheduled_tasks (
            schedule_id TEXT PRIMARY KEY,
            owner_user_id TEXT NOT NULL,
            name TEXT NOT NULL,
            prompt TEXT NOT NULL,
            rule_kind TEXT NOT NULL,
            rule_expr TEXT NOT NULL,
            timezone TEXT NOT NULL DEFAULT 'Asia/Shanghai',
            enabled INTEGER NOT NULL DEFAULT 1,
            read_only INTEGER NOT NULL DEFAULT 1,
            next_run_ms INTEGER,
            last_run_ms INTEGER,
            run_count INTEGER NOT NULL DEFAULT 0,
            receipts_json TEXT NOT NULL DEFAULT '[]',
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_scheduled_tasks_due ON scheduled_tasks(enabled, next_run_ms);
        CREATE INDEX IF NOT EXISTS idx_scheduled_tasks_owner ON scheduled_tasks(owner_user_id, created_at_ms);

        -- Stage D.6: Approval-gated episodic lessons
        CREATE TABLE IF NOT EXISTS episodic_lessons (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            domain TEXT NOT NULL,
            trigger_pattern TEXT NOT NULL,
            lesson_text TEXT NOT NULL,
            evidence_event_id INTEGER,
            status TEXT NOT NULL DEFAULT 'proposed',
            hit_count INTEGER NOT NULL DEFAULT 0,
            reviewed_by TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_episodic_lessons_status_domain ON episodic_lessons(status, domain);",
    )?;

    let has_histories = table_exists(conn, "user_histories")?;
    let has_conversations = table_exists(conn, "conversations")?;
    if !has_histories && has_conversations {
        conn.execute("ALTER TABLE conversations RENAME TO user_histories", [])?;
    } else if !has_histories {
        conn.execute_batch(
            "CREATE TABLE user_histories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id TEXT NOT NULL,
                role TEXT NOT NULL,
                parts TEXT NOT NULL,
                meta TEXT NOT NULL DEFAULT '{}',
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                date_str TEXT NOT NULL
            );",
        )?;
    }
    add_column_if_missing(conn, "user_histories", "meta", "TEXT NOT NULL DEFAULT '{}'")?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_user_histories_user_date ON user_histories(user_id, date_str);
         CREATE INDEX IF NOT EXISTS idx_user_histories_user_id   ON user_histories(user_id);",
    )?;

    // FTS5 virtual tables for exact Chinese + code/error-code recall alongside vector search.
    // Phase V3-1: upgrade to `trigram` tokenizer, index extracted readable text for `user_histories`
    // (never raw JSON keys like `"text"`), and cover `memory_checkpoints`.
    let hist_fts_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'user_histories_fts'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let need_hist_fts_upgrade = hist_fts_sql
        .as_deref()
        .is_none_or(|s| !s.contains("trigram") || !s.contains("plain_text"));
    if need_hist_fts_upgrade {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS trg_user_histories_fts_ai;
             DROP TRIGGER IF EXISTS trg_user_histories_fts_ad;
             DROP TRIGGER IF EXISTS trg_user_histories_fts_au;
             DROP TABLE IF EXISTS user_histories_fts;
             CREATE VIRTUAL TABLE user_histories_fts USING fts5(
                 plain_text,
                 tokenize='trigram'
             );
             CREATE TRIGGER trg_user_histories_fts_ad AFTER DELETE ON user_histories BEGIN
                 DELETE FROM user_histories_fts WHERE rowid = old.id;
             END;",
        )?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut sel = tx.prepare(&format!(
                "SELECT id, parts FROM user_histories WHERE {SQL_EXCLUDE_DRAW_ONLY}"
            ))?;
            let mut ins = tx.prepare(
                "INSERT INTO user_histories_fts(rowid, plain_text) VALUES (?1, ?2)",
            )?;
            let mut rows = sel.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let parts: String = r.get(1)?;
                let plain = extract_readable_parts_text(&parts);
                if !plain.is_empty() {
                    let _ = ins.execute(params![id, plain]);
                }
            }
        }
        tx.commit()?;
    } else {
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS trg_user_histories_fts_ad AFTER DELETE ON user_histories BEGIN
                 DELETE FROM user_histories_fts WHERE rowid = old.id;
             END;",
        )?;
    }

    let sum_fts_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'summary_cache_fts'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let need_sum_fts_upgrade = sum_fts_sql.as_deref().is_none_or(|s| !s.contains("trigram"));
    if need_sum_fts_upgrade {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS trg_summary_cache_fts_ai;
             DROP TRIGGER IF EXISTS trg_summary_cache_fts_ad;
             DROP TRIGGER IF EXISTS trg_summary_cache_fts_au;
             DROP TABLE IF EXISTS summary_cache_fts;
             CREATE VIRTUAL TABLE summary_cache_fts USING fts5(
                 content,
                 content='summary_cache',
                 content_rowid='id',
                 tokenize='trigram'
             );
             CREATE TRIGGER trg_summary_cache_fts_ai AFTER INSERT ON summary_cache BEGIN
                 INSERT INTO summary_cache_fts(rowid, content) VALUES (new.id, new.content);
             END;
             CREATE TRIGGER trg_summary_cache_fts_ad AFTER DELETE ON summary_cache BEGIN
                 INSERT INTO summary_cache_fts(summary_cache_fts, rowid, content) VALUES ('delete', old.id, old.content);
             END;
             CREATE TRIGGER trg_summary_cache_fts_au AFTER UPDATE ON summary_cache BEGIN
                 INSERT INTO summary_cache_fts(summary_cache_fts, rowid, content) VALUES ('delete', old.id, old.content);
                 INSERT INTO summary_cache_fts(rowid, content) VALUES (new.id, new.content);
             END;",
        )?;
        let _ = conn.execute(
            "INSERT INTO summary_cache_fts(summary_cache_fts) VALUES('rebuild')",
            [],
        );
    }

    let ckpt_fts_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'memory_checkpoints_fts'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let need_ckpt_fts_upgrade = ckpt_fts_sql.as_deref().is_none_or(|s| !s.contains("trigram"));
    if need_ckpt_fts_upgrade {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS trg_memory_checkpoints_fts_ai;
             DROP TRIGGER IF EXISTS trg_memory_checkpoints_fts_ad;
             DROP TRIGGER IF EXISTS trg_memory_checkpoints_fts_au;
             DROP TABLE IF EXISTS memory_checkpoints_fts;
             CREATE VIRTUAL TABLE memory_checkpoints_fts USING fts5(
                 content,
                 content='memory_checkpoints',
                 content_rowid='id',
                 tokenize='trigram'
             );
             CREATE TRIGGER trg_memory_checkpoints_fts_ai AFTER INSERT ON memory_checkpoints BEGIN
                 INSERT INTO memory_checkpoints_fts(rowid, content) VALUES (new.id, new.content);
             END;
             CREATE TRIGGER trg_memory_checkpoints_fts_ad AFTER DELETE ON memory_checkpoints BEGIN
                 INSERT INTO memory_checkpoints_fts(memory_checkpoints_fts, rowid, content) VALUES ('delete', old.id, old.content);
             END;
             CREATE TRIGGER trg_memory_checkpoints_fts_au AFTER UPDATE ON memory_checkpoints BEGIN
                 INSERT INTO memory_checkpoints_fts(memory_checkpoints_fts, rowid, content) VALUES ('delete', old.id, old.content);
                 INSERT INTO memory_checkpoints_fts(rowid, content) VALUES (new.id, new.content);
             END;",
        )?;
        let _ = conn.execute(
            "INSERT INTO memory_checkpoints_fts(memory_checkpoints_fts) VALUES('rebuild')",
            [],
        );
    }

    let had_migration_row: bool = conn
        .query_row("SELECT 1 FROM migration_status WHERE id = 1", [], |_| Ok(true))
        .optional()?
        .unwrap_or(false);
    if !had_migration_row {
        conn.execute(
            "INSERT INTO migration_status (id, json_migrated, checkpoints_migrated, summary_migrated) VALUES (1, 0, 0, 0)",
            [],
        )?;
    } else {
        // Safe repair preserving valid post-midnight Beijing UTC timestamps (e.g. 16:30Z on next CST date_str)
        conn.execute(
            "UPDATE user_histories
             SET created_at = date_str || ' 12:00:00'
             WHERE created_at IS NULL
                OR (strftime('%Y-%m-%d', created_at) != date_str
                    AND strftime('%Y-%m-%d', datetime(created_at, '+8 hours')) != date_str)",
            [],
        )?;
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[tokio::test]
    async fn excludes_draw_only_from_context_and_preserves_on_save_and_detects_plus8_offset() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("an0.db");

        // Pre-create a legacy +8 hours table to verify offset detection
        {
            let raw = Connection::open(&db_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE user_histories (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    user_id TEXT NOT NULL,
                    role TEXT NOT NULL,
                    parts TEXT NOT NULL,
                    created_at DATETIME DEFAULT (datetime('now', '+8 hours')),
                    date_str TEXT NOT NULL
                );",
            )
            .unwrap();
        }

        let db = An0Db::open(&db_path).unwrap();
        assert_eq!(db.created_at_offset(), CreatedAtOffset::Plus08);

        db.append_conversation_turns(
            "u1",
            vec![
                HistoryTurnInput {
                    role: "user".into(),
                    parts: json!([{"text": "hi"}]),
                    meta: json!({"source": "mobile_chat"}),
                    date_str: Some("2026-12-31".into()),
                    created_at: None,
                },
                HistoryTurnInput {
                    role: "model".into(),
                    parts: json!([{"text": "[仅绘图结果]"}]),
                    meta: json!({"source": "mobile_chat", "draw_only": true}),
                    date_str: Some("2026-12-31".into()),
                    created_at: None,
                },
            ],
        )
        .await
        .unwrap();

        // Context excludes draw_only; mobile pagination includes draw_only
        assert_eq!(db.get_conversation_history("u1").await.unwrap().len(), 1);
        assert_eq!(db.get_user_message_count("u1").await.unwrap(), 1);
        assert_eq!(db.get_all_user_ids().await.unwrap(), vec!["u1".to_string()]);
        assert_eq!(db.get_mobile_history_rows("u1", true, None, None, 10).await.unwrap().len(), 2);

        // save_conversation_for_date without draw_only MUST preserve existing draw_only turn
        db.save_conversation_for_date(
            "u1",
            "2026-12-31",
            vec![HistoryTurnInput {
                role: "user".into(),
                parts: json!([{"text": "replaced"}]),
                meta: json!({"source": "mobile_chat"}),
                date_str: Some("2026-12-31".into()),
                created_at: None,
            }],
        )
        .await
        .unwrap();
        assert_eq!(db.get_mobile_history_rows("u1", true, None, None, 10).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn atomic_pending_action_claim_and_optimistic_agent_task_lock() {
        let dir = TempDir::new().unwrap();
        let db = An0Db::open(dir.path().join("an0.db")).unwrap();

        db.save_pending_action(PendingActionRow {
            pending_id: "p1".into(),
            user_id: "u1".into(),
            group_id: None,
            action_type: "shell_exec".into(),
            risk_level: "high".into(),
            payload_json: "{}".into(),
            created_at: 1000,
            expires_at: 181_000,
            claimed_until: None,
        })
        .await
        .unwrap();
        assert!(db.claim_pending_action("p1", 2000, 900_000).await.unwrap());
        assert!(!db.claim_pending_action("p1", 2001, 900_000).await.unwrap());

        db.create_agent_task(NewAgentTask {
            task_id: "t1",
            user_id: "u1",
            group_id: None,
            objective: "obj",
            risk_level: "low",
            plan_json: None,
            scene_id: None,
        })
        .await
        .unwrap();
        let v2 = db
            .update_agent_task_optimistic(AgentTaskUpdate {
                task_id: "t1",
                expected_version: 1,
                status: "completed",
                risk_level: "medium",
                summary: Some("done"),
                last_observation: None,
                plan_json: None,
                current_step_id: None,
            })
            .await
            .unwrap();
        assert_eq!(v2, 2);
        // Stale version conflict
        assert!(matches!(
            db.update_agent_task_optimistic(AgentTaskUpdate {
                task_id: "t1",
                expected_version: 1,
                status: "active",
                risk_level: "low",
                summary: None,
                last_observation: None,
                plan_json: None,
                current_step_id: None,
            })
            .await,
            Err(StorageError::OptimisticLockConflict { .. })
        ));
        // Even with latest version, terminal state `completed` refuses overwrite to `active`
        assert!(matches!(
            db.update_agent_task_optimistic(AgentTaskUpdate {
                task_id: "t1",
                expected_version: 2,
                status: "active",
                risk_level: "low",
                summary: None,
                last_observation: None,
                plan_json: None,
                current_step_id: None,
            })
            .await,
            Err(StorageError::OptimisticLockConflict { .. })
        ));
    }

    #[test]
    fn migrates_legacy_db_without_overwriting_existing() {
        let dir = TempDir::new().unwrap();
        let legacy = dir.path().join("ai_plugin.db");
        let target = dir.path().join("an0.db");
        fs::write(&legacy, b"legacy-bytes").unwrap();

        let res = migrate_legacy_database(&target, &[dir.path().to_path_buf()]).unwrap();
        assert!(res.migrated);
        assert_eq!(fs::read(&target).unwrap(), b"legacy-bytes");
        assert!(!legacy.exists());

        // Never overwrite existing target
        fs::write(&legacy, b"new-legacy").unwrap();
        let res2 = migrate_legacy_database(&target, &[dir.path().to_path_buf()]).unwrap();
        assert!(!res2.migrated);
        assert_eq!(fs::read(&target).unwrap(), b"legacy-bytes");
    }

    #[tokio::test]
    async fn episodic_lessons_only_recalls_approved_entries_and_tracks_hits() {
        let dir = TempDir::new().unwrap();
        let db = An0Db::open(dir.path().join("an0.db")).unwrap();

        let id_proposed = db
            .propose_episodic_lesson(NewEpisodicLesson {
                domain: "ops",
                trigger_pattern: "disk_full",
                lesson_text: "清理 /var/log 前先检查 journalctl 大小",
                evidence_event_id: Some(10),
            })
            .await
            .unwrap();
        let id_rejected = db
            .propose_episodic_lesson(NewEpisodicLesson {
                domain: "ops",
                trigger_pattern: "disk_full",
                lesson_text: "错误建议：直接删库",
                evidence_event_id: None,
            })
            .await
            .unwrap();

        // Proposed lessons must NOT be recalled before admin approval
        let before = db
            .recall_approved_episodic_lessons(Some("ops"), "disk_full", 5)
            .await
            .unwrap();
        assert!(before.is_empty());

        assert!(db.set_episodic_lesson_status(id_proposed, "approved", Some("admin")).await.unwrap());
        assert!(db.set_episodic_lesson_status(id_rejected, "rejected", Some("admin")).await.unwrap());

        let recalled = db
            .recall_approved_episodic_lessons(Some("ops"), "disk_full alert", 5)
            .await
            .unwrap();
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0].id, id_proposed);
        assert_eq!(recalled[0].reviewed_by.as_deref(), Some("admin"));

        // Second recall sees incremented hit_count
        let all_approved = db.list_episodic_lessons(Some("approved"), 10).await.unwrap();
        assert_eq!(all_approved[0].hit_count, 1);

        // Retiring removes it from recall
        assert!(db.set_episodic_lesson_status(id_proposed, "retired", Some("admin")).await.unwrap());
        let after_retire = db
            .recall_approved_episodic_lessons(Some("ops"), "disk_full", 5)
            .await
            .unwrap();
        assert!(after_retire.is_empty());
    }

    #[tokio::test]
    async fn startup_goal_recovery_does_not_corrupt_completed_legacy_tasks() {
        let dir = TempDir::new().unwrap();
        let db = An0Db::open(dir.path().join("an0.db")).unwrap();

        // Create and complete a legacy task via `create_agent_task` + `update_agent_task_optimistic`
        db.create_agent_task(NewAgentTask {
            task_id: "legacy-done",
            user_id: "u1",
            group_id: None,
            objective: "old completed task",
            risk_level: "low",
            plan_json: None,
            scene_id: None,
        })
        .await
        .unwrap();
        db.update_agent_task_optimistic(AgentTaskUpdate {
            task_id: "legacy-done",
            expected_version: 1,
            status: "completed",
            risk_level: "low",
            summary: Some("done"),
            last_observation: None,
            plan_json: None,
            current_step_id: None,
        })
        .await
        .unwrap();

        // Create a genuinely active Goal task
        db.create_goal_task(GoalTaskCreate {
            task_id: "active-goal",
            user_id: "u1",
            group_id: None,
            objective: "still running",
            risk_level: "low",
            max_goal_rounds: 6,
            trigger_source: "user",
            plan_json: None,
            scene_id: None,
        })
        .await
        .unwrap();

        let paused = db.pause_stale_active_goals_on_startup().await.unwrap();
        assert_eq!(paused.len(), 1);
        assert_eq!(paused[0].task_id, "active-goal");

        // Legacy completed task MUST stay completed and uncorrupted!
        let legacy = db.get_agent_task("legacy-done").await.unwrap().unwrap();
        assert_eq!(legacy.status, "completed");
        assert_eq!(legacy.goal_phase, "complete");
        assert!(legacy.blocked_reason_code.is_none());

        let active = db.get_agent_task("active-goal").await.unwrap().unwrap();
        assert_eq!(active.goal_phase, "paused");
        assert_eq!(active.blocked_reason_code.as_deref(), Some("server_restarted"));
    }
}
