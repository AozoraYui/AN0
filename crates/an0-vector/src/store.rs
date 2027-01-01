use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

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

pub struct VectorStore {
    conn: Arc<Mutex<Connection>>,
    db_path: PathBuf,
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
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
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
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM vector_docs", [])?;
            write_meta_kv(&tx, "schema_version", "2")?;
            write_meta_kv(&tx, "provider", &prov)?;
            write_meta_kv(&tx, "model_name", &model)?;
            write_meta_kv(&tx, "embedding_dim", &dim.unwrap_or(0).to_string())?;
            tx.commit()?;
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
        let blobs: Vec<Vec<u8>> = embeddings.iter().map(|v| encode_f32_le(v)).collect();

        self.with_conn(move |conn| {
            let meta = read_store_meta(conn)?;
            if dim > 0 {
                enforce_model_dim_guardrail(&meta, &model, dim)?;
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(ref f) = replace_filter
                && !f.is_empty()
            {
                execute_delete_filter(&tx, f)?;
            }
            if dim > 0 {
                write_meta_kv(&tx, "schema_version", "2")?;
                write_meta_kv(&tx, "provider", &prov)?;
                write_meta_kv(&tx, "model_name", &model)?;
                write_meta_kv(&tx, "embedding_dim", &dim.to_string())?;
            }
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
                }
            }
            tx.commit()?;
            Ok(docs_owned.len())
        })
        .await
    }

    pub async fn delete_where(&self, filter: VectorDeleteFilter) -> Result<usize, VectorError> {
        if filter.is_empty() {
            return Ok(0);
        }
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let deleted = execute_delete_filter(&tx, &filter)?;
            tx.commit()?;
            Ok(deleted)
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
                "SELECT doc_id, source, group_id, role, metadata_json, text
                 FROM vector_docs WHERE rowid = ?1",
            )?;
            let mut seen_ids = HashSet::new();
            let mut scored: Vec<SearchHit> = Vec::with_capacity(top.len());
            for (sim, rowid) in top {
                let Some((doc_id, source, gid, role, meta_raw, text)) = stmt
                    .query_row(params![rowid], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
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

fn execute_delete_filter(conn: &Connection, filter: &VectorDeleteFilter) -> rusqlite::Result<usize> {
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
        return Ok(0);
    }
    let sql = format!("DELETE FROM vector_docs WHERE {}", clauses.join(" AND "));
    conn.execute(&sql, rusqlite::params_from_iter(vals))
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
