use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tracing::{info, warn};

use crate::chunker::{VectorDocument, VectorSource};
use crate::embedder::EmbedderKind;

#[derive(Debug, Error)]
pub enum VectorError {
    #[error("vector I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("vector SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("vector JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("vector storage error: {0}")]
    Storage(#[from] an0_storage::StorageError),
    #[error("vector config error: {0}")]
    Config(String),
    #[error("embedding error: {0}")]
    Embedding(String),
    #[error("task join error: {0}")]
    Join(String),
    #[error(
        "向量索引模型或维度已变更（库内: {stored_model} / {stored_dim}d，当前: {current_model} / {current_dim}d），请执行向量重建索引"
    )]
    ModelDimensionMismatch {
        stored_model: String,
        stored_dim: usize,
        current_model: String,
        current_dim: usize,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorStoreMeta {
    pub schema_version: u32,
    pub provider: String,
    pub model_name: String,
    pub embedding_dim: usize,
    pub doc_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchPermissionFilter {
    pub actor_user_id: String,
    pub current_group_id: String,
    pub is_master: bool,
    pub allow_cross_group: bool,
    pub requested_user_id: Option<String>,
    pub requested_group_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub row_id: Option<i64>,
    pub text: String,
    pub metadata: Value,
    pub similarity: f32,
    /// Cosine distance (`1.0 - similarity`) kept for legacy telemetry compatibility.
    pub distance: f32,
    pub label: String,
}

#[derive(Debug, Clone, Default)]
pub struct VectorDeleteFilter {
    pub doc_key: Option<String>,
    pub bucket_key: Option<String>,
    pub source: Option<VectorSource>,
    pub user_id: Option<String>,
    pub group_id: Option<String>,
}

impl VectorDeleteFilter {
    pub fn is_empty(&self) -> bool {
        self.doc_key.is_none()
            && self.bucket_key.is_none()
            && self.source.is_none()
            && self.user_id.is_none()
            && self.group_id.is_none()
    }
}

pub fn encode_f32_le(vec: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vec.len() * 4);
    for &v in vec {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

/// 8-lane unrolled f32 dot product over L2-normalized vectors (auto-vectorized by LLVM to AVX2/FMA/SSE2
/// while keeping `unsafe_code = "forbid"`).
pub fn cosine_similarity_f32(query: &[f32], blob_le: &[u8]) -> f32 {
    if blob_le.len() != query.len() * 4 || query.is_empty() {
        return -1.0;
    }
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;

    let (chunks_q, rem_q) = query.as_chunks::<8>();
    let (chunks_b, rem_b) = blob_le.as_chunks::<32>();

    for (q, b) in chunks_q.iter().zip(chunks_b.iter()) {
        let v0 = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let v1 = f32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        let v2 = f32::from_le_bytes([b[8], b[9], b[10], b[11]]);
        let v3 = f32::from_le_bytes([b[12], b[13], b[14], b[15]]);
        let v4 = f32::from_le_bytes([b[16], b[17], b[18], b[19]]);
        let v5 = f32::from_le_bytes([b[20], b[21], b[22], b[23]]);
        let v6 = f32::from_le_bytes([b[24], b[25], b[26], b[27]]);
        let v7 = f32::from_le_bytes([b[28], b[29], b[30], b[31]]);

        s0 += q[0] * v0 + q[4] * v4;
        s1 += q[1] * v1 + q[5] * v5;
        s2 += q[2] * v2 + q[6] * v6;
        s3 += q[3] * v3 + q[7] * v7;
    }

    let mut tail = 0.0f32;
    let (rem_b_chunks, _) = rem_b.as_chunks::<4>();
    for (&qv, &b) in rem_q.iter().zip(rem_b_chunks.iter()) {
        let v = f32::from_le_bytes(b);
        tail += qv * v;
    }
    ((s0 + s1) + (s2 + s3) + tail).clamp(-1.0, 1.0)
}

pub fn source_label_from_meta(source: &str, group_id: &str, role: &str, metadata: &Value) -> String {
    match source {
        "group_message" => {
            if group_id.is_empty() {
                "群聊".to_string()
            } else {
                format!("群聊 {group_id}")
            }
        }
        "user_history" => {
            if role == "model" {
                "普通对话/AI回复".to_string()
            } else {
                "普通对话/用户".to_string()
            }
        }
        "summary_cache" => "增量总结".to_string(),
        "memory_checkpoint" => {
            if metadata.get("checkpoint_type").and_then(Value::as_str) == Some("full") {
                "全量总结".to_string()
            } else {
                "记忆锚点".to_string()
            }
        }
        "user_profile" => "个人档案".to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => "记忆".to_string(),
    }
}

/// Secondary defense-in-depth permission check matching `canReadHit` in `vector_memory.js`.
pub fn can_read_hit(
    source: &str,
    row_user_id: &str,
    row_group_id: &str,
    filter: &SearchPermissionFilter,
) -> bool {
    let actor = filter.actor_user_id.trim();
    let cur_group = filter.current_group_id.trim();
    let allow_cross_group = filter.allow_cross_group && filter.is_master;
    let req_uid = filter.requested_user_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let req_gid = filter.requested_group_id.as_deref().map(str::trim).filter(|s| !s.is_empty());

    if let Some(u) = req_uid
        && row_user_id != u
    {
        return false;
    }
    if let Some(g) = req_gid
        && row_group_id != g
    {
        return false;
    }

    match source {
        "group_message" => {
            if allow_cross_group {
                return true;
            }
            (!cur_group.is_empty() && row_group_id == cur_group)
                || (!actor.is_empty() && row_user_id == actor)
        }
        "user_history" | "summary_cache" | "memory_checkpoint" | "user_profile" => {
            if !actor.is_empty() && row_user_id == actor {
                return true;
            }
            filter.is_master && req_uid.is_some_and(|u| row_user_id == u)
        }
        _ => false,
    }
}

const SRC_GROUP_MESSAGE: u8 = 0;
const SRC_USER_HISTORY: u8 = 1;
const SRC_MEMORY_CHECKPOINT: u8 = 2;
const SRC_SUMMARY_CACHE: u8 = 3;
const SRC_USER_PROFILE: u8 = 4;
const SRC_UNKNOWN: u8 = 255;

fn encode_source_tag(source: &str) -> u8 {
    match source {
        "group_message" => SRC_GROUP_MESSAGE,
        "user_history" => SRC_USER_HISTORY,
        "memory_checkpoint" => SRC_MEMORY_CHECKPOINT,
        "summary_cache" => SRC_SUMMARY_CACHE,
        "user_profile" => SRC_USER_PROFILE,
        _ => SRC_UNKNOWN,
    }
}

#[derive(Default)]
struct StringInterner {
    to_id: HashMap<String, u32>,
    next_id: u32,
}

impl StringInterner {
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.to_id.get(s) {
            return id;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.to_id.insert(s.to_string(), id);
        id
    }

    fn lookup(&self, s: &str) -> Option<u32> {
        self.to_id.get(s).copied()
    }
}

#[derive(Clone, Copy)]
struct QuantDocEntry {
    rowid: i64,
    user_idx: u32,
    group_idx: u32,
    scale: f32,
    source_tag: u8,
    tombstone: bool,
}

/// Compact in-memory int8 scalar-quantized vector cache (~792 B/doc for 768d).
/// Phase 1 scans this cache in parallel across CPU cores to pick Top-K candidates (<50ms for 760k docs);
/// Phase 2 hydrates only those candidates from SQLite and re-ranks by exact `f32` cosine similarity.
struct QuantizedVectorIndex {
    model_name: String,
    dim: usize,
    users: StringInterner,
    groups: StringInterner,
    entries: Vec<QuantDocEntry>,
    rowid_to_slot: HashMap<i64, usize>,
    /// Contiguous row-major quantized vectors (`entries.len() * dim` bytes).
    vectors: Vec<i8>,
}

fn quantize_f32_slice(src: &[f32], dst: &mut [i8]) -> f32 {
    let mut max_abs = 0.0f32;
    for &v in src {
        let a = v.abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    let scale = (max_abs / 127.0).max(1e-7);
    let inv = 1.0 / scale;
    for (&v, out) in src.iter().zip(dst.iter_mut()) {
        *out = (v * inv).round().clamp(-127.0, 127.0) as i8;
    }
    scale
}

fn quantize_blob_le_into(blob: &[u8], dim: usize, dst: &mut Vec<i8>) -> Option<f32> {
    if blob.len() != dim * 4 || dim == 0 {
        return None;
    }
    let mut max_abs = 0.0f32;
    let (chunks, _) = blob.as_chunks::<4>();
    for &b in chunks {
        let a = f32::from_le_bytes(b).abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    let scale = (max_abs / 127.0).max(1e-7);
    let inv = 1.0 / scale;
    dst.reserve(dim);
    for &b in chunks {
        let v = f32::from_le_bytes(b);
        dst.push((v * inv).round().clamp(-127.0, 127.0) as i8);
    }
    Some(scale)
}

#[inline]
fn dot_i8_unrolled(q: &[i8], d: &[i8]) -> i32 {
    let mut s0 = 0i32;
    let mut s1 = 0i32;
    let mut s2 = 0i32;
    let mut s3 = 0i32;
    let (qc, qr) = q.as_chunks::<8>();
    let (dc, dr) = d.as_chunks::<8>();
    for (a, b) in qc.iter().zip(dc.iter()) {
        s0 += i32::from(a[0]) * i32::from(b[0]) + i32::from(a[4]) * i32::from(b[4]);
        s1 += i32::from(a[1]) * i32::from(b[1]) + i32::from(a[5]) * i32::from(b[5]);
        s2 += i32::from(a[2]) * i32::from(b[2]) + i32::from(a[6]) * i32::from(b[6]);
        s3 += i32::from(a[3]) * i32::from(b[3]) + i32::from(a[7]) * i32::from(b[7]);
    }
    let mut tail = 0i32;
    for (&a, &b) in qr.iter().zip(dr.iter()) {
        tail += i32::from(a) * i32::from(b);
    }
    (s0 + s1) + (s2 + s3) + tail
}

impl QuantizedVectorIndex {
    fn build_from_conn(conn: &Connection) -> Result<Option<Self>, VectorError> {
        let meta = read_store_meta(conn)?;
        if meta.doc_count == 0 || meta.embedding_dim == 0 || meta.model_name.is_empty() {
            return Ok(None);
        }
        let dim = meta.embedding_dim;
        let mut users = StringInterner::default();
        let mut groups = StringInterner::default();
        let mut entries = Vec::with_capacity(meta.doc_count);
        let mut rowid_to_slot = HashMap::with_capacity(meta.doc_count);
        let mut vectors: Vec<i8> = Vec::with_capacity(meta.doc_count.saturating_mul(dim));

        let mut stmt = conn.prepare(
            "SELECT rowid, source, user_id, group_id, embedding FROM vector_docs",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let rowid: i64 = r.get(0)?;
            let source = r.get_ref(1)?.as_str().unwrap_or("");
            let uid = r.get_ref(2)?.as_str().unwrap_or("");
            let gid = r.get_ref(3)?.as_str().unwrap_or("");
            let blob = r.get_ref(4)?.as_blob().unwrap_or(&[]);
            let Some(scale) = quantize_blob_le_into(blob, dim, &mut vectors) else {
                continue;
            };
            let slot = entries.len();
            let user_idx = users.intern(uid);
            let group_idx = groups.intern(gid);
            entries.push(QuantDocEntry {
                rowid,
                user_idx,
                group_idx,
                scale,
                source_tag: encode_source_tag(source),
                tombstone: false,
            });
            rowid_to_slot.insert(rowid, slot);
        }
        Ok(Some(Self {
            model_name: meta.model_name,
            dim,
            users,
            groups,
            entries,
            rowid_to_slot,
            vectors,
        }))
    }

    fn approx_mem_mb(&self) -> usize {
        let vec_bytes = self.vectors.len();
        let meta_bytes = self.entries.len() * std::mem::size_of::<QuantDocEntry>();
        (vec_bytes + meta_bytes) / (1024 * 1024)
    }

    fn tombstone_rowids(&mut self, rowids: &[i64]) {
        for &rid in rowids {
            if let Some(slot) = self.rowid_to_slot.remove(&rid)
                && let Some(e) = self.entries.get_mut(slot)
            {
                e.tombstone = true;
            }
        }
    }

    fn upsert_entry(
        &mut self,
        rowid: i64,
        source: &str,
        user_id: &str,
        group_id: &str,
        embedding: &[f32],
    ) {
        if embedding.len() != self.dim {
            return;
        }
        let user_idx = self.users.intern(user_id);
        let group_idx = self.groups.intern(group_id);
        let source_tag = encode_source_tag(source);
        if let Some(&slot) = self.rowid_to_slot.get(&rowid) {
            let start = slot * self.dim;
            let scale = quantize_f32_slice(embedding, &mut self.vectors[start..start + self.dim]);
            self.entries[slot] = QuantDocEntry {
                rowid,
                user_idx,
                group_idx,
                scale,
                source_tag,
                tombstone: false,
            };
        } else {
            let slot = self.entries.len();
            let start = self.vectors.len();
            self.vectors.resize(start + self.dim, 0);
            let scale = quantize_f32_slice(embedding, &mut self.vectors[start..start + self.dim]);
            self.entries.push(QuantDocEntry {
                rowid,
                user_idx,
                group_idx,
                scale,
                source_tag,
                tombstone: false,
            });
            self.rowid_to_slot.insert(rowid, slot);
        }
    }

    fn search_top_rowids(
        &self,
        query: &[f32],
        k_candidates: usize,
        filter: &SearchPermissionFilter,
    ) -> Vec<i64> {
        let n = self.entries.len();
        if n == 0 || query.len() != self.dim || k_candidates == 0 {
            return Vec::new();
        }
        let actor_str = filter.actor_user_id.trim();
        let cur_group_str = filter.current_group_id.trim();
        let allow_cross_group = filter.allow_cross_group && filter.is_master;
        let req_uid_str = filter
            .requested_user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let req_gid_str = filter
            .requested_group_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let req_uid_idx = match req_uid_str {
            Some(u) => match self.users.lookup(u) {
                Some(idx) => Some(idx),
                None => return Vec::new(),
            },
            None => None,
        };
        let req_gid_idx = match req_gid_str {
            Some(g) => match self.groups.lookup(g) {
                Some(idx) => Some(idx),
                None => return Vec::new(),
            },
            None => None,
        };
        let actor_idx = if actor_str.is_empty() {
            None
        } else {
            self.users.lookup(actor_str)
        };
        let cur_group_idx = if cur_group_str.is_empty() {
            None
        } else {
            self.groups.lookup(cur_group_str)
        };
        let is_master = filter.is_master;

        let mut q_i8 = vec![0i8; self.dim];
        let _q_scale = quantize_f32_slice(query, &mut q_i8);
        let dim = self.dim;
        let entries = &self.entries;
        let vectors = &self.vectors;

        let scan_range = |range: std::ops::Range<usize>| -> Vec<(f32, i64)> {
            let mut local_top: Vec<(f32, i64)> = Vec::with_capacity(k_candidates + 1);
            for slot in range {
                let e = entries[slot];
                if e.tombstone {
                    continue;
                }
                if let Some(u) = req_uid_idx
                    && e.user_idx != u
                {
                    continue;
                }
                if let Some(g) = req_gid_idx
                    && e.group_idx != g
                {
                    continue;
                }
                let readable = match e.source_tag {
                    SRC_GROUP_MESSAGE => {
                        allow_cross_group
                            || cur_group_idx.is_some_and(|g| e.group_idx == g)
                            || actor_idx.is_some_and(|a| e.user_idx == a)
                    }
                    SRC_USER_HISTORY | SRC_SUMMARY_CACHE | SRC_MEMORY_CHECKPOINT | SRC_USER_PROFILE => {
                        actor_idx.is_some_and(|a| e.user_idx == a)
                            || (is_master && req_uid_idx.is_some_and(|u| e.user_idx == u))
                    }
                    _ => false,
                };
                if !readable {
                    continue;
                }
                let base = slot * dim;
                let dot = dot_i8_unrolled(&q_i8, &vectors[base..base + dim]);
                let score = (dot as f32) * e.scale;
                if local_top.len() == k_candidates
                    && local_top.last().is_some_and(|&(s, _)| score <= s)
                {
                    continue;
                }
                let pos = local_top
                    .iter()
                    .position(|&(s, _)| score > s)
                    .unwrap_or(local_top.len());
                local_top.insert(pos, (score, e.rowid));
                local_top.truncate(k_candidates);
            }
            local_top
        };

        let threads = if n < 4096 {
            1
        } else {
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(4)
                .clamp(1, 16)
        };

        let merged = if threads <= 1 {
            scan_range(0..n)
        } else {
            let chunk = n.div_ceil(threads);
            let mut partials: Vec<Vec<(f32, i64)>> = Vec::with_capacity(threads);
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(threads);
                for t in 0..threads {
                    let start = t * chunk;
                    if start >= n {
                        break;
                    }
                    let end = (start + chunk).min(n);
                    handles.push(s.spawn(move || scan_range(start..end)));
                }
                for h in handles {
                    if let Ok(part) = h.join() {
                        partials.push(part);
                    }
                }
            });
            let mut all: Vec<(f32, i64)> = partials.into_iter().flatten().collect();
            all.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal));
            all.truncate(k_candidates);
            all
        };

        merged.into_iter().map(|(_, rowid)| rowid).collect()
    }
}

enum WarmupDelta {
    Reset,
    Delete(Vec<i64>),
    Upsert {
        model_name: String,
        dim: usize,
        entries: Vec<(i64, String, String, String, Vec<f32>)>,
    },
}

pub struct VectorStore {
    conn: Arc<Mutex<Connection>>,
    db_path: PathBuf,
    quant_index: Arc<RwLock<Option<QuantizedVectorIndex>>>,
    pending_deltas: Arc<Mutex<Option<Vec<WarmupDelta>>>>,
    warming: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
}

impl VectorStore {
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, VectorError> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&db_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600));
        }
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA wal_autocheckpoint = 1000;

             CREATE TABLE IF NOT EXISTS vector_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS vector_docs (
                 doc_id TEXT PRIMARY KEY,
                 doc_key TEXT NOT NULL,
                 bucket_key TEXT NOT NULL DEFAULT '',
                 source TEXT NOT NULL,
                 user_id TEXT NOT NULL DEFAULT '',
                 group_id TEXT NOT NULL DEFAULT '',
                 role TEXT NOT NULL DEFAULT '',
                 row_id INTEGER,
                 date_str TEXT NOT NULL DEFAULT '',
                 created_at TEXT NOT NULL DEFAULT '',
                 chunk_index INTEGER NOT NULL DEFAULT 0,
                 chunk_count INTEGER NOT NULL DEFAULT 1,
                 metadata_json TEXT NOT NULL DEFAULT '{}',
                 text TEXT NOT NULL,
                 embedding BLOB NOT NULL
             );

             CREATE INDEX IF NOT EXISTS idx_vec_doc_key     ON vector_docs(doc_key);
             CREATE INDEX IF NOT EXISTS idx_vec_bucket_key  ON vector_docs(bucket_key);
             CREATE INDEX IF NOT EXISTS idx_vec_user_source ON vector_docs(user_id, source);
             CREATE INDEX IF NOT EXISTS idx_vec_group       ON vector_docs(group_id, source);",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path,
            quant_index: Arc::new(RwLock::new(None)),
            pending_deltas: Arc::new(Mutex::new(None)),
            warming: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn has_warm_index(&self) -> bool {
        self.quant_index
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Apply queued warmup deltas onto a freshly built quantized index and install it atomically.
    /// Lock order invariant: always acquires `quant_index.write()` before `pending_deltas.lock()`.
    fn install_warmed_index(
        quant_index: &RwLock<Option<QuantizedVectorIndex>>,
        pending_deltas: &Mutex<Option<Vec<WarmupDelta>>>,
        mut idx: QuantizedVectorIndex,
    ) -> Option<(usize, usize, usize)> {
        let mut q_guard = quant_index.write().unwrap_or_else(|e| e.into_inner());
        let deltas = pending_deltas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_default();
        let mut applied_deltas = 0usize;
        for delta in deltas {
            match delta {
                WarmupDelta::Reset => {
                    return None;
                }
                WarmupDelta::Delete(rowids) => {
                    if !rowids.is_empty() {
                        idx.tombstone_rowids(&rowids);
                        applied_deltas += 1;
                    }
                }
                WarmupDelta::Upsert {
                    model_name,
                    dim,
                    entries,
                } => {
                    if idx.model_name != model_name || (dim > 0 && idx.dim != dim) {
                        return None;
                    }
                    for (rid, source, uid, gid, emb) in entries {
                        idx.upsert_entry(rid, &source, &uid, &gid, &emb);
                    }
                    applied_deltas += 1;
                }
            }
        }
        let count = idx.entries.len();
        let mb = idx.approx_mem_mb();
        *q_guard = Some(idx);
        Some((count, mb, applied_deltas))
    }

    /// Build the in-memory int8 quantized index asynchronously on a dedicated read-only SQLite
    /// connection so startup and live chat queries are never blocked.
    /// Concurrent writes arriving during warmup are captured as incremental deltas and replayed
    /// onto the warmed index rather than discarding it.
    pub fn warm_index_background(&self) {
        if self.quant_index.read().unwrap_or_else(|e| e.into_inner()).is_some() {
            return;
        }
        if self
            .warming
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_err()
        {
            return;
        }
        {
            let q_guard = self.quant_index.write().unwrap_or_else(|e| e.into_inner());
            if q_guard.is_some() {
                self.warming.store(false, AtomicOrdering::Release);
                return;
            }
            *self.pending_deltas.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
        }
        let db_path = self.db_path.clone();
        let quant_index = Arc::clone(&self.quant_index);
        let pending_deltas = Arc::clone(&self.pending_deltas);
        let warming = Arc::clone(&self.warming);
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let res = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(VectorError::from)
            .and_then(|ro| {
                let _ = ro.execute_batch("PRAGMA busy_timeout = 5000;");
                QuantizedVectorIndex::build_from_conn(&ro)
            });
            match res {
                Ok(Some(idx)) => {
                    if let Some((count, mb, applied)) =
                        Self::install_warmed_index(&quant_index, &pending_deltas, idx)
                    {
                        if applied > 0 {
                            info!(
                                "• 向量记忆 | 内存量化索引就绪: {} 条 (约 {} MB · {:.2}s · 增量追平 {} 批)",
                                count,
                                mb,
                                started.elapsed().as_secs_f64(),
                                applied,
                            );
                        } else {
                            info!(
                                "• 向量记忆 | 内存量化索引就绪: {} 条 (约 {} MB · {:.2}s)",
                                count,
                                mb,
                                started.elapsed().as_secs_f64(),
                            );
                        }
                    }
                }
                Ok(None) => {
                    let _q = quant_index.write().unwrap_or_else(|e| e.into_inner());
                    *pending_deltas.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                Err(e) => {
                    let _q = quant_index.write().unwrap_or_else(|e| e.into_inner());
                    *pending_deltas.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    warn!("• 向量记忆 | 内存量化索引预热跳过: {e}");
                }
            }
            warming.store(false, AtomicOrdering::Release);
        });
    }

    /// Synchronously build/refresh the in-memory quantized index (primarily for tests & diagnostics).
    pub async fn warm_index_sync(&self) -> Result<usize, VectorError> {
        let quant_index = Arc::clone(&self.quant_index);
        let pending_deltas = Arc::clone(&self.pending_deltas);
        self.with_conn(move |conn| {
            let built = QuantizedVectorIndex::build_from_conn(conn)?;
            let n = built.as_ref().map_or(0, |i| i.entries.len());
            let mut q = quant_index.write().unwrap_or_else(|e| e.into_inner());
            *pending_deltas.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *q = built;
            Ok(n)
        })
        .await
    }

    async fn with_conn<T, F>(&self, f: F) -> Result<T, VectorError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, VectorError> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut guard)
        })
        .await
        .map_err(|e| VectorError::Join(e.to_string()))?
    }

    pub async fn get_meta(&self) -> Result<VectorStoreMeta, VectorError> {
        self.with_conn(|conn| read_store_meta(conn)).await
    }

    pub async fn get_raw_meta_key(&self, key: &str) -> Result<Option<String>, VectorError> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            conn.query_row("SELECT value FROM vector_meta WHERE key = ?1", params![k], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .map_err(VectorError::from)
        })
        .await
    }

    pub async fn set_raw_meta_key(&self, key: &str, value: &str) -> Result<(), VectorError> {
        let k = key.to_string();
        let v = value.to_string();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO vector_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![k, v],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn remove_raw_meta_key(&self, key: &str) -> Result<(), VectorError> {
        let k = key.to_string();
        self.with_conn(move |conn| {
            conn.execute("DELETE FROM vector_meta WHERE key = ?1", params![k])?;
            Ok(())
        })
        .await
    }

    pub async fn reset_for_rebuild(
        &self,
        provider: EmbedderKind,
        model_name: &str,
        dim: Option<usize>,
    ) -> Result<(), VectorError> {
        let prov = match provider {
            EmbedderKind::LocalOnnx => "local_onnx",
            EmbedderKind::RemoteApi => "remote_api",
        }
        .to_string();
        let model = model_name.to_string();
        let quant_index = Arc::clone(&self.quant_index);
        let pending_deltas = Arc::clone(&self.pending_deltas);
        let generation = Arc::clone(&self.generation);
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM vector_docs", [])?;
            write_meta_kv(&tx, "schema_version", "2")?;
            write_meta_kv(&tx, "provider", &prov)?;
            write_meta_kv(&tx, "model_name", &model)?;
            write_meta_kv(&tx, "embedding_dim", &dim.unwrap_or(0).to_string())?;
            tx.commit()?;
            generation.fetch_add(1, AtomicOrdering::AcqRel);
            let mut q = quant_index.write().unwrap_or_else(|e| e.into_inner());
            *q = None;
            if let Some(ref mut queue) = *pending_deltas.lock().unwrap_or_else(|e| e.into_inner()) {
                queue.push(WarmupDelta::Reset);
            }
            Ok(())
        })
        .await
    }

    pub async fn upsert_documents(
        &self,
        provider: EmbedderKind,
        model_name: &str,
        docs: &[VectorDocument],
        embeddings: &[Vec<f32>],
        replace_filter: Option<VectorDeleteFilter>,
    ) -> Result<usize, VectorError> {
        if docs.len() != embeddings.len() {
            return Err(VectorError::Embedding(format!(
                "docs ({}) 与 embeddings ({}) 数量不一致",
                docs.len(),
                embeddings.len()
            )));
        }
        if docs.is_empty() && replace_filter.as_ref().is_none_or(VectorDeleteFilter::is_empty) {
            return Ok(0);
        }
        let dim = embeddings.first().map_or(0, Vec::len);
        for emb in embeddings {
            if emb.is_empty() || emb.len() != dim {
                return Err(VectorError::Embedding("批次内向量维度不一致或为空".into()));
            }
        }
        let prov = match provider {
            EmbedderKind::LocalOnnx => "local_onnx",
            EmbedderKind::RemoteApi => "remote_api",
        }
        .to_string();
        let model = model_name.to_string();
        let docs_owned = docs.to_vec();
        let embs_owned = embeddings.to_vec();
        let blobs: Vec<Vec<u8>> = embs_owned.iter().map(|v| encode_f32_le(v)).collect();
        let quant_index = Arc::clone(&self.quant_index);
        let pending_deltas = Arc::clone(&self.pending_deltas);
        let generation = Arc::clone(&self.generation);

        self.with_conn(move |conn| {
            let meta = read_store_meta(conn)?;
            if dim > 0 {
                enforce_model_dim_guardrail(&meta, &model, dim)?;
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let deleted_rowids = if let Some(ref f) = replace_filter
                && !f.is_empty()
            {
                execute_delete_filter(&tx, f)?
            } else {
                Vec::new()
            };
            if dim > 0 {
                write_meta_kv(&tx, "schema_version", "2")?;
                write_meta_kv(&tx, "provider", &prov)?;
                write_meta_kv(&tx, "model_name", &model)?;
                write_meta_kv(&tx, "embedding_dim", &dim.to_string())?;
            }
            let mut upserted_rowids: Vec<i64> = Vec::with_capacity(docs_owned.len());
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO vector_docs (
                        doc_id, doc_key, bucket_key, source, user_id, group_id, role, row_id,
                        date_str, created_at, chunk_index, chunk_count, metadata_json, text, embedding
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                     ON CONFLICT(doc_id) DO UPDATE SET
                        doc_key = excluded.doc_key,
                        bucket_key = excluded.bucket_key,
                        source = excluded.source,
                        user_id = excluded.user_id,
                        group_id = excluded.group_id,
                        role = excluded.role,
                        row_id = excluded.row_id,
                        date_str = excluded.date_str,
                        created_at = excluded.created_at,
                        chunk_index = excluded.chunk_index,
                        chunk_count = excluded.chunk_count,
                        metadata_json = excluded.metadata_json,
                        text = excluded.text,
                        embedding = excluded.embedding",
                )?;
                let mut rid_stmt =
                    tx.prepare("SELECT rowid FROM vector_docs WHERE doc_id = ?1")?;
                for (doc, blob) in docs_owned.iter().zip(blobs.iter()) {
                    let meta_str = serde_json::to_string(&doc.metadata)?;
                    stmt.execute(params![
                        doc.doc_id,
                        doc.doc_key,
                        doc.bucket_key,
                        doc.source.as_str(),
                        doc.user_id,
                        doc.group_id,
                        doc.role,
                        doc.row_id,
                        doc.date_str,
                        doc.created_at,
                        doc.chunk_index as i64,
                        doc.chunk_count as i64,
                        meta_str,
                        doc.text,
                        blob,
                    ])?;
                    let rid: i64 = rid_stmt.query_row(params![doc.doc_id], |r| r.get(0))?;
                    upserted_rowids.push(rid);
                }
            }
            tx.commit()?;
            generation.fetch_add(1, AtomicOrdering::AcqRel);
            {
                let mut guard = quant_index.write().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut idx) = *guard {
                    if idx.model_name == model && (dim == 0 || idx.dim == dim) {
                        if !deleted_rowids.is_empty() {
                            idx.tombstone_rowids(&deleted_rowids);
                        }
                        for ((doc, emb), &rid) in docs_owned
                            .iter()
                            .zip(embs_owned.iter())
                            .zip(upserted_rowids.iter())
                        {
                            idx.upsert_entry(
                                rid,
                                doc.source.as_str(),
                                &doc.user_id,
                                &doc.group_id,
                                emb,
                            );
                        }
                    } else {
                        *guard = None;
                    }
                } else if let Some(ref mut queue) =
                    *pending_deltas.lock().unwrap_or_else(|e| e.into_inner())
                {
                    if !deleted_rowids.is_empty() {
                        queue.push(WarmupDelta::Delete(deleted_rowids));
                    }
                    if !docs_owned.is_empty() {
                        let entries = docs_owned
                            .iter()
                            .zip(embs_owned.iter())
                            .zip(upserted_rowids.iter())
                            .map(|((doc, emb), &rid)| {
                                (
                                    rid,
                                    doc.source.as_str().to_string(),
                                    doc.user_id.clone(),
                                    doc.group_id.clone(),
                                    emb.clone(),
                                )
                            })
                            .collect();
                        queue.push(WarmupDelta::Upsert {
                            model_name: model,
                            dim,
                            entries,
                        });
                    }
                }
            }
            Ok(docs_owned.len())
        })
        .await
    }

    pub async fn delete_where(&self, filter: VectorDeleteFilter) -> Result<usize, VectorError> {
        if filter.is_empty() {
            return Ok(0);
        }
        let quant_index = Arc::clone(&self.quant_index);
        let pending_deltas = Arc::clone(&self.pending_deltas);
        let generation = Arc::clone(&self.generation);
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let deleted_rowids = execute_delete_filter(&tx, &filter)?;
            tx.commit()?;
            generation.fetch_add(1, AtomicOrdering::AcqRel);
            if !deleted_rowids.is_empty() {
                let mut guard = quant_index.write().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut idx) = *guard {
                    idx.tombstone_rowids(&deleted_rowids);
                } else if let Some(ref mut queue) =
                    *pending_deltas.lock().unwrap_or_else(|e| e.into_inner())
                {
                    queue.push(WarmupDelta::Delete(deleted_rowids.clone()));
                }
            }
            Ok(deleted_rowids.len())
        })
        .await
    }

    pub async fn search_by_embedding(
        &self,
        current_model: &str,
        query_embedding: &[f32],
        limit: usize,
        filter: SearchPermissionFilter,
    ) -> Result<Vec<SearchHit>, VectorError> {
        if query_embedding.is_empty() {
            return Ok(Vec::new());
        }
        let top_k = limit.clamp(1, 20);
        let q_vec = query_embedding.to_vec();
        let model = current_model.to_string();

        // Fast path: parallel in-memory int8 candidate scan -> exact f32 re-rank from SQLite.
        let fast_candidates: Option<Vec<i64>> = {
            let guard = self.quant_index.read().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().and_then(|idx| {
                if idx.model_name == model && idx.dim == q_vec.len() {
                    let k_cand = (top_k * 8).clamp(48, 128);
                    Some(idx.search_top_rowids(&q_vec, k_cand, &filter))
                } else {
                    None
                }
            })
        };

        if let Some(cand_rowids) = fast_candidates {
            if cand_rowids.is_empty() {
                return Ok(Vec::new());
            }
            return self
                .with_conn(move |conn| {
                    let mut stmt = conn.prepare(
                        "SELECT doc_id, source, user_id, group_id, role, row_id, metadata_json, text, embedding
                         FROM vector_docs WHERE rowid = ?1",
                    )?;
                    let mut seen_ids = HashSet::new();
                    let mut scored: Vec<SearchHit> = Vec::with_capacity(cand_rowids.len());
                    for rowid in cand_rowids {
                        let Some((doc_id, source, uid, gid, role, src_row_id, meta_raw, text, blob)) = stmt
                            .query_row(params![rowid], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, String>(3)?,
                                    r.get::<_, String>(4)?,
                                    r.get::<_, Option<i64>>(5)?,
                                    r.get::<_, String>(6)?,
                                    r.get::<_, String>(7)?,
                                    r.get::<_, Vec<u8>>(8)?,
                                ))
                            })
                            .optional()?
                        else {
                            continue;
                        };
                        if doc_id.is_empty()
                            || text.is_empty()
                            || !seen_ids.insert(doc_id.clone())
                            || !can_read_hit(&source, &uid, &gid, &filter)
                        {
                            continue;
                        }
                        let sim = cosine_similarity_f32(&q_vec, &blob);
                        let metadata: Value = serde_json::from_str(&meta_raw)
                            .unwrap_or_else(|_| Value::Object(Default::default()));
                        let label = source_label_from_meta(&source, &gid, &role, &metadata);
                        scored.push(SearchHit {
                            id: doc_id,
                            source,
                            row_id: src_row_id,
                            text,
                            metadata,
                            similarity: sim,
                            distance: (1.0 - sim).max(0.0),
                            label,
                        });
                    }
                    scored.sort_by(|a, b| {
                        b.similarity
                            .partial_cmp(&a.similarity)
                            .unwrap_or(Ordering::Equal)
                            .then_with(|| a.id.cmp(&b.id))
                    });
                    scored.truncate(top_k);
                    Ok(scored)
                })
                .await;
        }

        // Cold fallback (while background index is warming up): run SQLite two-phase scan and trigger warmup.
        self.warm_index_background();
        self.with_conn(move |conn| {
            let meta = read_store_meta(conn)?;
            if meta.doc_count == 0 {
                return Ok(Vec::new());
            }
            enforce_model_dim_guardrail(&meta, &model, q_vec.len())?;

            // Phase 1: score-only scan (no text / metadata JSON decoding per row), keep top-k.
            let (where_sql, sql_params) = build_permission_sql_where(&filter);
            let sql = format!(
                "SELECT rowid, source, user_id, group_id, embedding
                 FROM vector_docs
                 WHERE {where_sql}"
            );
            let mut top: Vec<(f32, i64)> = Vec::with_capacity(top_k + 1);
            {
                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(sql_params))?;
                while let Some(r) = rows.next()? {
                    let source = r.get_ref(1)?.as_str().unwrap_or("");
                    let uid = r.get_ref(2)?.as_str().unwrap_or("");
                    let gid = r.get_ref(3)?.as_str().unwrap_or("");
                    if !can_read_hit(source, uid, gid, &filter) {
                        continue;
                    }
                    let blob = r.get_ref(4)?.as_blob().unwrap_or(&[]);
                    let sim = cosine_similarity_f32(&q_vec, blob);
                    if top.len() == top_k && top.last().is_some_and(|&(s, _)| sim <= s) {
                        continue;
                    }
                    let rowid: i64 = r.get(0)?;
                    let pos = top
                        .iter()
                        .position(|&(s, _)| sim > s)
                        .unwrap_or(top.len());
                    top.insert(pos, (sim, rowid));
                    top.truncate(top_k);
                }
            }

            // Phase 2: hydrate only the winners.
            let mut stmt = conn.prepare(
                "SELECT doc_id, source, group_id, role, row_id, metadata_json, text
                 FROM vector_docs WHERE rowid = ?1",
            )?;
            let mut seen_ids = HashSet::new();
            let mut scored: Vec<SearchHit> = Vec::with_capacity(top.len());
            for (sim, rowid) in top {
                let Some((doc_id, source, gid, role, src_row_id, meta_raw, text)) = stmt
                    .query_row(params![rowid], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<i64>>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                        ))
                    })
                    .optional()?
                else {
                    continue;
                };
                if doc_id.is_empty() || text.is_empty() || !seen_ids.insert(doc_id.clone()) {
                    continue;
                }
                let metadata: Value = serde_json::from_str(&meta_raw)
                    .unwrap_or_else(|_| Value::Object(Default::default()));
                let label = source_label_from_meta(&source, &gid, &role, &metadata);
                scored.push(SearchHit {
                    id: doc_id,
                    source,
                    row_id: src_row_id,
                    text,
                    metadata,
                    similarity: sim,
                    distance: (1.0 - sim).max(0.0),
                    label,
                });
            }
            scored.sort_by(|a, b| {
                b.similarity
                    .partial_cmp(&a.similarity)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.id.cmp(&b.id))
            });
            Ok(scored)
        })
        .await
    }
}

