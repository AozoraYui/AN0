use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use an0_config::ConfigStore;
use an0_observability::run_with_log_context;
use an0_storage::{An0Db, FtsMemoryHit, VectorSourceCounts, db_utc_timestamp};
use chrono::{NaiveDateTime, TimeZone, Utc};
use chrono_tz::Asia::Shanghai;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::chunker::{
    VectorDocument, build_checkpoint_row_vector_docs, build_group_message_vector_docs,
    build_history_row_vector_docs, build_profile_row_vector_docs, build_summary_row_vector_docs,
    truncate_single_line,
};
use crate::embedder::{Embedder, build_embedder_from_config};
use crate::store::{
    SearchHit, SearchPermissionFilter, VectorDeleteFilter, VectorError, VectorStore,
    VectorStoreMeta,
};

pub const VECTOR_INDEX_SCHEMA_VERSION: u32 = 2;
pub const VECTOR_MIGRATION_BATCH_SIZE: usize = 96;
pub const AUTO_CONTEXT_TOP_K: usize = 6;
pub const AUTO_CONTEXT_MAX_CHARS: usize = 6000;
pub const MEMORY_SEARCH_TOOL_MAX_CHARS: usize = 12_000;
pub const MAX_QUERY_CHARS: usize = 4000;

const MIGRATION_STATE_META_KEY: &str = "migration_state_json";
const BACKFILL_HISTORY_TURNS: usize = 120;
const BACKFILL_GROUP_LOGS: usize = 300;
const VECTOR_STATE_SOURCES: [&str; 5] = [
    "user_histories",
    "group_message_logs",
    "memory_checkpoints",
    "summary_cache",
    "user_profiles",
];

