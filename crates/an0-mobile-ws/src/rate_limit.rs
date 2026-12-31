use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, Semaphore};

const MAX_RATE_LIMIT_BUCKETS: usize = 4096;
const AUTH_CONCURRENCY_LIMIT: usize = 2;
const AUTH_QUEUE_TIMEOUT_MS: u64 = 2500;

#[derive(Debug, Clone)]
struct Bucket {
    count: usize,
    until_ms: i64,
}

/// Fixed-window SHA-256 keyed rate limiter capped at 4096 buckets (fail-closed when full).
/// Mirrors `mobile_ws.js:_limit` and `_isRateLimited`.
#[derive(Default)]
pub struct RateLimiter {
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    fn key(kind: &str, raw_key: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(raw_key.as_bytes());
        format!("{kind}:{}", hex::encode(hasher.finalize()))
    }

    pub fn is_limited(&self, kind: &str, raw_key: &str, limit: usize) -> bool {
        let now = Utc::now().timestamp_millis();
        let id = Self::key(kind, raw_key);
        let guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&id)
            .is_some_and(|b| b.until_ms > now && b.count >= limit)
    }

    pub fn allow(&self, kind: &str, raw_key: &str, limit: usize, window_ms: i64) -> bool {
        let now = Utc::now().timestamp_millis();
        let id = Self::key(kind, raw_key);
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(bucket) = guard.get_mut(&id) {
            if bucket.until_ms <= now {
                bucket.count = 1;
                bucket.until_ms = now + window_ms;
                return limit >= 1;
            }
            if bucket.count >= limit {
                return false;
            }
            bucket.count += 1;
            return true;
        }

        if guard.len() >= MAX_RATE_LIMIT_BUCKETS {
            guard.retain(|_, b| b.until_ms > now);
            if guard.len() >= MAX_RATE_LIMIT_BUCKETS {
                return false;
            }
        }
        if limit == 0 {
            return false;
        }
        guard.insert(id, Bucket { count: 1, until_ms: now + window_ms });
        true
    }

    pub fn prune_expired(&self) {
        let now = Utc::now().timestamp_millis();
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, b| b.until_ms > now);
    }
}

/// Global concurrency gate for expensive scrypt auth operations:
/// - Max 2 concurrent scrypt operations
/// - Bounded waiter queue (`max_auth_queue`)
/// - 2500ms wait timeout -> `server_busy`
/// - Immediate drain/rejection on shutdown
pub struct AuthConcurrencyGate {
    semaphore: Arc<Semaphore>,
    max_queue: usize,
    waiters: Mutex<WaiterState>,
    shutdown_notify: Notify,
}

#[derive(Default)]
struct WaiterState {
    queued: usize,
    stopping: bool,
}

pub struct AuthPermit {
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl AuthConcurrencyGate {
    pub fn new(max_queue: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(AUTH_CONCURRENCY_LIMIT)),
            max_queue,
            waiters: Mutex::new(WaiterState::default()),
            shutdown_notify: Notify::new(),
        }
    }

    pub fn begin_shutdown(&self) {
        {
            let mut guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopping = true;
        }
        self.shutdown_notify.notify_waiters();
    }

    pub async fn acquire(&self) -> Option<AuthPermit> {
        // Fast path: immediate permit without entering queue
        {
            let guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopping {
                return None;
            }
        }
        if let Ok(permit) = Arc::clone(&self.semaphore).try_acquire_owned() {
            return Some(AuthPermit { _permit: permit });
        }

        // Slow path: reserve waiter slot
        {
            let mut guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopping || self.max_queue == 0 || guard.queued >= self.max_queue {
                return None;
            }
            guard.queued += 1;
        }

        struct QueueGuard<'a>(&'a AuthConcurrencyGate);
        impl Drop for QueueGuard<'_> {
            fn drop(&mut self) {
                let mut guard = self.0.waiters.lock().unwrap_or_else(|e| e.into_inner());
                guard.queued = guard.queued.saturating_sub(1);
            }
        }
        let _qguard = QueueGuard(self);

        let acquired = tokio::select! {
            _ = self.shutdown_notify.notified() => return None,
            res = tokio::time::timeout(
                Duration::from_millis(AUTH_QUEUE_TIMEOUT_MS),
                Arc::clone(&self.semaphore).acquire_owned(),
            ) => match res {
                Ok(Ok(p)) => p,
                _ => return None,
            }
        };

        {
            let guard = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopping {
                return None;
            }
        }
        Some(AuthPermit { _permit: acquired })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_enforces_window_and_cap() {
        let rl = RateLimiter::new();
        assert!(rl.allow("auth", "1.2.3.4", 2, 60_000));
        assert!(rl.allow("auth", "1.2.3.4", 2, 60_000));
        assert!(!rl.allow("auth", "1.2.3.4", 2, 60_000));
        assert!(rl.is_limited("auth", "1.2.3.4", 2));
    }

    #[tokio::test]
    async fn auth_gate_caps_concurrency_and_queue() {
        let gate = Arc::new(AuthConcurrencyGate::new(1));
        let p1 = gate.acquire().await.unwrap();
        let p2 = gate.acquire().await.unwrap();

        // Third caller enters queue (max_queue=1)
        let g3 = Arc::clone(&gate);
        let t3 = tokio::spawn(async move { g3.acquire().await.is_some() });
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Fourth caller exceeds max_queue=1 -> rejected immediately
        assert!(gate.acquire().await.is_none());

        drop(p1);
        assert!(t3.await.unwrap());
        drop(p2);
    }
}