fn write_meta_kv(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO vector_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn read_store_meta(conn: &Connection) -> Result<VectorStoreMeta, VectorError> {
    let read_one = |k: &str| -> rusqlite::Result<Option<String>> {
        conn.query_row("SELECT value FROM vector_meta WHERE key = ?1", params![k], |r| r.get(0))
            .optional()
    };
    let schema_version = read_one("schema_version")?
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(2);
    let provider = read_one("provider")?.unwrap_or_default();
    let model_name = read_one("model_name")?.unwrap_or_default();
    let embedding_dim = read_one("embedding_dim")?
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let doc_count: i64 = conn.query_row("SELECT COUNT(*) FROM vector_docs", [], |r| r.get(0))?;
    Ok(VectorStoreMeta {
        schema_version,
        provider,
        model_name,
        embedding_dim,
        doc_count: doc_count.max(0) as usize,
    })
}

fn enforce_model_dim_guardrail(
    meta: &VectorStoreMeta,
    current_model: &str,
    current_dim: usize,
) -> Result<(), VectorError> {
    if meta.doc_count == 0 {
        return Ok(());
    }
    let dim_mismatch = meta.embedding_dim > 0 && meta.embedding_dim != current_dim;
    let model_mismatch = !meta.model_name.is_empty() && meta.model_name != current_model;
    if dim_mismatch || model_mismatch {
        return Err(VectorError::ModelDimensionMismatch {
            stored_model: meta.model_name.clone(),
            stored_dim: meta.embedding_dim,
            current_model: current_model.to_string(),
            current_dim,
        });
    }
    Ok(())
}

fn execute_delete_filter(conn: &Connection, filter: &VectorDeleteFilter) -> rusqlite::Result<Vec<i64>> {
    let mut clauses = Vec::new();
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(ref dk) = filter.doc_key {
        clauses.push(format!("doc_key = ?{}", vals.len() + 1));
        vals.push(dk.clone().into());
    }
    if let Some(ref bk) = filter.bucket_key {
        clauses.push(format!("bucket_key = ?{}", vals.len() + 1));
        vals.push(bk.clone().into());
    }
    if let Some(src) = filter.source {
        clauses.push(format!("source = ?{}", vals.len() + 1));
        vals.push(src.as_str().to_string().into());
    }
    if let Some(ref uid) = filter.user_id {
        clauses.push(format!("user_id = ?{}", vals.len() + 1));
        vals.push(uid.clone().into());
    }
    if let Some(ref gid) = filter.group_id {
        clauses.push(format!("group_id = ?{}", vals.len() + 1));
        vals.push(gid.clone().into());
    }
    if clauses.is_empty() {
        return Ok(Vec::new());
    }
    let where_clause = clauses.join(" AND ");
    let mut rowids = Vec::new();
    {
        let select_sql = format!("SELECT rowid FROM vector_docs WHERE {where_clause}");
        let mut stmt = conn.prepare(&select_sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(vals.iter().cloned()))?;
        while let Some(r) = rows.next()? {
            rowids.push(r.get::<_, i64>(0)?);
        }
    }
    if !rowids.is_empty() {
        let delete_sql = format!("DELETE FROM vector_docs WHERE {where_clause}");
        conn.execute(&delete_sql, rusqlite::params_from_iter(vals))?;
    }
    Ok(rowids)
}

fn build_permission_sql_where(
    filter: &SearchPermissionFilter,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();

    let actor = filter.actor_user_id.trim();
    let cur_group = filter.current_group_id.trim();
    let allow_cross_group = filter.allow_cross_group && filter.is_master;
    let req_uid = filter
        .requested_user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let req_gid = filter
        .requested_group_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(u) = req_uid {
        clauses.push(format!("user_id = ?{}", vals.len() + 1));
        vals.push(u.to_string().into());
    }
    if let Some(g) = req_gid {
        clauses.push(format!("group_id = ?{}", vals.len() + 1));
        vals.push(g.to_string().into());
    }

    // Group message readability branch
    let group_branch = if allow_cross_group {
        "source = 'group_message'".to_string()
    } else {
        let mut g_sub = Vec::new();
        if !cur_group.is_empty() {
            g_sub.push(format!("group_id = ?{}", vals.len() + 1));
            vals.push(cur_group.to_string().into());
        }
        if !actor.is_empty() {
            g_sub.push(format!("user_id = ?{}", vals.len() + 1));
            vals.push(actor.to_string().into());
        }
        if g_sub.is_empty() {
            "0 = 1".to_string()
        } else {
            format!("(source = 'group_message' AND ({}))", g_sub.join(" OR "))
        }
    };

    // Personal private sources readability branch (NEVER readable cross-user without explicit master requested_user_id)
    let mut p_sub = Vec::new();
    if !actor.is_empty() {
        p_sub.push(format!("user_id = ?{}", vals.len() + 1));
        vals.push(actor.to_string().into());
    }
    if filter.is_master
        && let Some(u) = req_uid
    {
        p_sub.push(format!("user_id = ?{}", vals.len() + 1));
        vals.push(u.to_string().into());
    }
    let private_branch = if p_sub.is_empty() {
        "0 = 1".to_string()
    } else {
        format!(
            "(source IN ('user_history', 'summary_cache', 'memory_checkpoint', 'user_profile') AND ({}))",
            p_sub.join(" OR ")
        )
    };

    clauses.push(format!("({group_branch} OR {private_branch})"));
    (clauses.join(" AND "), vals)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::chunker::{VectorDocument, VectorSource};
    use serde_json::json;
    use tempfile::TempDir;

    fn mk_doc(id: &str, uid: &str, text: &str, row_id: i64) -> VectorDocument {
        VectorDocument {
            doc_id: id.into(),
            doc_key: id.into(),
            bucket_key: String::new(),
            source: VectorSource::UserHistory,
            user_id: uid.into(),
            group_id: String::new(),
            role: "user".into(),
            row_id: Some(row_id),
            date_str: "2027-01-02".into(),
            created_at: "2027-01-02 12:00:00".into(),
            chunk_index: 0,
            chunk_count: 1,
            metadata: json!({"source": "user_history", "row_id": row_id, "user_id": uid}),
            text: text.into(),
        }
    }

    #[tokio::test]
    async fn warmup_delta_catchup_applies_concurrent_upsert_and_delete_without_discarding_index() {
        let dir = TempDir::new().unwrap();
        let store = VectorStore::open(dir.path().join("vectors.db")).unwrap();

        // Seed 2 initial docs
        let doc1 = mk_doc("uh:1", "u1", "旧文档一", 1);
        let doc2 = mk_doc("uh:2", "u1", "旧文档二将被删除", 2);
        store
            .upsert_documents(
                EmbedderKind::LocalOnnx,
                "delta-model",
                &[doc1, doc2],
                &[vec![1.0, 0.0, 0.0, 0.0], vec![0.0, 1.0, 0.0, 0.0]],
                None,
            )
            .await
            .unwrap();

        // Simulate background warmup starting: capture delta queue & build RO snapshot BEFORE concurrent writes
        {
            let _q = store.quant_index.write().unwrap();
            *store.pending_deltas.lock().unwrap() = Some(Vec::new());
        }
        let ro = Connection::open_with_flags(
            store.db_path(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        let snapshot_idx = QuantizedVectorIndex::build_from_conn(&ro).unwrap().unwrap();
        drop(ro);

        // While warmup is running: delete doc2 and insert doc3 concurrently!
        store
            .delete_where(VectorDeleteFilter {
                doc_key: Some("uh:2".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let doc3 = mk_doc("uh:3", "u1", "预热期间并发写入的新文档三", 3);
        store
            .upsert_documents(
                EmbedderKind::LocalOnnx,
                "delta-model",
                &[doc3],
                &[vec![0.0, 0.0, 1.0, 0.0]],
                None,
            )
            .await
            .unwrap();

        // Complete warmup: deltas MUST be replayed onto snapshot_idx (NOT discarded!)
        let installed = VectorStore::install_warmed_index(
            &store.quant_index,
            &store.pending_deltas,
            snapshot_idx,
        );
        assert!(installed.is_some(), "warmed index must be installed with deltas replayed");
        let (_count, _mb, applied_deltas) = installed.unwrap();
        assert_eq!(applied_deltas, 2);
        assert!(store.has_warm_index());

        let filter = SearchPermissionFilter {
            actor_user_id: "u1".into(),
            ..Default::default()
        };
        // doc3 written during warmup MUST be immediately searchable via fast path!
        let hits3 = store
            .search_by_embedding("delta-model", &[0.0, 0.0, 1.0, 0.0], 5, filter.clone())
            .await
            .unwrap();
        assert!(hits3.iter().any(|h| h.id == "uh:3" && h.row_id == Some(3)));
        // doc2 deleted during warmup MUST NOT appear!
        assert!(!hits3.iter().any(|h| h.id == "uh:2"));
    }
}