fn source_display_label(key: &str) -> &'static str {
    match key {
        "user_histories" => "普通对话",
        "group_message_logs" => "畅聊群流水",
        "memory_checkpoints" => "全量/锚点总结",
        "summary_cache" => "增量总结",
        "user_profiles" => "个人档案",
        _ => "记忆",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorFailureRecord {
    pub source: String,
    pub id: String,
    pub error: String,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorIndexState {
    pub schema_version: u32,
    pub model_name: String,
    pub mode: String,
    pub started_at: String,
    pub updated_at: String,
    pub completed_at: String,
    pub paused: bool,
    pub paused_by_user: bool,
    pub paused_reason: String,
    pub paused_at: String,
    pub last_ids: BTreeMap<String, i64>,
    pub indexed_rows: BTreeMap<String, usize>,
    pub indexed_docs: BTreeMap<String, usize>,
    pub failures: Vec<VectorFailureRecord>,
}

impl VectorIndexState {
    pub fn new(model_name: impl Into<String>, mode: impl Into<String>) -> Self {
        let now = db_utc_timestamp();
        let mut last_ids = BTreeMap::new();
        let mut indexed_rows = BTreeMap::new();
        let mut indexed_docs = BTreeMap::new();
        for key in VECTOR_STATE_SOURCES {
            last_ids.insert(key.to_string(), 0);
            indexed_rows.insert(key.to_string(), 0);
            indexed_docs.insert(key.to_string(), 0);
        }
        Self {
            schema_version: VECTOR_INDEX_SCHEMA_VERSION,
            model_name: model_name.into(),
            mode: mode.into(),
            started_at: now.clone(),
            updated_at: now,
            completed_at: String::new(),
            paused: false,
            paused_by_user: false,
            paused_reason: String::new(),
            paused_at: String::new(),
            last_ids,
            indexed_rows,
            indexed_docs,
            failures: Vec::new(),
        }
    }

    pub fn is_compatible(&self, current_model: &str) -> bool {
        self.schema_version == VECTOR_INDEX_SCHEMA_VERSION && self.model_name == current_model
    }

    pub fn has_progress(&self) -> bool {
        self.indexed_rows.values().any(|&v| v > 0)
            || self.indexed_docs.values().any(|&v| v > 0)
            || self.last_ids.values().any(|&v| v > 0)
    }

    pub fn is_incomplete(&self, current_model: &str) -> bool {
        self.completed_at.is_empty() && self.is_compatible(current_model)
    }

    pub fn has_protected_checkpoint(&self, current_model: &str) -> bool {
        self.is_incomplete(current_model) && self.has_progress()
    }

    pub fn is_auto_resumable(&self, current_model: &str) -> bool {
        self.is_incomplete(current_model) && !self.paused_by_user
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceProgressItem {
    pub label: String,
    pub indexed_rows: usize,
    pub effective_rows: usize,
    pub indexed_docs: usize,
    pub total_rows: usize,
    pub last_id: i64,
    pub max_id: i64,
    pub percent: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MigrationProgressSummary {
    pub indexed_rows: usize,
    pub raw_indexed_rows: usize,
    pub indexed_docs: usize,
    pub total_rows: usize,
    pub percent: f64,
    pub sources: BTreeMap<String, SourceProgressItem>,
}

pub fn summarize_vector_progress(
    state: Option<&VectorIndexState>,
    counts: Option<&VectorSourceCounts>,
) -> MigrationProgressSummary {
    let mut sources = BTreeMap::new();
    let mut total_rows = 0usize;
    let mut done_rows = 0usize;
    let mut total_docs = 0usize;
    let mut raw_sum = 0usize;

    let count_for = |key: &str| -> (usize, i64) {
        let Some(c) = counts else {
            return (0, 0);
        };
        let sc = match key {
            "user_histories" => c.user_histories,
            "group_message_logs" => c.group_message_logs,
            "memory_checkpoints" => c.memory_checkpoints,
            "summary_cache" => c.summary_cache,
            "user_profiles" => c.user_profiles,
            _ => Default::default(),
        };
        (sc.count.max(0) as usize, sc.max_id.max(0))
    };

    for key in VECTOR_STATE_SOURCES {
        let raw_rows = state.and_then(|s| s.indexed_rows.get(key).copied()).unwrap_or(0);
        let docs = state.and_then(|s| s.indexed_docs.get(key).copied()).unwrap_or(0);
        let last_id = state.and_then(|s| s.last_ids.get(key).copied()).unwrap_or(0);
        let (total, max_id) = count_for(key);
        let completed_by_cursor =
            total > 0 && max_id > 0 && last_id >= max_id && key != "user_profiles";
        let effective = if total > 0 {
            if completed_by_cursor {
                total
            } else {
                raw_rows.min(total)
            }
        } else {
            raw_rows
        };
        let completed = state.is_some_and(|s| !s.completed_at.is_empty());
        let percent = if total > 0 {
            (((effective as f64 / total as f64) * 1000.0).round() / 10.0).min(100.0)
        } else if completed {
            100.0
        } else {
            0.0
        };
        sources.insert(
            key.to_string(),
            SourceProgressItem {
                label: source_display_label(key).to_string(),
                indexed_rows: raw_rows,
                effective_rows: effective,
                indexed_docs: docs,
                total_rows: total,
                last_id,
                max_id,
                percent,
            },
        );
        total_rows += total;
        done_rows += effective;
        total_docs += docs;
        raw_sum += raw_rows;
    }

    let completed = state.is_some_and(|s| !s.completed_at.is_empty());
    let overall_pct = if total_rows > 0 {
        (((done_rows as f64 / total_rows as f64) * 1000.0).round() / 10.0).min(100.0)
    } else if completed {
        100.0
    } else {
        0.0
    };

    MigrationProgressSummary {
        indexed_rows: done_rows,
        raw_indexed_rows: raw_sum,
        indexed_docs: total_docs,
        total_rows,
        percent: overall_pct,
        sources,
    }
}

#[derive(Debug, Clone, Default)]
pub struct MigrationOptions {
    pub rebuild: bool,
    pub force_rebuild: bool,
    pub protect_checkpoint: bool,
    pub batch_size: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MigrationOutcome {
    pub ok: bool,
    pub running: bool,
    pub paused: bool,
    pub paused_by_user: bool,
    pub pause_reason: String,
    pub blocked_by_checkpoint: bool,
    pub need_rebuild: bool,
    pub resumed_from_checkpoint: bool,
    pub reset_from_empty_collection: bool,
    pub rows: usize,
    pub docs: usize,
    pub elapsed_ms: u64,
    pub error: Option<String>,
    pub progress: Option<MigrationProgressSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorMemoryStatus {
    pub enabled: bool,
    pub ready: bool,
    pub running: bool,
    pub model_name: String,
    pub store_meta: VectorStoreMeta,
    pub state: Option<VectorIndexState>,
    pub resumable: bool,
    pub protected_checkpoint: bool,
    pub paused_by_user: bool,
    pub progress: MigrationProgressSummary,
}

#[derive(Debug, Clone)]
pub struct SemanticContextResult {
    pub formatted: String,
    pub hits: Vec<SearchHit>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySearchScope {
    Auto,
    CurrentGroup,
    MyMemory,
    UserMemory,
    SpecificGroup,
    All,
}

impl MemorySearchScope {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "current_group" | "group" | "this_group" => Self::CurrentGroup,
            "my" | "mine" | "my_memory" | "self" | "self_memory" => Self::MyMemory,
            "user" | "target_user" | "user_memory" => Self::UserMemory,
            "specific_group" | "target_group" => Self::SpecificGroup,
            "all" | "global" | "all_groups" | "cross_group" => Self::All,
            _ => Self::Auto,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::CurrentGroup => "current_group",
            Self::MyMemory => "my_memory",
            Self::UserMemory => "user_memory",
            Self::SpecificGroup => "specific_group",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MemorySearchArgs {
    pub query: String,
    pub limit: Option<usize>,
    pub scope: Option<String>,
    pub requested_user_id: Option<String>,
    pub requested_group_id: Option<String>,
    pub actor_user_id: String,
    pub current_group_id: String,
    pub is_mobile: bool,
    pub is_master: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedMemoryScope {
    pub effective_scope: MemorySearchScope,
    pub downgraded_from: Option<MemorySearchScope>,
    pub filter: SearchPermissionFilter,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySearchOutcome {
    pub query: String,
    pub scope: String,
    pub scope_downgraded_from: Option<String>,
    pub hits: Vec<SearchHit>,
    pub formatted_result: String,
}

/// Exact port of `buildSearchOptions` in `tools/memory_search.js`.
pub fn resolve_memory_search_scope(args: &MemorySearchArgs) -> Result<ResolvedMemoryScope, String> {
    let actor = args.actor_user_id.trim().to_string();
    let cur_group = args.current_group_id.trim().to_string();
    let requested_scope = MemorySearchScope::parse(args.scope.as_deref());
    let req_uid = args
        .requested_user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let req_gid = args
        .requested_group_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let requests_other_user = req_uid.as_deref().is_some_and(|u| u != actor);

    if args.is_mobile && !args.is_master {
        if requests_other_user {
            return Err("权限不足：普通移动端账号只能检索自己的跨端个人记忆。".into());
        }
        if req_gid.is_some() {
            return Err("权限不足：跨群指定群聊检索仅限管理员使用。".into());
        }
        let (effective_scope, downgraded_from) = match requested_scope {
            MemorySearchScope::All
            | MemorySearchScope::CurrentGroup
            | MemorySearchScope::SpecificGroup => (MemorySearchScope::MyMemory, Some(requested_scope)),
            other => (other, None),
        };
        return Ok(ResolvedMemoryScope {
            effective_scope,
            downgraded_from,
            filter: SearchPermissionFilter {
                actor_user_id: actor.clone(),
                current_group_id: cur_group,
                is_master: false,
                allow_cross_group: false,
                requested_user_id: (!actor.is_empty()).then_some(actor),
                requested_group_id: None,
            },
        });
    }

    if requested_scope == MemorySearchScope::All && !args.is_master {
        return Err("权限不足：跨群全局语义检索仅限主人使用。".into());
    }

    let mut effective_scope = requested_scope;
    let mut filter = SearchPermissionFilter {
        actor_user_id: actor.clone(),
        current_group_id: cur_group.clone(),
        is_master: args.is_master,
        allow_cross_group: false,
        requested_user_id: None,
        requested_group_id: None,
    };

    match effective_scope {
        MemorySearchScope::CurrentGroup => {
            if !cur_group.is_empty() {
                filter.requested_group_id = Some(cur_group);
            } else if args.is_mobile && args.is_master {
                effective_scope = MemorySearchScope::All;
                filter.allow_cross_group = true;
            }
        }
        MemorySearchScope::SpecificGroup => {
            if let Some(ref g) = req_gid
                && (args.is_master || g == &cur_group)
            {
                filter.requested_group_id = Some(g.clone());
                filter.allow_cross_group = args.is_master && g != &cur_group;
            } else if !cur_group.is_empty() {
                filter.requested_group_id = Some(cur_group);
            } else if args.is_master {
                filter.allow_cross_group = true;
            }
        }
        MemorySearchScope::MyMemory => {
            if !actor.is_empty() {
                filter.requested_user_id = Some(actor);
            }
        }
        MemorySearchScope::UserMemory => {
            let uid = if args.is_master {
                req_uid.clone().unwrap_or_else(|| actor.clone())
            } else {
                actor.clone()
            };
            if !uid.is_empty() {
                filter.requested_user_id = Some(uid);
            }
            filter.allow_cross_group = args.is_master && req_uid.is_some();
        }
        MemorySearchScope::All => {
            filter.allow_cross_group = args.is_master;
        }
        MemorySearchScope::Auto => {
            if let Some(ref u) = req_uid
                && args.is_master
            {
                filter.requested_user_id = Some(u.clone());
                filter.allow_cross_group = true;
            }
            if let Some(ref g) = req_gid
                && (args.is_master || g == &cur_group)
            {
                filter.requested_group_id = Some(g.clone());
                filter.allow_cross_group = args.is_master && g != &cur_group;
            }
            if args.is_mobile && args.is_master && req_uid.is_none() && req_gid.is_none() {
                filter.allow_cross_group = true;
            }
        }
    }

    Ok(ResolvedMemoryScope {
        effective_scope,
        downgraded_from: None,
        filter,
    })
}

/// Canonical source table key shared by Vector (`vector_docs.source`) and FTS5 (`FtsMemoryHit.source`)
/// so hybrid RRF deduplication is deterministic by `(source_table, row_id)`.
pub fn canonical_memory_source(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "user_history" | "user_histories" | "conversation_history" => "user_history",
        "summary_cache" => "summary_cache",
        "memory_checkpoint" | "memory_checkpoints" => "memory_checkpoint",
        "group_message" | "group_message_logs" => "group_message",
        "user_profile" | "user_profiles" => "user_profile",
        _ => "other",
    }
}

/// Strict FTS5 user filter aligned 1:1 with `can_read_hit()` for private personal tables
/// (`user_histories`, `summary_cache`, `memory_checkpoints`).
///
/// Security invariants:
/// - Group-only scopes (`requested_group_id.is_some()`) MUST NOT mix in private personal histories (`None`).
/// - Cross-group global scope (`allow_cross_group` / `scope="all"`) without an explicit
///   `requested_user_id` MUST remain restricted to `actor_user_id` for private tables.
/// - Non-master actors can NEVER query another user's private tables.
pub fn resolve_fts_user_filter(filter: &SearchPermissionFilter) -> Option<String> {
    if filter
        .requested_group_id
        .as_deref()
        .is_some_and(|g| !g.trim().is_empty())
    {
        return None;
    }
    let actor = filter.actor_user_id.trim();
    if let Some(req_u) = filter
        .requested_user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if req_u == actor || filter.is_master {
            return Some(req_u.to_string());
        }
        return None;
    }
    if !actor.is_empty() {
        Some(actor.to_string())
    } else {
        None
    }
}

fn hit_dedup_key(source: &str, row_id: Option<i64>, fallback_text: &str) -> String {
    let canon = canonical_memory_source(source);
    if let Some(rid) = row_id
        && rid > 0
        && canon != "other"
    {
        return format!("row:{canon}:{rid}");
    }
    let snippet: String = fallback_text.trim().chars().take(120).collect();
    format!("txt:{canon}:{snippet}")
}

fn fts_source_display_label(source: &str) -> &'static str {
    match canonical_memory_source(source) {
        "user_history" => "普通对话",
        "summary_cache" => "增量总结",
        "memory_checkpoint" => "记忆锚点",
        "group_message" => "群聊",
        "user_profile" => "个人档案",
        _ => "记忆",
    }
}

/// Deterministic Reciprocal Rank Fusion (`k = 60`) combining vector `SearchHit`s and SQLite FTS5
/// hits with `(source_table, row_id)` deduplication.
pub fn fuse_vector_and_fts_rrf(
    vector_hits: Vec<SearchHit>,
    fts_hits: Vec<FtsMemoryHit>,
    limit: usize,
) -> Vec<SearchHit> {
    const RRF_K: f64 = 60.0;
    if limit == 0 {
        return Vec::new();
    }

    struct FusedItem {
        key: String,
        rrf: f64,
        from_vector: bool,
        from_fts: bool,
        hit: SearchHit,
    }

    let mut fused: Vec<FusedItem> = Vec::with_capacity(vector_hits.len() + fts_hits.len());

    for (idx, mut hit) in vector_hits.into_iter().enumerate() {
        let src = if !hit.source.is_empty() {
            hit.source.clone()
        } else {
            hit.metadata
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let rid = hit
            .row_id
            .or_else(|| hit.metadata.get("row_id").and_then(Value::as_i64))
            .filter(|&id| id > 0);
        hit.source = canonical_memory_source(&src).to_string();
        hit.row_id = rid;
        let key = hit_dedup_key(&hit.source, rid, &hit.text);
        let rrf = 1.0 / (RRF_K + (idx + 1) as f64);
        if let Some(existing) = fused.iter_mut().find(|e| e.key == key) {
            // Multiple chunks from the same source row: keep highest-similarity chunk, don't double-count row
            if hit.similarity > existing.hit.similarity {
                existing.hit = hit;
            }
            if rrf > existing.rrf {
                existing.rrf = rrf;
            }
        } else {
            fused.push(FusedItem {
                key,
                rrf,
                from_vector: true,
                from_fts: false,
                hit,
            });
        }
    }

    for (idx, fhit) in fts_hits.into_iter().enumerate() {
        let canon = canonical_memory_source(&fhit.source).to_string();
        let rid = (fhit.row_id > 0).then_some(fhit.row_id);
        let key = hit_dedup_key(&canon, rid, &fhit.text);
        let rrf_add = 1.0 / (RRF_K + (idx + 1) as f64);
        if let Some(existing) = fused.iter_mut().find(|e| e.key == key) {
            if !existing.from_fts {
                existing.rrf += rrf_add;
                existing.from_fts = true;
            }
        } else {
            let label = fts_source_display_label(&canon).to_string();
            let hit = SearchHit {
                id: format!("fts:{canon}:{}", fhit.row_id),
                source: canon.clone(),
                row_id: rid,
                text: fhit.text,
                metadata: json!({
                    "source": canon,
                    "row_id": fhit.row_id,
                    "user_id": fhit.user_id,
                    "date_str": fhit.date_str,
                    "retrieval": "fts5",
                }),
                similarity: ((1.0 / (1.0 + idx as f32 * 0.25)) * 0.85).clamp(0.1, 0.99),
                distance: 0.0,
                label,
            };
            fused.push(FusedItem {
                key,
                rrf: rrf_add,
                from_vector: false,
                from_fts: true,
                hit,
            });
        }
    }

    fused.sort_by(|a, b| {
        b.rrf
            .total_cmp(&a.rrf)
            .then_with(|| {
                (b.from_vector && b.from_fts).cmp(&(a.from_vector && a.from_fts))
            })
            .then_with(|| b.hit.similarity.total_cmp(&a.hit.similarity))
            .then_with(|| a.hit.id.cmp(&b.hit.id))
    });
    fused.truncate(limit);

    fused
        .into_iter()
        .map(|mut item| {
            let retrieval = match (item.from_vector, item.from_fts) {
                (true, true) => "hybrid_rrf",
                (true, false) => "vector",
                _ => "fts5",
            };
            if let Some(obj) = item.hit.metadata.as_object_mut() {
                obj.insert("retrieval".into(), json!(retrieval));
                obj.insert("rrf_score".into(), json!(item.rrf));
            }
            item.hit
        })
        .collect()
}

fn format_db_timestamp_to_beijing(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        let utc_dt = Utc.from_utc_datetime(&naive);
        return utc_dt
            .with_timezone(&Shanghai)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
    }
    trimmed.to_string()
}

fn format_hit_line(hit: &SearchHit, index: usize, max_text_chars: usize) -> String {
    let time = hit
        .metadata
        .get("created_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            hit.metadata
                .get("date_str")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let time_text = if time.is_empty() {
        String::new()
    } else {
        format!(" {}", format_db_timestamp_to_beijing(time))
    };
    let nick = hit
        .metadata
        .get("nickname")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let uid = hit
        .metadata
        .get("user_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let speaker = if !nick.is_empty() {
        format!(" {nick}({uid})")
    } else if !uid.is_empty() {
        format!(" 用户{uid}")
    } else {
        String::new()
    };
    let body = truncate_single_line(&hit.text, max_text_chars);
    format!("{index}. [{}{time_text}]{speaker}: {body}", hit.label)
}

pub fn format_semantic_memory_context(hits: &[SearchHit], max_chars: usize) -> String {
    if hits.is_empty() {
        return String::new();
    }
    let cap = max_chars.max(1200);
    let header = "【语义相关记忆】以下内容来自本地向量检索，只作为当前问题的相关历史线索；请结合当前聊天环境与隐私边界使用，不要把未被用户询问的隐私档案主动摊开。";
    let mut lines = vec![header.to_string()];
    let mut used = header.chars().count();
    for (idx, hit) in hits.iter().enumerate() {
        let line = format_hit_line(hit, idx + 1, 700);
        let len = line.chars().count();
        if used + len + 2 > cap {
            break;
        }
        used += len + 1;
        lines.push(line);
    }
    lines.push("【语义相关记忆结束】".to_string());
    format!("\n\n{}\n", lines.join("\n"))
}

struct PauseControl {
    stop_requested: AtomicBool,
    by_user: AtomicBool,
    reason: Mutex<String>,
}

impl PauseControl {
    fn new() -> Self {
        Self {
            stop_requested: AtomicBool::new(false),
            by_user: AtomicBool::new(false),
            reason: Mutex::new(String::new()),
        }
    }

    fn request_stop(&self, reason: &str, by_user: bool) {
        self.by_user.store(by_user, Ordering::Release);
        *self.reason.lock().unwrap_or_else(|e| e.into_inner()) = reason.to_string();
        self.stop_requested.store(true, Ordering::Release);
    }

    fn is_stopped(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }
}

pub struct VectorMemoryEngine {
    config_store: Arc<ConfigStore>,
    db: Arc<An0Db>,
    store: Arc<VectorStore>,
    embedder: Mutex<Option<Arc<dyn Embedder>>>,
    migration_running: AtomicBool,
    active_control: Mutex<Option<Arc<PauseControl>>>,
}

impl VectorMemoryEngine {
    pub fn new(
        config_store: Arc<ConfigStore>,
        db: Arc<An0Db>,
        store: Arc<VectorStore>,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Self {
        Self {
            config_store,
            db,
            store,
            embedder: Mutex::new(embedder),
            migration_running: AtomicBool::new(false),
            active_control: Mutex::new(None),
        }
    }

    pub fn store(&self) -> &Arc<VectorStore> {
        &self.store
    }

    pub fn set_embedder(&self, embedder: Option<Arc<dyn Embedder>>) {
        *self.embedder.lock().unwrap_or_else(|e| e.into_inner()) = embedder;
    }

    pub fn is_enabled(&self) -> bool {
        self.config_store.get().models.features.vector_memory.enabled
    }

    fn ensure_embedder(&self) -> Result<Arc<dyn Embedder>, VectorError> {
        {
            let guard = self.embedder.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref emb) = *guard {
                return Ok(Arc::clone(emb));
            }
        }
        let cfg = self.config_store.get();
        let mut emb_cfg = cfg.models.features.vector_memory.embedding.clone();
        if emb_cfg.provider == an0_config::EmbeddingProviderKind::LocalOnnx
            && emb_cfg.local_onnx.model_path.trim().is_empty()
            && emb_cfg.local_onnx.tokenizer_path.trim().is_empty()
        {
            let slug = emb_cfg
                .local_onnx
                .model_name
                .rsplit('/')
                .next()
                .unwrap_or("text2vec-base-chinese")
                .trim();
            let auto_dir = self.config_store.paths().data_dir.join("models").join(slug);
            let auto_model = auto_dir.join("model.onnx");
            let auto_tok = auto_dir.join("tokenizer.json");
            if auto_model.is_file() && auto_tok.is_file() {
                emb_cfg.local_onnx.model_path = auto_model.to_string_lossy().into_owned();
                emb_cfg.local_onnx.tokenizer_path = auto_tok.to_string_lossy().into_owned();
            }
        }
        let built = build_embedder_from_config(&emb_cfg)?;
        info!(
            "• 向量记忆 | Embedder 就绪: provider={:?} · model={} · dim={:?}",
            built.provider_kind(),
            built.model_name(),
            built.dimension()
        );
        let mut guard = self.embedder.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(Arc::clone(&built));
        Ok(built)
    }

    pub async fn read_migration_state(&self) -> Result<Option<VectorIndexState>, VectorError> {
        let Some(raw) = self.store.get_raw_meta_key(MIGRATION_STATE_META_KEY).await? else {
            return Ok(None);
        };
        if raw.trim().is_empty() {
            return Ok(None);
        }
        Ok(serde_json::from_str::<VectorIndexState>(&raw).ok())
    }

    async fn write_migration_state(&self, state: &mut VectorIndexState) -> Result<(), VectorError> {
        state.updated_at = db_utc_timestamp();
        let json = serde_json::to_string(state)?;
        self.store
            .set_raw_meta_key(MIGRATION_STATE_META_KEY, &json)
            .await
    }

    /// Initialize vector engine on startup under isolated neutral `LogContext` (never inherits caller request_id).
    /// Automatically resumes crash/signal-interrupted indexing (skipping `backfill_recent`), or respects `paused_by_user`.
    pub async fn init_background(self: &Arc<Self>) -> Result<bool, VectorError> {
        let this = Arc::clone(self);
        run_with_log_context(None, async move {
            if !this.is_enabled() {
                return Ok(false);
            }
            let emb = this.ensure_embedder()?;
            let doc_count = this.store.get_meta().await.map(|m| m.doc_count).unwrap_or(0);
            if doc_count > 0 {
                this.store.warm_index_background();
            }
            let existing = this.read_migration_state().await?;
            if let Some(ref st) = existing {
                if st.is_auto_resumable(emb.model_name()) {
                    info!(
                        "• 向量记忆 | 检测到未完成的断点索引 ({})，自动续跑后台回填",
                        st.mode
                    );
                    let runner = Arc::clone(&this);
                    tokio::spawn(run_with_log_context(None, async move {
                        let _ = runner.migrate_from_sqlite(MigrationOptions::default()).await;
                    }));
                    return Ok(true);
                }
                if st.is_incomplete(emb.model_name()) && st.paused_by_user {
                    info!("• 向量记忆 | 检测到手动暂停的索引断点，跳过启动自动续跑");
                    return Ok(true);
                }
            } else if this.store.get_meta().await.map(|m| m.doc_count).unwrap_or(0) == 0 {
                info!("• 向量记忆 | 检测到全新 vectors.db，自动启动后台全量历史回填");
                let runner = Arc::clone(&this);
                tokio::spawn(run_with_log_context(None, async move {
                    match runner.migrate_from_sqlite(MigrationOptions::default()).await {
                        Ok(res) => info!(
                            "• 向量记忆 | 后台全量回填完成: 索引 {} 条文档 ({} 行 · {:.1}s)",
                            res.docs,
                            res.rows,
                            res.elapsed_ms as f64 / 1000.0,
                        ),
                        Err(err) => warn!("• 向量记忆 | 后台全量回填异常: {err}"),
                    }
                }));
                return Ok(true);
            }
            let runner = Arc::clone(&this);
            tokio::spawn(run_with_log_context(None, async move {
                if !runner.migration_running.load(Ordering::Acquire) {
                    let _ = runner.backfill_recent().await;
                }
            }));
            Ok(true)
        })
        .await
    }

    pub async fn backfill_recent(&self) -> Result<usize, VectorError> {
        if !self.is_enabled() || self.migration_running.load(Ordering::Acquire) {
            return Ok(0);
        }
        let ai_name = self.config_store.get().ai_name.clone();
        let counts = self.db.get_vector_source_counts().await?;
        let mut docs: Vec<VectorDocument> = Vec::new();

        let h_after = (counts.user_histories.max_id - BACKFILL_HISTORY_TURNS as i64).max(0);
        for row in self
            .db
            .get_vector_history_rows_after(h_after, BACKFILL_HISTORY_TURNS)
            .await?
        {
            docs.extend(build_history_row_vector_docs(&row, &ai_name));
        }

        let g_after = (counts.group_message_logs.max_id - BACKFILL_GROUP_LOGS as i64).max(0);
        for row in self
            .db
            .get_vector_group_message_rows_after(g_after, BACKFILL_GROUP_LOGS)
            .await?
        {
            docs.extend(build_group_message_vector_docs(&row));
        }

        let c_after = (counts.memory_checkpoints.max_id - 100).max(0);
        for row in self.db.get_vector_checkpoint_rows_after(c_after, 100).await? {
            docs.extend(build_checkpoint_row_vector_docs(&row));
        }

        let s_after = (counts.summary_cache.max_id - 200).max(0);
        for row in self.db.get_vector_summary_rows_after(s_after, 200).await? {
            docs.extend(build_summary_row_vector_docs(&row));
        }

        for row in self.db.get_vector_profile_rows().await? {
            docs.extend(build_profile_row_vector_docs(&row));
        }

        self.index_documents(&docs, None).await
    }

    pub async fn index_documents(
        &self,
        docs: &[VectorDocument],
        replace_filter: Option<VectorDeleteFilter>,
    ) -> Result<usize, VectorError> {
        if !self.is_enabled() || self.migration_running.load(Ordering::Acquire) {
            return Ok(0);
        }
        if docs.is_empty() {
            if let Some(f) = replace_filter {
                let _ = self.store.delete_where(f).await?;
            }
            return Ok(0);
        }
        let emb = self.ensure_embedder()?;
        let texts: Vec<String> = docs.iter().map(|d| d.text.clone()).collect();
        let vectors = emb.embed_batch(&texts).await?;
        self.store
            .upsert_documents(
                emb.provider_kind(),
                emb.model_name(),
                docs,
                &vectors,
                replace_filter,
            )
            .await
    }

    pub async fn delete_where(&self, filter: VectorDeleteFilter) -> Result<usize, VectorError> {
        if !self.is_enabled() || self.migration_running.load(Ordering::Acquire) {
            return Ok(0);
        }
        self.store.delete_where(filter).await
    }

    pub async fn search(
        &self,
        query: &str,
        limit: usize,
        filter: SearchPermissionFilter,
    ) -> Result<Vec<SearchHit>, VectorError> {
        if !self.is_enabled() {
            return Ok(Vec::new());
        }
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let capped: String = trimmed.chars().take(MAX_QUERY_CHARS).collect();
        let emb = self.ensure_embedder()?;
        let mut q_vecs = emb.embed_batch(&[capped]).await?;
        let Some(q_vec) = q_vecs.pop() else {
            return Ok(Vec::new());
        };
        self.store
            .search_by_embedding(emb.model_name(), &q_vec, limit, filter)
            .await
    }

    pub async fn build_semantic_memory_context(
        &self,
        query: &str,
        filter: SearchPermissionFilter,
        max_chars_override: Option<usize>,
    ) -> Result<SemanticContextResult, VectorError> {
        let trimmed = query.trim();
        if trimmed.chars().count() < 2 {
            return Ok(SemanticContextResult {
                formatted: String::new(),
                hits: Vec::new(),
                elapsed_ms: 0,
            });
        }
        let started = Instant::now();
        let fts_uid = resolve_fts_user_filter(&filter);

        let vector_hits = if self.is_enabled() && trimmed.chars().count() >= 3 {
            self.search(trimmed, AUTO_CONTEXT_TOP_K, filter.clone())
                .await?
        } else {
            Vec::new()
        };

        let fts_hits = if let Some(uid) = fts_uid {
            self.db
                .search_memory_fts(trimmed, Some(uid), AUTO_CONTEXT_TOP_K)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let hits = fuse_vector_and_fts_rrf(vector_hits, fts_hits, AUTO_CONTEXT_TOP_K);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if hits.is_empty() {
            debug!(elapsed_ms, "hybrid semantic+FTS5 search returned 0 hits");
            return Ok(SemanticContextResult {
                formatted: String::new(),
                hits,
                elapsed_ms,
            });
        }
        let cfg_cap = self
            .config_store
            .get()
            .models
            .features
            .vector_memory
            .auto_context_max_chars
            .min(AUTO_CONTEXT_MAX_CHARS);
        let cap = max_chars_override.unwrap_or(cfg_cap).clamp(1200, AUTO_CONTEXT_MAX_CHARS);
        let formatted = format_semantic_memory_context(&hits, cap);
        debug!(
            hits = hits.len(),
            chars = formatted.chars().count(),
            elapsed_ms,
            "hybrid semantic+FTS5 memory context built"
        );
        Ok(SemanticContextResult {
            formatted,
            hits,
            elapsed_ms,
        })
    }

    pub async fn execute_memory_search_tool(
        &self,
        args: &MemorySearchArgs,
    ) -> Result<MemorySearchOutcome, String> {
        let q = args.query.trim();
        if q.is_empty() {
            return Err("缺少检索 query。".into());
        }
        let resolved = resolve_memory_search_scope(args)?;
        let limit = args.limit.unwrap_or(8).clamp(1, 20);
        let fts_uid = resolve_fts_user_filter(&resolved.filter);

        let fts_hits = if let Some(uid) = fts_uid {
            self.db
                .search_memory_fts(q, Some(uid), limit)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let vector_hits = if self.is_enabled() {
            match self.search(q, limit, resolved.filter.clone()).await {
                Ok(h) => h,
                Err(err) if !fts_hits.is_empty() => {
                    warn!(error = %err, "vector search failed; falling back to FTS5 hits");
                    Vec::new()
                }
                Err(err) => return Err(format!("本地向量检索失败：{err}")),
            }
        } else {
            Vec::new()
        };

        let hits = fuse_vector_and_fts_rrf(vector_hits, fts_hits, limit);

        let scope_str = resolved.effective_scope.as_str().to_string();
        let downgraded = resolved.downgraded_from.map(|s| s.as_str().to_string());
        let scope_note = if downgraded.is_some() {
            "（移动端普通账号已自动收敛为个人跨端记忆 my_memory，不包含他人群聊消息）"
        } else {
            ""
        };
        let formatted_result = if hits.is_empty() {
            format!("\n\n【语义记忆检索结果】未找到与「{q}」明显相关的本地记忆片段{scope_note}。")
        } else {
            format!(
                "\n\n【混合记忆检索结果】query={q}，scope={scope_str}{scope_note}，命中 {} 条。{}",
                hits.len(),
                format_semantic_memory_context(&hits, MEMORY_SEARCH_TOOL_MAX_CHARS)
            )
        };
        Ok(MemorySearchOutcome {
            query: q.to_string(),
            scope: scope_str,
            scope_downgraded_from: downgraded,
            hits,
            formatted_result,
        })
    }

    pub fn pause_migration(&self, reason: &str, by_user: bool) -> bool {
        let guard = self.active_control.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref ctrl) = *guard {
            ctrl.request_stop(reason, by_user);
            true
        } else {
            false
        }
    }

    pub async fn status(&self) -> Result<VectorMemoryStatus, VectorError> {
        let enabled = self.is_enabled();
        let running = self.migration_running.load(Ordering::Acquire);
        let store_meta = self.store.get_meta().await?;
        let state = self.read_migration_state().await?;
        let counts = self.db.get_vector_source_counts().await.ok();
        let (ready, model_name) = match self.ensure_embedder() {
            Ok(emb) => (enabled, emb.model_name().to_string()),
            Err(_) => (false, store_meta.model_name.clone()),
        };
        let resumable = state.as_ref().is_some_and(|s| s.is_incomplete(&model_name));
        let protected_checkpoint = state
            .as_ref()
            .is_some_and(|s| s.has_protected_checkpoint(&model_name));
        let paused_by_user = state.as_ref().is_some_and(|s| s.paused_by_user);
        let progress = summarize_vector_progress(state.as_ref(), counts.as_ref());

        Ok(VectorMemoryStatus {
            enabled,
            ready,
            running,
            model_name,
            store_meta,
            state,
            resumable,
            protected_checkpoint,
            paused_by_user,
            progress,
        })
    }

    pub async fn migrate_from_sqlite(
        &self,
        opts: MigrationOptions,
    ) -> Result<MigrationOutcome, VectorError> {
        if !self.is_enabled() {
            return Ok(MigrationOutcome {
                ok: false,
                running: false,
                paused: false,
                paused_by_user: false,
                pause_reason: String::new(),
                blocked_by_checkpoint: false,
                need_rebuild: false,
                resumed_from_checkpoint: false,
                reset_from_empty_collection: false,
                rows: 0,
                docs: 0,
                elapsed_ms: 0,
                error: Some("本地向量记忆未启用，请先在 models_config.yaml 启用 vector_memory.enabled。".into()),
                progress: None,
            });
        }

        if self
            .migration_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(MigrationOutcome {
                ok: false,
                running: true,
                paused: false,
                paused_by_user: false,
                pause_reason: String::new(),
                blocked_by_checkpoint: false,
                need_rebuild: false,
                resumed_from_checkpoint: false,
                reset_from_empty_collection: false,
                rows: 0,
                docs: 0,
                elapsed_ms: 0,
                error: Some("已有向量迁移/重建任务正在运行。".into()),
                progress: None,
            });
        }

        let ctrl = Arc::new(PauseControl::new());
        *self.active_control.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&ctrl));
        let res = self.run_migration_inner(opts, ctrl).await;
        *self.active_control.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.migration_running.store(false, Ordering::Release);
        res
    }

    async fn run_migration_inner(
        &self,
        opts: MigrationOptions,
        ctrl: Arc<PauseControl>,
    ) -> Result<MigrationOutcome, VectorError> {
        let started = Instant::now();
        let emb = self.ensure_embedder()?;
        let model_name = emb.model_name().to_string();
        let batch_size = opts
            .batch_size
            .unwrap_or(VECTOR_MIGRATION_BATCH_SIZE)
            .clamp(1, 500);
        let counts = self.db.get_vector_source_counts().await?;
        let existing = self.read_migration_state().await?;

        if opts.rebuild
            && opts.protect_checkpoint
            && !opts.force_rebuild
            && existing
                .as_ref()
                .is_some_and(|s| s.has_protected_checkpoint(&model_name))
        {
            let progress = summarize_vector_progress(existing.as_ref(), Some(&counts));
            return Ok(MigrationOutcome {
                ok: false,
                running: false,
                paused: false,
                paused_by_user: false,
                pause_reason: String::new(),
                blocked_by_checkpoint: true,
                need_rebuild: false,
                resumed_from_checkpoint: false,
                reset_from_empty_collection: false,
                rows: 0,
                docs: 0,
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some(format!(
                    "检测到未完成的向量索引断点（累计 {}/{} 行，{}%），为防止误清空进度已拦截重建。",
                    progress.indexed_rows, progress.total_rows, progress.percent
                )),
                progress: Some(progress),
            });
        }

        if !opts.rebuild
            && let Some(ref st) = existing
            && !st.is_compatible(&model_name)
        {
            return Ok(MigrationOutcome {
                ok: false,
                running: false,
                paused: false,
                paused_by_user: false,
                pause_reason: String::new(),
                blocked_by_checkpoint: false,
                need_rebuild: true,
                resumed_from_checkpoint: false,
                reset_from_empty_collection: false,
                rows: 0,
                docs: 0,
                elapsed_ms: started.elapsed().as_millis() as u64,
                error: Some("向量索引版本或 embedding 模型已变化，请执行向量重建。".into()),
                progress: None,
            });
        }

        let mut resumed_from_checkpoint = false;
        let mut reset_from_empty_collection = false;
        let mut state = if opts.rebuild {
            self.store
                .reset_for_rebuild(emb.provider_kind(), &model_name, emb.dimension())
                .await?;
            VectorIndexState::new(&model_name, "rebuild")
        } else if let Some(st) = existing {
            resumed_from_checkpoint = st.completed_at.is_empty() && st.has_progress();
            let expected_docs: usize = st.indexed_docs.values().sum();
            let meta = self.store.get_meta().await?;
            if expected_docs > 0 && meta.doc_count == 0 {
                reset_from_empty_collection = true;
                resumed_from_checkpoint = false;
                VectorIndexState::new(&model_name, &st.mode)
            } else {
                st
            }
        } else {
            VectorIndexState::new(&model_name, "migrate")
        };

        state.completed_at.clear();
        state.paused = false;
        state.paused_by_user = false;
        state.paused_reason.clear();
        state.paused_at.clear();
        self.write_migration_state(&mut state).await?;

        let ai_name = self.config_store.get().ai_name.clone();
        let mut run_rows = 0usize;
        let mut run_docs = 0usize;

        let finalize_paused = |mut st: VectorIndexState, rows: usize, docs: usize| {
            let ctrl_ref = Arc::clone(&ctrl);
            let counts_snapshot = counts.clone();
            async move {
                let reason = ctrl_ref
                    .reason
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let by_user = ctrl_ref.by_user.load(Ordering::Acquire);
                st.completed_at.clear();
                st.paused = true;
                st.paused_by_user = by_user;
                st.paused_reason = if reason.is_empty() {
                    "paused".into()
                } else {
                    reason.clone()
                };
                st.paused_at = db_utc_timestamp();
                self.write_migration_state(&mut st).await?;
                let progress = summarize_vector_progress(Some(&st), Some(&counts_snapshot));
                Ok(MigrationOutcome {
                    ok: true,
                    running: false,
                    paused: true,
                    paused_by_user: by_user,
                    pause_reason: st.paused_reason,
                    blocked_by_checkpoint: false,
                    need_rebuild: false,
                    resumed_from_checkpoint,
                    reset_from_empty_collection,
                    rows,
                    docs,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    error: None,
                    progress: Some(progress),
                })
            }
        };

        // 1. user_histories
        loop {
            if ctrl.is_stopped() {
                return finalize_paused(state, run_rows, run_docs).await;
            }
            let last_id = state.last_ids.get("user_histories").copied().unwrap_or(0);
            let rows = self.db.get_vector_history_rows_after(last_id, batch_size).await?;
            if rows.is_empty() {
                break;
            }
            let mut max_id = last_id;
            let mut docs = Vec::new();
            for r in &rows {
                max_id = max_id.max(r.id);
                docs.extend(build_history_row_vector_docs(r, &ai_name));
            }
            if !docs.is_empty() {
                let texts: Vec<String> = docs.iter().map(|d| d.text.clone()).collect();
                let vecs = emb.embed_batch(&texts).await?;
                self.store
                    .upsert_documents(emb.provider_kind(), &model_name, &docs, &vecs, None)
                    .await?;
            }
            run_rows += rows.len();
            run_docs += docs.len();
            state.last_ids.insert("user_histories".into(), max_id);
            *state.indexed_rows.entry("user_histories".into()).or_insert(0) += rows.len();
            *state.indexed_docs.entry("user_histories".into()).or_insert(0) += docs.len();
            self.write_migration_state(&mut state).await?;
        }

        // 2. group_message_logs
        loop {
            if ctrl.is_stopped() {
                return finalize_paused(state, run_rows, run_docs).await;
            }
            let last_id = state.last_ids.get("group_message_logs").copied().unwrap_or(0);
            let rows = self
                .db
                .get_vector_group_message_rows_after(last_id, batch_size)
                .await?;
            if rows.is_empty() {
                break;
            }
            let mut max_id = last_id;
            let mut docs = Vec::new();
            for r in &rows {
                max_id = max_id.max(r.id);
                docs.extend(build_group_message_vector_docs(r));
            }
            if !docs.is_empty() {
                let texts: Vec<String> = docs.iter().map(|d| d.text.clone()).collect();
                let vecs = emb.embed_batch(&texts).await?;
                self.store
                    .upsert_documents(emb.provider_kind(), &model_name, &docs, &vecs, None)
                    .await?;
            }
            run_rows += rows.len();
            run_docs += docs.len();
            state.last_ids.insert("group_message_logs".into(), max_id);
            *state.indexed_rows.entry("group_message_logs".into()).or_insert(0) += rows.len();
            *state.indexed_docs.entry("group_message_logs".into()).or_insert(0) += docs.len();
            self.write_migration_state(&mut state).await?;
        }

        // 3. memory_checkpoints
        let half_batch = (batch_size / 2).max(1);
        loop {
            if ctrl.is_stopped() {
                return finalize_paused(state, run_rows, run_docs).await;
            }
            let last_id = state.last_ids.get("memory_checkpoints").copied().unwrap_or(0);
            let rows = self
                .db
                .get_vector_checkpoint_rows_after(last_id, half_batch)
                .await?;
            if rows.is_empty() {
                break;
            }
            let mut max_id = last_id;
            let mut docs = Vec::new();
            for r in &rows {
                max_id = max_id.max(r.id);
                docs.extend(build_checkpoint_row_vector_docs(r));
            }
            if !docs.is_empty() {
                let texts: Vec<String> = docs.iter().map(|d| d.text.clone()).collect();
                let vecs = emb.embed_batch(&texts).await?;
                self.store
                    .upsert_documents(emb.provider_kind(), &model_name, &docs, &vecs, None)
                    .await?;
            }
            run_rows += rows.len();
            run_docs += docs.len();
            state.last_ids.insert("memory_checkpoints".into(), max_id);
            *state.indexed_rows.entry("memory_checkpoints".into()).or_insert(0) += rows.len();
            *state.indexed_docs.entry("memory_checkpoints".into()).or_insert(0) += docs.len();
            self.write_migration_state(&mut state).await?;
        }

        // 4. summary_cache
        loop {
            if ctrl.is_stopped() {
                return finalize_paused(state, run_rows, run_docs).await;
            }
            let last_id = state.last_ids.get("summary_cache").copied().unwrap_or(0);
            let rows = self
                .db
                .get_vector_summary_rows_after(last_id, half_batch)
                .await?;
            if rows.is_empty() {
                break;
            }
            let mut max_id = last_id;
            let mut docs = Vec::new();
            for r in &rows {
                max_id = max_id.max(r.id);
                docs.extend(build_summary_row_vector_docs(r));
            }
            if !docs.is_empty() {
                let texts: Vec<String> = docs.iter().map(|d| d.text.clone()).collect();
                let vecs = emb.embed_batch(&texts).await?;
                self.store
                    .upsert_documents(emb.provider_kind(), &model_name, &docs, &vecs, None)
                    .await?;
            }
            run_rows += rows.len();
            run_docs += docs.len();
            state.last_ids.insert("summary_cache".into(), max_id);
            *state.indexed_rows.entry("summary_cache".into()).or_insert(0) += rows.len();
            *state.indexed_docs.entry("summary_cache".into()).or_insert(0) += docs.len();
            self.write_migration_state(&mut state).await?;
        }

        // 5. user_profiles
        let profiles = self.db.get_vector_profile_rows().await?;
        let mut p_rows = 0usize;
        let mut p_docs = 0usize;
        for batch in profiles.chunks(batch_size) {
            if ctrl.is_stopped() {
                return finalize_paused(state, run_rows, run_docs).await;
            }
            let docs: Vec<VectorDocument> = batch
                .iter()
                .flat_map(build_profile_row_vector_docs)
                .collect();
            if !docs.is_empty() {
                let texts: Vec<String> = docs.iter().map(|d| d.text.clone()).collect();
                let vecs = emb.embed_batch(&texts).await?;
                self.store
                    .upsert_documents(emb.provider_kind(), &model_name, &docs, &vecs, None)
                    .await?;
            }
            p_rows += batch.len();
            p_docs += docs.len();
            run_rows += batch.len();
            run_docs += docs.len();
            state.indexed_rows.insert("user_profiles".into(), p_rows);
            state.indexed_docs.insert("user_profiles".into(), p_docs);
            self.write_migration_state(&mut state).await?;
        }

        state.completed_at = db_utc_timestamp();
        state.paused = false;
        state.paused_by_user = false;
        state.paused_reason.clear();
        state.paused_at.clear();
        self.write_migration_state(&mut state).await?;
        let progress = summarize_vector_progress(Some(&state), Some(&counts));

        Ok(MigrationOutcome {
            ok: true,
            running: false,
            paused: false,
            paused_by_user: false,
            pause_reason: String::new(),
            blocked_by_checkpoint: false,
            need_rebuild: false,
            resumed_from_checkpoint,
            reset_from_empty_collection,
            rows: run_rows,
            docs: run_docs,
            elapsed_ms: started.elapsed().as_millis() as u64,
            error: None,
            progress: Some(progress),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::chunker::{
        VECTOR_TEXT_CHUNK_CHARS, VECTOR_TEXT_CHUNK_OVERLAP, build_doc_id, split_text_chunks,
    };
    use crate::embedder::{
        DeterministicHashEmbedder, EmbedderKind, LocalOnnxEmbedder, RemoteApiEmbedder,
    };
    use an0_config::{LocalOnnxEmbeddingConfig, RemoteApiEmbeddingConfig, RuntimePaths};
    use an0_storage::HistoryTurnInput;
    use axum::{Json, Router, http::StatusCode, routing::post};
    use serde_json::json;
    use tempfile::TempDir;

    fn make_engine(
        dir: &TempDir,
        emb: Arc<dyn Embedder>,
    ) -> (Arc<An0Db>, Arc<VectorStore>, Arc<VectorMemoryEngine>) {
        let paths = RuntimePaths::from_root(dir.path());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_file("models_config.yaml"),
            r#"
providers:
  - id: p1
    name: P1
    base_url: "http://127.0.0.1:1/v1"
    api_key: "sk-test"
models:
  - id: m1
    provider: p1
model_groups:
  flash:
    chat_models: [m1]
---
vector_memory:
  enabled: true
"#,
        )
        .unwrap();
        let cfg = Arc::new(ConfigStore::load(paths.clone()).unwrap());
        let db = Arc::new(An0Db::open(paths.an0_db_file()).unwrap());
        let store = Arc::new(VectorStore::open(paths.vectors_db_file()).unwrap());
        let engine = Arc::new(VectorMemoryEngine::new(
            cfg,
            Arc::clone(&db),
            Arc::clone(&store),
            Some(emb),
        ));
        (db, store, engine)
    }

    #[test]
    fn chunking_and_doc_id_compression_match_legacy_rules() {
        let long_para = "Rust向量检索引擎".repeat(240); // 10 * 240 = 2400 chars > 1600
        let chunks = split_text_chunks(&long_para, VECTOR_TEXT_CHUNK_CHARS, VECTOR_TEXT_CHUNK_OVERLAP);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].chars().count(), 1600);
        // Step = 1600 - 180 = 1420 -> second chunk length = 2400 - 1420 = 980
        assert_eq!(chunks[1].chars().count(), 980);

        let short_id = build_doc_id("user_history", "42:chunk:0", "hello");
        assert_eq!(short_id, "user_history:42:chunk:0");

        let huge_source_id = "x".repeat(250);
        let compressed = build_doc_id("user_history", &huge_source_id, "hello");
        assert!(compressed.starts_with("user_history:"));
        assert!(compressed.len() < 100);
    }

    #[tokio::test]
    async fn excludes_draw_only_and_enforces_strict_sql_permission_isolation() {
        let tmp = TempDir::new().unwrap();
        let emb = Arc::new(DeterministicHashEmbedder::new("test-zh-v1", 64));
        let (db, store, engine) = make_engine(&tmp, emb);

        // Alice private chat + draw_only turn (draw_only MUST NOT be indexed - Redline #8!)
        db.append_conversation_turns(
            "alice",
            vec![
                HistoryTurnInput {
                    role: "user".into(),
                    parts: json!([{"text": "我的专属服务器部署在东京节点 10.20.30.40"}]),
                    meta: json!({"source": "mobile_chat"}),
                    date_str: Some("2026-12-31".into()),
                    created_at: None,
                },
                HistoryTurnInput {
                    role: "model".into(),
                    parts: json!([{"text": "仅绘图机密提示词 cyber secret"}]),
                    meta: json!({"source": "mobile_chat", "draw_only": true}),
                    date_str: Some("2026-12-31".into()),
                    created_at: None,
                },
            ],
        )
        .await
        .unwrap();

        // Bob private profile & history
        db.upsert_user_profile("bob", "Bob的私密个人档案：喜欢吃抹茶蛋糕，密码提示在抽屉").await.unwrap();

        // Group 1001 & Group 2002 ambient logs
        db.save_group_message_log(
            "1001", "m1", None, "charlie", "Charlie",
            "今天一〇零一群讨论了 Rust 编译器重构方案", &json!([]), None, false, false,
        )
        .await
        .unwrap();
        db.save_group_message_log(
            "2002", "m2", None, "dave", "Dave",
            "二〇二二群的私下聚餐安排在周五晚上", &json!([]), None, false, false,
        )
        .await
        .unwrap();

        let mig = engine.migrate_from_sqlite(MigrationOptions::default()).await.unwrap();
        assert!(mig.ok);
        // 1 Alice turn (draw_only skipped!) + 2 group logs + 1 Bob profile = 4 docs
        assert_eq!(store.get_meta().await.unwrap().doc_count, 4);

        // 1) draw_only turn is completely absent
        let draw_hits = engine
            .search(
                "仅绘图机密提示词 cyber secret",
                10,
                SearchPermissionFilter {
                    actor_user_id: "alice".into(),
                    is_master: true,
                    allow_cross_group: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!draw_hits.iter().any(|h| h.text.contains("cyber secret")));

        // 2) Ordinary mobile user Alice CANNOT see Bob's profile or other groups' messages,
        //    and cross-user/cross-group args are rejected!
        let denied = engine
            .execute_memory_search_tool(&MemorySearchArgs {
                query: "抹茶蛋糕".into(),
                requested_user_id: Some("bob".into()),
                actor_user_id: "alice".into(),
                is_mobile: true,
                is_master: false,
                ..Default::default()
            })
            .await;
        assert!(denied.is_err());

        // Ordinary mobile user requesting `all` gets auto-downgraded to `my_memory`
        let alice_res = engine
            .execute_memory_search_tool(&MemorySearchArgs {
                query: "东京节点".into(),
                scope: Some("all".into()),
                actor_user_id: "alice".into(),
                is_mobile: true,
                is_master: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(alice_res.scope, "my_memory");
        assert_eq!(alice_res.scope_downgraded_from.as_deref(), Some("all"));
        assert_eq!(alice_res.hits.len(), 1);
        assert!(alice_res.hits[0].text.contains("东京节点"));

        // 3) CRITICAL PRIVACY RULE: Even Master with `scope = all` (without explicit `requested_user_id = bob`)
        //    CAN recall cross-group `group_message`s, but MUST NOT leak Bob's private profile!
        let master_all = engine
            .execute_memory_search_tool(&MemorySearchArgs {
                query: "抹茶蛋糕 周五晚上".into(),
                scope: Some("all".into()),
                actor_user_id: "alice".into(),
                is_mobile: true,
                is_master: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!master_all.hits.iter().any(|h| h.text.contains("抹茶蛋糕")));
        assert!(master_all.hits.iter().any(|h| h.text.contains("周五晚上")));

        // When Master explicitly specifies `requested_user_id = bob` (`user_memory`), Bob's profile IS returned
        let master_bob = engine
            .execute_memory_search_tool(&MemorySearchArgs {
                query: "抹茶蛋糕".into(),
                scope: Some("user_memory".into()),
                requested_user_id: Some("bob".into()),
                actor_user_id: "alice".into(),
                is_mobile: true,
                is_master: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(master_bob.hits.iter().any(|h| h.text.contains("抹茶蛋糕")));
    }

    #[tokio::test]
    async fn model_dimension_guardrail_and_checkpoint_protection_work() {
        let tmp = TempDir::new().unwrap();
        let emb64 = Arc::new(DeterministicHashEmbedder::new("model-a", 64));
        let (db, _store, engine) = make_engine(&tmp, emb64);

        for i in 0..5 {
            db.append_conversation_turns(
                "u1",
                vec![HistoryTurnInput {
                    role: "user".into(),
                    parts: json!([{"text": format!("测试断点续传记录编号 {i}")}]),
                    meta: json!({"source": "mobile_chat"}),
                    date_str: Some("2026-12-31".into()),
                    created_at: None,
                }],
            )
            .await
            .unwrap();
        }
        let done = engine.migrate_from_sqlite(MigrationOptions::default()).await.unwrap();
        assert!(done.ok);

        // Switching to a 128-dim model MUST trigger ModelDimensionMismatch until rebuild=true!
        engine.set_embedder(Some(Arc::new(DeterministicHashEmbedder::new("model-b", 128))));
        let err = engine
            .search(
                "测试断点续传",
                5,
                SearchPermissionFilter {
                    actor_user_id: "u1".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, VectorError::ModelDimensionMismatch { .. }));

        // Rebuild with new 128d model succeeds and unlocks search!
        let rebuilt = engine
            .migrate_from_sqlite(MigrationOptions {
                rebuild: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(rebuilt.ok);
        let hits = engine
            .search(
                "测试断点续传记录",
                5,
                SearchPermissionFilter {
                    actor_user_id: "u1".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 5);

        // Simulate an incomplete checkpoint with progress -> protect_checkpoint blocks accidental rebuild!
        let mut partial = VectorIndexState::new("model-b", "migrate");
        partial.last_ids.insert("user_histories".into(), 2);
        partial.indexed_rows.insert("user_histories".into(), 2);
        partial.paused = true;
        partial.paused_by_user = true;
        engine
            .store()
            .set_raw_meta_key(MIGRATION_STATE_META_KEY, &serde_json::to_string(&partial).unwrap())
            .await
            .unwrap();

        let blocked = engine
            .migrate_from_sqlite(MigrationOptions {
                rebuild: true,
                protect_checkpoint: true,
                force_rebuild: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!blocked.ok);
        assert!(blocked.blocked_by_checkpoint);
    }

    #[tokio::test]
    async fn remote_api_embedder_auto_locks_dimension_and_local_onnx_validates_paths() {
        // 1) LocalOnnx validation when paths missing
        let bad_onnx = LocalOnnxEmbedder::load(&LocalOnnxEmbeddingConfig::default(), 16);
        assert!(matches!(bad_onnx, Err(VectorError::Config(_))));

        // 2) RemoteApiEmbedder against real local axum OpenAI-compatible `/v1/embeddings` server
        let app = Router::new().route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let inputs = body["input"].as_array().unwrap();
                assert!(inputs[0].as_str().unwrap().chars().count() <= MAX_QUERY_CHARS);
                let data: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(idx, val)| {
                        let s = val.as_str().unwrap_or("");
                        let v = if s.contains("Rust") {
                            vec![3.0, 4.0, 0.0, 0.0]
                        } else {
                            vec![0.0, 0.0, 5.0, 12.0]
                        };
                        json!({ "index": idx, "embedding": v })
                    })
                    .collect();
                (StatusCode::OK, Json(json!({ "data": data })))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let remote = Arc::new(
            RemoteApiEmbedder::new(
                &RemoteApiEmbeddingConfig {
                    base_url: format!("http://{addr}/v1"),
                    api_key: "sk-embed-test".into(),
                    model: "bge-m3".into(),
                    dimensions: None,
                    timeout_ms: 5000,
                    use_proxy: false,
                },
                2,
            )
            .unwrap(),
        );
        assert_eq!(remote.provider_kind(), EmbedderKind::RemoteApi);
        assert_eq!(remote.dimension(), None);

        let tmp = TempDir::new().unwrap();
        let (db, _store, engine) = make_engine(&tmp, remote.clone());
        db.append_conversation_turns(
            "u1",
            vec![HistoryTurnInput {
                role: "user".into(),
                parts: json!([{"text": "Rust 异步后端性能测试"}]),
                meta: json!({"source": "mobile_chat"}),
                date_str: Some("2026-12-31".into()),
                created_at: None,
            }],
        )
        .await
        .unwrap();
        assert!(engine.migrate_from_sqlite(MigrationOptions::default()).await.unwrap().ok);
        // Auto-locked to 4 dimensions and L2-normalized!
        assert_eq!(remote.dimension(), Some(4));

        // Oversized query (>4000 chars) is safely truncated and matches!
        let oversized = format!("Rust {}", "长文本".repeat(2000));
        let hits = engine
            .search(
                &oversized,
                3,
                SearchPermissionFilter {
                    actor_user_id: "u1".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!((hits[0].similarity - 1.0).abs() < 1e-5);
    }

    #[tokio::test]
    async fn warmed_quantized_index_matches_exact_ranking_permissions_and_live_sync() {
        let tmp = TempDir::new().unwrap();
        let embedder = Arc::new(DeterministicHashEmbedder::new("test-quant-v1", 64));
        let (db, store, engine) = make_engine(&tmp, embedder);

        db.append_conversation_turns(
            "alice",
            vec![HistoryTurnInput {
                role: "user".into(),
                parts: json!([{"text": "爱丽丝的私有量子计算实验笔记"}]),
                meta: json!({"source": "mobile_chat"}),
                date_str: Some("2026-12-31".into()),
                created_at: None,
            }],
        )
        .await
        .unwrap();
        db.append_conversation_turns(
            "bob",
            vec![HistoryTurnInput {
                role: "user".into(),
                parts: json!([{"text": "鲍勃的私有量子计算实验笔记"}]),
                meta: json!({"source": "mobile_chat"}),
                date_str: Some("2026-12-31".into()),
                created_at: None,
            }],
        )
        .await
        .unwrap();
        assert!(engine.migrate_from_sqlite(MigrationOptions::default()).await.unwrap().ok);

        // Warm the in-memory int8 quantized index synchronously
        let warmed = store.warm_index_sync().await.unwrap();
        assert_eq!(warmed, 2);

        // Strict permission isolation through fast path: alice MUST NOT see bob's private doc
        let alice_hits = engine
            .search(
                "量子计算实验笔记",
                5,
                SearchPermissionFilter {
                    actor_user_id: "alice".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(alice_hits.len(), 1);
        assert!(alice_hits[0].text.contains("爱丽丝"));

        // Live delete sync removes tombstoned doc from quantized index immediately
        let deleted = store
            .delete_where(VectorDeleteFilter {
                user_id: Some("alice".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        let after_del = engine
            .search(
                "量子计算实验笔记",
                5,
                SearchPermissionFilter {
                    actor_user_id: "alice".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(after_del.is_empty());
    }
}
