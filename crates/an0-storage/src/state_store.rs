use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dashmap::DashMap;
use moka::future::Cache;
use tokio::sync::Mutex;

use crate::an0_db::{An0Db, HistoryTurnInput, HistoryTurnRow, PendingActionRow, StorageError};

/// Zero-Redis in-process + SQLite state store replacing all 8 legacy Redis key namespaces.
pub struct StateStore {
    db: Arc<An0Db>,
    /// Replaces `ai-plugin:history:<uid>` (7d sliding idle TTL).
    history_cache: Cache<String, Arc<Vec<HistoryTurnRow>>>,
    history_versions: DashMap<String, Arc<AtomicU64>>,
    history_locks: DashMap<String, Arc<Mutex<()>>>,
    /// Replaces `AI-Plugin:lastImages:*` (30m TTL).
    last_images: Cache<String, Vec<String>>,
    /// Replaces `AI-Plugin:lastQuotedFile:*` (60m TTL).
    last_quoted_file: Cache<String, String>,
    /// Replaces `AI-Plugin:lastAliasTarget:*` (10m TTL).
    last_alias_target: Cache<String, String>,
    /// Replaces in-memory 30m outbound forward cache.
    outbound_forwards: Cache<String, String>,
    /// Replaces 2m message dedup map.
    inbound_dedup: Cache<String, ()>,
    /// Replaces 3s bot mute cache.
    bot_mute: Cache<String, bool>,
}

impl StateStore {
    pub fn new(db: Arc<An0Db>) -> Self {
        Self {
            db,
            history_cache: Cache::builder()
                .max_capacity(2048)
                .time_to_idle(Duration::from_secs(7 * 86_400))
                .build(),
            history_versions: DashMap::new(),
            history_locks: DashMap::new(),
            last_images: Cache::builder()
                .max_capacity(2048)
                .time_to_live(Duration::from_secs(30 * 60))
                .build(),
            last_quoted_file: Cache::builder()
                .max_capacity(2048)
                .time_to_live(Duration::from_secs(60 * 60))
                .build(),
            last_alias_target: Cache::builder()
                .max_capacity(2048)
                .time_to_live(Duration::from_secs(10 * 60))
                .build(),
            outbound_forwards: Cache::builder()
                .max_capacity(256)
                .time_to_live(Duration::from_secs(30 * 60))
                .build(),
            inbound_dedup: Cache::builder()
                .max_capacity(8192)
                .time_to_live(Duration::from_secs(120))
                .build(),
            bot_mute: Cache::builder()
                .max_capacity(512)
                .time_to_live(Duration::from_secs(3))
                .build(),
        }
    }

    pub fn db(&self) -> &Arc<An0Db> {
        &self.db
    }

    fn version_for(&self, user_id: &str) -> Arc<AtomicU64> {
        self.history_versions
            .entry(user_id.to_string())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone()
    }

