use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use an0_observability::sanitize_log_text;
use chrono::{TimeZone, Utc};
use chrono_tz::Asia::Shanghai;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::broadcast;

use crate::an0_db::escape_like_pattern;

/// Sliding window for deduplicating repeated events with the same `dedup_key` (5 minutes).
pub const EVENT_DEDUP_WINDOW_MS: i64 = 5 * 60 * 1000;
/// Retention TTL for `info` events (14 days).
pub const EVENT_INFO_TTL_MS: i64 = 14 * 24 * 60 * 60 * 1000;
/// Retention TTL for `warn` / `error` / `critical` events (90 days).
pub const EVENT_ALERT_TTL_MS: i64 = 90 * 24 * 60 * 60 * 1000;
/// Minimum interval between automatic opportunistic prune passes (1 hour).
const AUTO_PRUNE_INTERVAL_MS: i64 = 60 * 60 * 1000;

const MAX_SUMMARY_CHARS: usize = 1000;
const MAX_PAYLOAD_CHARS: usize = 8192;
const MAX_DEDUP_KEY_CHARS: usize = 160;
const MAX_SOURCE_CHARS: usize = 80;
const MAX_QUERY_LIMIT: usize = 200;

#[derive(Debug, Error)]
pub enum EventStoreError {
    #[error("events.db I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("events.db SQLite error: {0}")]
    Sql(#[from] rusqlite::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventCategory {
    Auth,
    LlmFailover,
    RuntimeError,
    Vector,
    Scheduler,
    Channel,
    Security,
    System,
}

impl EventCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::LlmFailover => "llm_failover",
            Self::RuntimeError => "runtime_error",
            Self::Vector => "vector",
            Self::Scheduler => "scheduler",
            Self::Channel => "channel",
            Self::Security => "security",
            Self::System => "system",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auth" => Some(Self::Auth),
            "llm_failover" | "failover" | "llm" => Some(Self::LlmFailover),
            "runtime_error" | "runtime" | "error" => Some(Self::RuntimeError),
            "vector" => Some(Self::Vector),
            "scheduler" => Some(Self::Scheduler),
            "channel" => Some(Self::Channel),
            "security" => Some(Self::Security),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventSeverity {
    Info = 1,
    Warn = 2,
    Error = 3,
    Critical = 4,
}

impl EventSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }

    pub const fn rank(self) -> i64 {
        self as i64
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" | "err" => Some(Self::Error),
            "critical" | "crit" | "fatal" => Some(Self::Critical),
            _ => None,
        }
    }

    pub fn from_rank(rank: i64) -> Self {
        match rank {
            4.. => Self::Critical,
            3 => Self::Error,
            2 => Self::Warn,
            _ => Self::Info,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewSystemEvent {
    pub category: EventCategory,
    pub severity: EventSeverity,
    pub source: String,
    pub dedup_key: Option<String>,
    pub summary: String,
    pub payload: Option<Value>,
}

impl NewSystemEvent {
    pub fn new(
        category: EventCategory,
        severity: EventSeverity,
        source: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            category,
            severity,
            source: source.into(),
            dedup_key: None,
            summary: summary.into(),
            payload: None,
        }
    }

    pub fn with_dedup_key(mut self, key: impl Into<String>) -> Self {
        let k = key.into();
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            self.dedup_key = Some(truncate_chars(trimmed, MAX_DEDUP_KEY_CHARS));
        }
        self
    }

    pub fn with_payload(mut self, payload: Value) -> Self {
        self.payload = Some(payload);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemEventRow {
    pub id: i64,
    pub ts_ms: i64,
    pub last_ts_ms: i64,
    pub category: String,
    pub severity: String,
    pub source: String,
    pub dedup_key: Option<String>,
    pub count: i64,
    pub summary: String,
    pub payload_json: Option<String>,
    pub acked_at_ms: Option<i64>,
    pub acked_by: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct EventQuery {
    pub since_ms: Option<i64>,
    pub category: Option<EventCategory>,
    pub severity: Option<EventSeverity>,
    pub min_severity: Option<EventSeverity>,
    pub unacked_only: bool,
    pub keyword: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EventStats {
    pub total: i64,
    pub unacked_total: i64,
    pub unacked_alert_count: i64,
    pub by_category: BTreeMap<String, i64>,
    pub by_severity: BTreeMap<String, i64>,
}

#[derive(Debug, Clone)]
pub struct RecordOutcome {
    pub event: SystemEventRow,
    pub deduped: bool,
    pub severity_escalated: bool,
}

#[derive(Debug, Clone)]
pub struct BroadcastSystemEvent {
    pub event: SystemEventRow,
    pub unacked_alert_count: i64,
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn sanitize_and_cap(raw: &str, max_chars: usize) -> String {
    let cleaned = sanitize_log_text(raw);
    truncate_chars(cleaned.trim(), max_chars)
}

fn sanitize_payload(payload: Option<&Value>) -> Option<String> {
    let val = payload?;
    let serialized = serde_json::to_string(val).ok()?;
    let cleaned = sanitize_log_text(&serialized);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_chars(trimmed, MAX_PAYLOAD_CHARS))
    }
}

pub struct EventStore {
    path: PathBuf,
    conn: Mutex<Connection>,
}

impl EventStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, EventStoreError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let existed = path.exists();
        let conn = Connection::open(&path)?;
        #[cfg(unix)]
        if !existed {
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000_i64)?;
        init_schema(&conn)?;
        Ok(Self { path, conn: Mutex::new(conn) })
    }

    pub fn open_in_memory() -> Result<Self, EventStoreError> {
        let conn = Connection::open_in_memory()?;
        init_schema(&conn)?;
        Ok(Self { path: PathBuf::from(":memory:"), conn: Mutex::new(conn) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn record(&self, event: &NewSystemEvent) -> Result<RecordOutcome, EventStoreError> {
        self.record_at(event, Utc::now().timestamp_millis())
    }

    pub fn record_at(
        &self,
        event: &NewSystemEvent,
        now_ms: i64,
    ) -> Result<RecordOutcome, EventStoreError> {
        let source = sanitize_and_cap(&event.source, MAX_SOURCE_CHARS);
        let source = if source.is_empty() { "server".to_string() } else { source };
        let summary = sanitize_and_cap(&event.summary, MAX_SUMMARY_CHARS);
        let summary = if summary.is_empty() {
            format!("{} event", event.category.as_str())
        } else {
            summary
        };
        let payload_json = sanitize_payload(event.payload.as_ref());
        let dedup_key = event
            .dedup_key
            .as_deref()
            .map(|k| sanitize_and_cap(k, MAX_DEDUP_KEY_CHARS))
            .filter(|k| !k.is_empty());

        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(ref key) = dedup_key {
            let cutoff = now_ms.saturating_sub(EVENT_DEDUP_WINDOW_MS);
            let existing: Option<(i64, i64, i64)> = conn
                .query_row(
                    "SELECT id, severity_rank, count FROM system_events
                     WHERE dedup_key = ?1 AND acked_at_ms IS NULL AND last_ts_ms >= ?2
                     ORDER BY id DESC LIMIT 1",
                    params![key, cutoff],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;

            if let Some((existing_id, prev_rank, prev_count)) = existing {
                let new_rank = event.severity.rank().max(prev_rank);
                let new_sev = EventSeverity::from_rank(new_rank);
                let escalated = new_rank > prev_rank;
                let new_count = prev_count.saturating_add(1);
                conn.execute(
                    "UPDATE system_events
                     SET last_ts_ms = ?1,
                         severity = ?2,
                         severity_rank = ?3,
                         count = ?4,
                         summary = ?5,
                         payload_json = COALESCE(?6, payload_json)
                     WHERE id = ?7",
                    params![
                        now_ms,
                        new_sev.as_str(),
                        new_rank,
                        new_count,
                        summary,
                        payload_json,
                        existing_id
                    ],
                )?;
                let row = fetch_by_id_locked(&conn, existing_id)?;
                return Ok(RecordOutcome {
                    event: row,
                    deduped: true,
                    severity_escalated: escalated,
                });
            }
        }

        conn.execute(
            "INSERT INTO system_events
                (ts_ms, last_ts_ms, category, severity, severity_rank, source, dedup_key, count, summary, payload_json)
             VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8)",
            params![
                now_ms,
                event.category.as_str(),
                event.severity.as_str(),
                event.severity.rank(),
                source,
                dedup_key,
                summary,
                payload_json,
            ],
        )?;
        let id = conn.last_insert_rowid();
        let row = fetch_by_id_locked(&conn, id)?;
        Ok(RecordOutcome { event: row, deduped: false, severity_escalated: false })
    }

    pub fn query(&self, q: &EventQuery) -> Result<Vec<SystemEventRow>, EventStoreError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut clauses: Vec<String> = Vec::new();
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(since_ms) = q.since_ms {
            clauses.push("last_ts_ms >= ?".to_string());
            bind_values.push(rusqlite::types::Value::Integer(since_ms));
        }
        if let Some(cat) = q.category {
            clauses.push("category = ?".to_string());
            bind_values.push(rusqlite::types::Value::Text(cat.as_str().to_string()));
        }
        if let Some(sev) = q.severity {
            clauses.push("severity_rank = ?".to_string());
            bind_values.push(rusqlite::types::Value::Integer(sev.rank()));
        } else if let Some(min_sev) = q.min_severity {
            clauses.push("severity_rank >= ?".to_string());
            bind_values.push(rusqlite::types::Value::Integer(min_sev.rank()));
        }
        if q.unacked_only {
            clauses.push("acked_at_ms IS NULL".to_string());
        }
        if let Some(ref kw) = q.keyword {
            let trimmed = kw.trim();
            if !trimmed.is_empty() {
                let pat = format!("%{}%", escape_like_pattern(trimmed));
                clauses.push(
                    "(summary LIKE ? ESCAPE '\\' OR source LIKE ? ESCAPE '\\' OR COALESCE(payload_json, '') LIKE ? ESCAPE '\\')"
                        .to_string(),
                );
                bind_values.push(rusqlite::types::Value::Text(pat.clone()));
                bind_values.push(rusqlite::types::Value::Text(pat.clone()));
                bind_values.push(rusqlite::types::Value::Text(pat));
            }
        }

        let limit = if q.limit == 0 { 50 } else { q.limit.min(MAX_QUERY_LIMIT) };
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT id, ts_ms, last_ts_ms, category, severity, source, dedup_key, count, summary, payload_json, acked_at_ms, acked_by
             FROM system_events{where_sql}
             ORDER BY last_ts_ms DESC, id DESC
             LIMIT ?"
        );
        bind_values.push(rusqlite::types::Value::Integer(limit as i64));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind_values.iter()), row_from_sql)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn stats(&self, since_ms: Option<i64>) -> Result<EventStats, EventStoreError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (total, unacked_total, unacked_alert_count): (i64, i64, i64) = match since_ms {
            Some(since) => conn.query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN acked_at_ms IS NULL THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN acked_at_ms IS NULL AND severity_rank >= 2 THEN 1 ELSE 0 END), 0)
                 FROM system_events WHERE last_ts_ms >= ?1",
                params![since],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?,
            None => conn.query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN acked_at_ms IS NULL THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN acked_at_ms IS NULL AND severity_rank >= 2 THEN 1 ELSE 0 END), 0)
                 FROM system_events",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?,
        };

        let mut by_category = BTreeMap::new();
        let mut by_severity = BTreeMap::new();

        if let Some(since) = since_ms {
            let mut stmt = conn.prepare(
                "SELECT category, COUNT(*) FROM system_events WHERE last_ts_ms >= ?1 GROUP BY category",
            )?;
            let rows = stmt.query_map(params![since], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (k, v) = row?;
                by_category.insert(k, v);
            }
            let mut stmt = conn.prepare(
                "SELECT severity, COUNT(*) FROM system_events WHERE last_ts_ms >= ?1 GROUP BY severity",
            )?;
            let rows = stmt.query_map(params![since], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (k, v) = row?;
                by_severity.insert(k, v);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT category, COUNT(*) FROM system_events GROUP BY category",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (k, v) = row?;
                by_category.insert(k, v);
            }
            let mut stmt = conn.prepare(
                "SELECT severity, COUNT(*) FROM system_events GROUP BY severity",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (k, v) = row?;
                by_severity.insert(k, v);
            }
        }

        Ok(EventStats { total, unacked_total, unacked_alert_count, by_category, by_severity })
    }

    pub fn ack_by_id(&self, id: i64, acked_by: &str) -> Result<bool, EventStoreError> {
        let now_ms = Utc::now().timestamp_millis();
        let actor = sanitize_and_cap(acked_by, 80);
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let changed = conn.execute(
            "UPDATE system_events SET acked_at_ms = ?1, acked_by = ?2 WHERE id = ?3 AND acked_at_ms IS NULL",
            params![now_ms, actor, id],
        )?;
        Ok(changed > 0)
    }

    pub fn ack_all(
        &self,
        category: Option<EventCategory>,
        acked_by: &str,
    ) -> Result<usize, EventStoreError> {
        let now_ms = Utc::now().timestamp_millis();
        let actor = sanitize_and_cap(acked_by, 80);
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let changed = match category {
            Some(cat) => conn.execute(
                "UPDATE system_events SET acked_at_ms = ?1, acked_by = ?2 WHERE acked_at_ms IS NULL AND category = ?3",
                params![now_ms, actor, cat.as_str()],
            )?,
            None => conn.execute(
                "UPDATE system_events SET acked_at_ms = ?1, acked_by = ?2 WHERE acked_at_ms IS NULL",
                params![now_ms, actor],
            )?,
        };
        Ok(changed)
    }

    pub fn prune_expired(&self, now_ms: i64) -> Result<usize, EventStoreError> {
        let info_cutoff = now_ms.saturating_sub(EVENT_INFO_TTL_MS);
        let alert_cutoff = now_ms.saturating_sub(EVENT_ALERT_TTL_MS);
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let deleted = conn.execute(
            "DELETE FROM system_events
             WHERE (severity_rank <= 1 AND last_ts_ms < ?1)
                OR (severity_rank >= 2 AND last_ts_ms < ?2)",
            params![info_cutoff, alert_cutoff],
        )?;
        Ok(deleted)
    }
}