    fn lock_for(&self, user_id: &str) -> Arc<Mutex<()>> {
        self.history_locks
            .entry(user_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Reads context-eligible conversation history with race-safe cache population.
    pub async fn get_user_history(&self, user_id: &str) -> Result<Arc<Vec<HistoryTurnRow>>, StorageError> {
        if let Some(cached) = self.history_cache.get(user_id).await {
            return Ok(cached);
        }
        let ver_cell = self.version_for(user_id);
        let ver_before = ver_cell.load(Ordering::Acquire);
        let rows = Arc::new(self.db.get_conversation_history(user_id).await?);
        if ver_cell.load(Ordering::Acquire) == ver_before {
            self.history_cache.insert(user_id.to_string(), Arc::clone(&rows)).await;
        }
        Ok(rows)
    }

    /// Atomically appends turns under per-user serialization and invalidates cached history.
    pub async fn append_user_history(
        &self,
        user_id: &str,
        turns: Vec<HistoryTurnInput>,
    ) -> Result<Vec<i64>, StorageError> {
        let lock = self.lock_for(user_id);
        let _guard = lock.lock().await;
        let ids = self.db.append_conversation_turns(user_id, turns).await?;
        self.version_for(user_id).fetch_add(1, Ordering::AcqRel);
        self.history_cache.invalidate(user_id).await;
        Ok(ids)
    }

    /// Replaces a date's history atomically (preserving `draw_only` rows if omitted) and invalidates cache.
    pub async fn save_user_history_for_date(
        &self,
        user_id: &str,
        date_str: &str,
        turns: Vec<HistoryTurnInput>,
    ) -> Result<(), StorageError> {
        let lock = self.lock_for(user_id);
        let _guard = lock.lock().await;
        self.db.save_conversation_for_date(user_id, date_str, turns).await?;
        self.version_for(user_id).fetch_add(1, Ordering::AcqRel);
        self.history_cache.invalidate(user_id).await;
        Ok(())
    }

    pub async fn advance_auto_summary_counter(
        &self,
        user_id: &str,
        increment: i64,
        threshold: i64,
        ttl_ms: i64,
        now_ms: i64,
    ) -> Result<(i64, bool), StorageError> {
        if threshold <= 0 {
            return Ok((0, false));
        }
        let count = self
            .db
            .advance_auto_summary_counter(user_id, increment, ttl_ms, now_ms)
            .await?;
        Ok((count, count >= threshold))
    }

    pub async fn reset_auto_summary_counter(
        &self,
        user_id: &str,
        ttl_ms: i64,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.db.reset_auto_summary_counter(user_id, ttl_ms, now_ms).await
    }

    pub async fn save_pending_action(&self, row: PendingActionRow) -> Result<(), StorageError> {
        self.db.save_pending_action(row).await
    }

    pub async fn claim_pending_action(
        &self,
        pending_id: &str,
        now_ms: i64,
        claim_ttl_ms: i64,
    ) -> Result<bool, StorageError> {
        self.db.claim_pending_action(pending_id, now_ms, claim_ttl_ms).await
    }

    pub async fn clear_pending_action(&self, pending_id: &str) -> Result<(), StorageError> {
        self.db.clear_pending_action(pending_id).await
    }

    pub async fn set_last_images(&self, scope_key: String, urls: Vec<String>) {
        self.last_images.insert(scope_key, urls).await;
    }

    pub async fn get_last_images(&self, scope_key: &str) -> Option<Vec<String>> {
        self.last_images.get(scope_key).await
    }

    pub async fn set_last_quoted_file(&self, key: String, filename: String) {
        self.last_quoted_file.insert(key, filename).await;
    }

    pub async fn get_last_quoted_file(&self, key: &str) -> Option<String> {
        self.last_quoted_file.get(key).await
    }

    pub async fn set_last_alias_target(&self, key: String, target_user_id: String) {
        self.last_alias_target.insert(key, target_user_id).await;
    }

    pub async fn get_last_alias_target(&self, key: &str) -> Option<String> {
        self.last_alias_target.get(key).await
    }

    pub async fn put_outbound_forward(&self, key: String, nodes_json: String) {
        self.outbound_forwards.insert(key, nodes_json).await;
    }

    pub async fn get_outbound_forward(&self, key: &str) -> Option<String> {
        self.outbound_forwards.get(key).await
    }

    /// Returns `true` if this dedup key was newly claimed (first sight), `false` if duplicate.
    pub async fn claim_inbound_dedup(&self, key: String) -> bool {
        if self.inbound_dedup.get(&key).await.is_some() {
            return false;
        }
        self.inbound_dedup.insert(key, ()).await;
        true
    }

    pub async fn set_bot_mute(&self, key: String, muted: bool) {
        self.bot_mute.insert(key, muted).await;
    }

    pub async fn get_bot_mute(&self, key: &str) -> Option<bool> {
        self.bot_mute.get(key).await
    }
}