fn init_schema(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS system_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts_ms INTEGER NOT NULL,
            last_ts_ms INTEGER NOT NULL,
            category TEXT NOT NULL,
            severity TEXT NOT NULL,
            severity_rank INTEGER NOT NULL,
            source TEXT NOT NULL,
            dedup_key TEXT,
            count INTEGER NOT NULL DEFAULT 1,
            summary TEXT NOT NULL,
            payload_json TEXT,
            acked_at_ms INTEGER,
            acked_by TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_system_events_last_ts ON system_events(last_ts_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_system_events_cat_ts ON system_events(category, last_ts_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_system_events_sev_ack ON system_events(acked_at_ms, severity_rank, last_ts_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_system_events_dedup ON system_events(dedup_key, acked_at_ms, last_ts_ms DESC);",
    )
}

fn row_from_sql(row: &rusqlite::Row<'_>) -> Result<SystemEventRow, rusqlite::Error> {
    Ok(SystemEventRow {
        id: row.get(0)?,
        ts_ms: row.get(1)?,
        last_ts_ms: row.get(2)?,
        category: row.get(3)?,
        severity: row.get(4)?,
        source: row.get(5)?,
        dedup_key: row.get(6)?,
        count: row.get(7)?,
        summary: row.get(8)?,
        payload_json: row.get(9)?,
        acked_at_ms: row.get(10)?,
        acked_by: row.get(11)?,
    })
}

fn fetch_by_id_locked(conn: &Connection, id: i64) -> Result<SystemEventRow, rusqlite::Error> {
    conn.query_row(
        "SELECT id, ts_ms, last_ts_ms, category, severity, source, dedup_key, count, summary, payload_json, acked_at_ms, acked_by
         FROM system_events WHERE id = ?1",
        params![id],
        row_from_sql,
    )
}

/// Shared runtime event bus backed by `events.db` + live Tokio broadcast channel.
pub struct SystemEventBus {
    store: Arc<EventStore>,
    tx: broadcast::Sender<BroadcastSystemEvent>,
    last_prune_ms: AtomicI64,
}

impl SystemEventBus {
    pub fn open(path: impl AsRef<Path>) -> Result<Arc<Self>, EventStoreError> {
        let store = Arc::new(EventStore::open(path)?);
        let now_ms = Utc::now().timestamp_millis();
        let _ = store.prune_expired(now_ms);
        let (tx, _) = broadcast::channel(256);
        Ok(Arc::new(Self { store, tx, last_prune_ms: AtomicI64::new(now_ms) }))
    }

    pub fn open_in_memory() -> Result<Arc<Self>, EventStoreError> {
        let store = Arc::new(EventStore::open_in_memory()?);
        let (tx, _) = broadcast::channel(256);
        Ok(Arc::new(Self {
            store,
            tx,
            last_prune_ms: AtomicI64::new(Utc::now().timestamp_millis()),
        }))
    }

    pub fn store(&self) -> &EventStore {
        &self.store
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BroadcastSystemEvent> {
        self.tx.subscribe()
    }

    /// Persist a system event and broadcast it to live admin subscribers when newly created or escalated.
    pub fn emit(&self, event: NewSystemEvent) -> Option<RecordOutcome> {
        let now_ms = Utc::now().timestamp_millis();
        let prev = self.last_prune_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(prev) >= AUTO_PRUNE_INTERVAL_MS
            && self
                .last_prune_ms
                .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let _ = self.store.prune_expired(now_ms);
        }

        let outcome = self.store.record_at(&event, now_ms).ok()?;
        if !outcome.deduped || outcome.severity_escalated {
            let unacked_alert_count = self
                .store
                .stats(None)
                .map(|s| s.unacked_alert_count)
                .unwrap_or(0);
            let _ = self.tx.send(BroadcastSystemEvent {
                event: outcome.event.clone(),
                unacked_alert_count,
            });
        }
        Some(outcome)
    }

    pub fn query(&self, q: &EventQuery) -> Result<Vec<SystemEventRow>, EventStoreError> {
        self.store.query(q)
    }

    pub fn stats(&self, since_ms: Option<i64>) -> Result<EventStats, EventStoreError> {
        self.store.stats(since_ms)
    }

    pub fn ack_by_id(&self, id: i64, acked_by: &str) -> Result<bool, EventStoreError> {
        self.store.ack_by_id(id, acked_by)
    }

    pub fn ack_all(
        &self,
        category: Option<EventCategory>,
        acked_by: &str,
    ) -> Result<usize, EventStoreError> {
        self.store.ack_all(category, acked_by)
    }

    pub fn prune_now(&self) -> Result<usize, EventStoreError> {
        let now_ms = Utc::now().timestamp_millis();
        self.last_prune_ms.store(now_ms, Ordering::Release);
        self.store.prune_expired(now_ms)
    }

    /// Compact 1-to-5 line unacked `error`/`critical` summary for optional admin chat context injection.
    pub fn format_admin_digest(&self, max_items: usize) -> Option<String> {
        let limit = max_items.clamp(1, 5);
        let since_ms = Utc::now().timestamp_millis().saturating_sub(24 * 60 * 60 * 1000);
        let rows = self
            .store
            .query(&EventQuery {
                since_ms: Some(since_ms),
                min_severity: Some(EventSeverity::Error),
                unacked_only: true,
                limit,
                ..Default::default()
            })
            .ok()?;
        if rows.is_empty() {
            return None;
        }
        let mut lines = Vec::with_capacity(rows.len() + 2);
        lines.push("[系统近期未读高危事件摘要（最近24小时 error/critical，仅管理员可见；如需详情请调用 system_events_query）]".to_string());
        for row in rows {
            let ts = Shanghai
                .timestamp_millis_opt(row.last_ts_ms)
                .single()
                .map(|dt| dt.format("%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "unknown".to_string());
            let suffix = if row.count > 1 { format!(" (×{})", row.count) } else { String::new() };
            lines.push(format!(
                "- #{} [{}][{}] {} {}{}",
                row.id,
                row.severity.to_uppercase(),
                row.category,
                ts,
                truncate_chars(&row.summary, 140),
                suffix
            ));
        }
        Some(lines.join("\n"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dedup_merges_within_window_escalates_severity_and_splits_after_window() {
        let store = EventStore::open_in_memory().unwrap();
        let base = 1_700_000_000_000_i64;

        let ev1 = NewSystemEvent::new(
            EventCategory::LlmFailover,
            EventSeverity::Warn,
            "an0-llm",
            "gemini-3.8-flash 进入冷却 300s",
        )
        .with_dedup_key("llm:quota:qianye/gemini-3.8-flash");

        let r1 = store.record_at(&ev1, base).unwrap();
        assert!(!r1.deduped);
        assert_eq!(r1.event.count, 1);
        assert_eq!(r1.event.severity, "warn");

        let ev2 = NewSystemEvent::new(
            EventCategory::LlmFailover,
            EventSeverity::Error,
            "an0-llm",
            "gemini-3.8-flash 连续失败升级为 error",
        )
        .with_dedup_key("llm:quota:qianye/gemini-3.8-flash");

        let r2 = store.record_at(&ev2, base + 60_000).unwrap();
        assert!(r2.deduped);
        assert!(r2.severity_escalated);
        assert_eq!(r2.event.id, r1.event.id);
        assert_eq!(r2.event.count, 2);
        assert_eq!(r2.event.severity, "error");
        assert_eq!(r2.event.ts_ms, base);
        assert_eq!(r2.event.last_ts_ms, base + 60_000);

        // After dedup window expires, a new row is created
        let r3 = store
            .record_at(&ev1, base + 60_000 + EVENT_DEDUP_WINDOW_MS + 1)
            .unwrap();
        assert!(!r3.deduped);
        assert_ne!(r3.event.id, r1.event.id);
        assert_eq!(r3.event.count, 1);
    }

    #[test]
    fn sanitizes_secrets_and_prunes_by_ttl() {
        let store = EventStore::open_in_memory().unwrap();
        let now = 1_800_000_000_000_i64;

        let secret_ev = NewSystemEvent::new(
            EventCategory::Security,
            EventSeverity::Warn,
            "auth",
            "rejected Authorization: Bearer sk-1234567890abcdef1234567890",
        )
        .with_payload(json!({ "api_key": "sk-secretvalue12345678901234", "ip": "1.2.3.4" }));
        let saved = store.record_at(&secret_ev, now).unwrap();
        assert!(!saved.event.summary.contains("sk-1234567890abcdef1234567890"));
        assert!(
            !saved
                .event
                .payload_json
                .as_deref()
                .unwrap_or("")
                .contains("sk-secretvalue12345678901234")
        );

        let old_info = NewSystemEvent::new(EventCategory::Auth, EventSeverity::Info, "auth", "old login");
        let old_warn = NewSystemEvent::new(EventCategory::System, EventSeverity::Warn, "sys", "old warn");
        store
            .record_at(&old_info, now - EVENT_INFO_TTL_MS - 1000)
            .unwrap();
        store
            .record_at(&old_warn, now - EVENT_INFO_TTL_MS - 1000)
            .unwrap();
        store
            .record_at(&old_warn, now - EVENT_ALERT_TTL_MS - 1000)
            .unwrap();

        let pruned = store.prune_expired(now).unwrap();
        assert_eq!(pruned, 2);
        let remaining = store.query(&EventQuery { limit: 20, ..Default::default() }).unwrap();
        assert_eq!(remaining.len(), 2);
    }

    #[test]
    fn ack_stats_query_and_digest_work() {
        let bus = SystemEventBus::open_in_memory().unwrap();
        let mut rx = bus.subscribe();

        let r1 = bus
            .emit(NewSystemEvent::new(
                EventCategory::RuntimeError,
                EventSeverity::Error,
                "scheduler",
                "每日总结失败: timeout",
            ))
            .unwrap();
        let r2 = bus
            .emit(NewSystemEvent::new(
                EventCategory::Auth,
                EventSeverity::Info,
                "mobile_ws",
                "管理员登录成功",
            ))
            .unwrap();

        let b1 = rx.try_recv().unwrap();
        assert_eq!(b1.event.id, r1.event.id);
        assert_eq!(b1.unacked_alert_count, 1);
        let b2 = rx.try_recv().unwrap();
        assert_eq!(b2.event.id, r2.event.id);
        assert_eq!(b2.unacked_alert_count, 1);

        let digest = bus.format_admin_digest(5).unwrap();
        assert!(digest.contains("每日总结失败"));
        assert!(!digest.contains("管理员登录成功"));

        let stats = bus.stats(None).unwrap();
        assert_eq!(stats.total, 2);
        assert_eq!(stats.unacked_total, 2);
        assert_eq!(stats.unacked_alert_count, 1);

        assert!(bus.ack_by_id(r1.event.id, "aozorayui").unwrap());
        assert!(bus.format_admin_digest(5).is_none());

        let stats_after = bus.stats(None).unwrap();
        assert_eq!(stats_after.unacked_alert_count, 0);
        assert_eq!(stats_after.unacked_total, 1);

        let acked = bus.ack_all(None, "aozorayui").unwrap();
        assert_eq!(acked, 1);
    }
}
