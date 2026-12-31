use std::fs;
use std::future::Future;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::crypto::{
    PasswordKdf, access_token_hint, constant_time_hex_eq, digest_mobile_secret,
    generate_base64url_secret, generate_hex_bytes, generate_invite_code,
    generate_qq_bind_challenge_code, hash_password, invite_code_hint, is_mobile_secret,
    matches_mobile_access_key, normalize_invite_code, normalize_qq_bind_challenge_code,
    validate_password, validate_qq, validate_username, verify_password_constant_time,
};

pub const SESSION_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
pub const DAY_MS: i64 = 24 * 60 * 60 * 1000;
pub const DEFAULT_BACKUP_SESSION_TTL_DAYS: u64 = 7;
pub const MIN_BACKUP_SESSION_TTL_DAYS: u64 = 1;
pub const MAX_BACKUP_SESSION_TTL_DAYS: u64 = 365;
pub const MAX_ACTIVE_BACKUP_SESSIONS: i64 = 5;
pub const PAIRING_TTL_MS: i64 = 5 * 60 * 1000;
pub const DEFAULT_INVITE_TTL_MS: i64 = 5 * 60 * 1000;
pub const MIN_INVITE_TTL_MS: i64 = 60 * 1000;
pub const MAX_INVITE_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const MAX_ACTIVE_INVITES: i64 = 20;
pub const MAX_INVITE_USES: u64 = 10;
pub const PASSWORD_RESET_TTL_MS: i64 = 10 * 60 * 1000;
pub const OFFICIAL_BOT_PAIRING_TTL_MS: i64 = 5 * 60 * 1000;
pub const OFFICIAL_IDENTITY_REQUEST_TTL_MS: i64 = 2 * 60 * 60 * 1000;
pub const MAX_PENDING_OFFICIAL_IDENTITY_REQUESTS: i64 = 1000;
const MAX_PENDING_OPS: usize = 32;

#[derive(Debug, Error)]
pub enum AccountError {
    #[error("{code}: {message}")]
    Coded { code: &'static str, message: String },
    #[error("account I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("account SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("task join error: {0}")]
    Join(String),
}

impl AccountError {
    pub fn coded(code: &'static str, message: impl Into<String>) -> Self {
        Self::Coded { code, message: message.into() }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Coded { code, .. } => code,
            _ => "internal_error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub id: String,
    pub username: String,
    pub qq_user_id: String,
}

pub fn mobile_memory_user_id(account: &AccountRecord) -> String {
    if !account.qq_user_id.is_empty() {
        account.qq_user_id.clone()
    } else {
        format!("mobile_{}", account.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerAccessKey {
    pub token_hash: String,
    pub version: i64,
    pub updated_at: i64,
    pub created_token: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeScope {
    Global,
    ClientKey,
    InviteOnboarding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeAuth {
    pub scope: HandshakeScope,
    pub access_version: i64,
    pub key_id: Option<String>,
    pub account_id: Option<String>,
    pub invite_id: Option<String>,
    pub expires_at: Option<i64>,
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedSession {
    pub account: AccountRecord,
    pub session_id: String,
    pub token: String,
    pub token_version: i64,
    pub session_kind: String,
    pub expires_at: i64,
    pub never_expires: bool,
    pub client_access_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub session_id: String,
    pub session_kind: String,
    pub device_name: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub never_expires: bool,
}

#[derive(Debug, Clone, Default)]
pub struct BackupSessionOptions {
    pub device_name: Option<String>,
    pub ttl_days: Option<u64>,
    pub never_expires: bool,
}

#[derive(Debug, Clone)]
pub struct InviteRegisterInput<'a> {
    pub username: &'a str,
    pub password: &'a str,
    pub invite_code: &'a str,
    pub required_invite_id: Option<&'a str>,
    pub device_name: &'a str,
    pub client_version: &'a str,
}

#[derive(Debug, Clone, Default)]
pub struct InviteCreateInput {
    pub created_by: String,
    pub note: String,
    pub max_uses: u64,
    pub ttl_ms: i64,
    pub bound_qq: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteRecord {
    pub invite_id: String,
    pub invite_code: Option<String>,
    pub invite_code_hint: String,
    pub access_code: Option<String>,
    pub access_code_hint: String,
    pub note: String,
    pub bound_qq: String,
    pub max_uses: u64,
    pub used_count: u64,
    pub created_by: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub ttl_seconds: u64,
    pub revoked_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminAccountRow {
    pub id: String,
    pub username: String,
    pub qq_user_id: String,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub last_client_version: String,
    pub bound_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficialIdentityRequest {
    pub request_id: String,
    pub bot_id: String,
    pub open_id: String,
    pub qq_user_id: String,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaOutcome {
    pub day: String,
    pub account_attempts: i64,
    pub server_attempts: i64,
}

fn clean_device(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(80)
        .collect()
}

fn clean_note(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(40)
        .collect()
}

fn clean_client_version(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(64)
        .collect()
}

fn utc_day_string(now_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(now_ms)
        .unwrap_or_else(Utc::now)
        .format("%Y-%m-%d")
        .to_string()
}

fn utc_day_minus_days(now_ms: i64, days: i64) -> String {
    let dt = DateTime::<Utc>::from_timestamp_millis(now_ms).unwrap_or_else(Utc::now);
    (dt - Duration::days(days)).format("%Y-%m-%d").to_string()
}

pub struct AccountStore {
    conn: Arc<Mutex<Connection>>,
    op_gate: Arc<tokio::sync::Mutex<()>>,
    pending_ops: Arc<AtomicUsize>,
    db_path: PathBuf,
}

struct PendingGuard(Arc<AtomicUsize>);
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl AccountStore {
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, AccountError> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            if !parent.exists() {
                fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
            }
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        let mut conn = Connection::open(&db_path)?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA secure_delete = ON;",
        )?;
        init_account_tables(&mut conn)?;
        chmod_account_files(&db_path);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            op_gate: Arc::new(tokio::sync::Mutex::new(())),
            pending_ops: Arc::new(AtomicUsize::new(0)),
            db_path,
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn reserve_op_slot(&self) -> Result<PendingGuard, AccountError> {
        loop {
            let cur = self.pending_ops.load(Ordering::Acquire);
            if cur >= MAX_PENDING_OPS {
                return Err(AccountError::coded("server_busy", "账户服务繁忙，请稍后重试"));
            }
            if self
                .pending_ops
                .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(PendingGuard(Arc::clone(&self.pending_ops)));
            }
        }
    }

    async fn run_db<F, R>(&self, f: F) -> Result<R, AccountError>
    where
        F: FnOnce(&mut Connection) -> Result<R, AccountError> + Send + 'static,
        R: Send + 'static,
    {
        let _slot = self.reserve_op_slot()?;
        let _gate = self.op_gate.lock().await;
        let conn = Arc::clone(&self.conn);
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().unwrap_or_else(|e| e.into_inner());
            let res = f(&mut guard);
            chmod_account_files(&db_path);
            res
        })
        .await
        .map_err(|e| AccountError::Join(e.to_string()))?
    }

    /// Serialized session authorization lease matching `mobile_account_store.js:withSession`.
    /// Validates `token_version` AND `expected_qq` under the store's FIFO gate before executing `f`.
    pub async fn with_session<F, Fut, R>(
        &self,
        session_id: &str,
        expected_token_version: i64,
        expected_qq: &str,
        now_ms: i64,
        f: F,
    ) -> Result<R, AccountError>
    where
        F: FnOnce(AccountRecord) -> Fut,
        Fut: Future<Output = Result<R, AccountError>>,
    {
        let _slot = self.reserve_op_slot()?;
        let _gate = self.op_gate.lock().await;
        let sid = session_id.to_string();
        let exp_qq = expected_qq.to_string();
        let conn = Arc::clone(&self.conn);
        let account = tokio::task::spawn_blocking(move || {
            let guard = conn.lock().unwrap_or_else(|e| e.into_inner());
            let acct = require_session_sync(&guard, &sid, expected_token_version, now_ms)?;
            if acct.qq_user_id != exp_qq {
                return Err(AccountError::coded("account_changed", "账号绑定状态已变更"));
            }
            Ok(acct)
        })
        .await
        .map_err(|e| AccountError::Join(e.to_string()))??;
        f(account).await
    }

    pub async fn ensure_server_access_key(&self, now_ms: i64) -> Result<ServerAccessKey, AccountError> {
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some((token_hash, version, updated_at)) = tx
                .query_row(
                    "SELECT token_hash, version, updated_at FROM mobile_server_access WHERE id = 1",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )
                .optional()?
            {
                tx.commit()?;
                return Ok(ServerAccessKey { token_hash, version, updated_at, created_token: None });
            }
            let token = generate_base64url_secret(32);
            let token_hash = digest_mobile_secret(&token);
            tx.execute(
                "INSERT INTO mobile_server_access (id, token_hash, version, updated_at) VALUES (1, ?1, 1, ?2)",
                params![token_hash, now_ms],
            )?;
            tx.commit()?;
            Ok(ServerAccessKey {
                token_hash,
                version: 1,
                updated_at: now_ms,
                created_token: Some(token),
            })
        })
        .await
    }

    pub async fn rotate_server_access_key(
        &self,
        revoke_client_keys: bool,
        revoke_invites: bool,
        now_ms: i64,
    ) -> Result<ServerAccessKey, AccountError> {
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current_ver: i64 = tx
                .query_row("SELECT version FROM mobile_server_access WHERE id = 1", [], |r| r.get(0))
                .optional()?
                .unwrap_or(0);
            let next_ver = current_ver + 1;
            let token = generate_base64url_secret(32);
            let token_hash = digest_mobile_secret(&token);
            tx.execute(
                "INSERT INTO mobile_server_access (id, token_hash, version, updated_at)
                 VALUES (1, ?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET token_hash = excluded.token_hash, version = excluded.version, updated_at = excluded.updated_at",
                params![token_hash, next_ver, now_ms],
            )?;
            if revoke_client_keys {
                tx.execute(
                    "UPDATE mobile_client_access_keys SET revoked_at = ?1 WHERE revoked_at IS NULL",
                    params![now_ms],
                )?;
            }
            if revoke_invites {
                tx.execute(
                    "UPDATE mobile_registration_invites SET revoked_at = ?1 WHERE revoked_at IS NULL",
                    params![now_ms],
                )?;
            }
            tx.commit()?;
            Ok(ServerAccessKey {
                token_hash,
                version: next_ver,
                updated_at: now_ms,
                created_token: Some(token),
            })
        })
        .await
    }

    /// 3-tier handshake credential resolution: global access key -> client_key -> invite_onboarding.
    pub async fn verify_handshake_credential(
        &self,
        auth_header: &str,
        now_ms: i64,
    ) -> Result<Option<HandshakeAuth>, AccountError> {
        let header = auth_header.to_string();
        self.run_db(move |conn| {
            let Some((server_hash, access_version)) = conn
                .query_row(
                    "SELECT token_hash, version FROM mobile_server_access WHERE id = 1",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()?
            else {
                return Ok(None);
            };
            if matches_mobile_access_key(&header, &server_hash) {
                return Ok(Some(HandshakeAuth {
                    scope: HandshakeScope::Global,
                    access_version,
                    key_id: None,
                    account_id: None,
                    invite_id: None,
                    expires_at: None,
                    ttl_seconds: None,
                }));
            }
            let Some(secret) = header.strip_prefix("Bearer ") else {
                return Ok(None);
            };
            if !is_mobile_secret(secret) {
                return Ok(None);
            }
            let token_hash = digest_mobile_secret(secret);
            if let Some((key_id, account_id)) = conn
                .query_row(
                    "SELECT k.key_id, k.account_id
                     FROM mobile_client_access_keys k
                     JOIN mobile_accounts a ON a.account_id = k.account_id
                     WHERE k.token_hash = ?1 AND k.revoked_at IS NULL AND a.disabled_at IS NULL",
                    params![token_hash],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?
            {
                return Ok(Some(HandshakeAuth {
                    scope: HandshakeScope::ClientKey,
                    access_version,
                    key_id: Some(key_id),
                    account_id: Some(account_id),
                    invite_id: None,
                    expires_at: None,
                    ttl_seconds: None,
                }));
            }
            if let Some((invite_id, created_at, expires_at)) = conn
                .query_row(
                    "SELECT invite_id, created_at, expires_at
                     FROM mobile_registration_invites
                     WHERE access_token_hash = ?1
                       AND revoked_at IS NULL
                       AND expires_at > ?2
                       AND used_count < max_uses",
                    params![token_hash, now_ms],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )
                .optional()?
            {
                let ttl_seconds = (((expires_at - created_at) as f64) / 1000.0).round().max(60.0) as u64;
                return Ok(Some(HandshakeAuth {
                    scope: HandshakeScope::InviteOnboarding,
                    access_version,
                    key_id: None,
                    account_id: None,
                    invite_id: Some(invite_id),
                    expires_at: Some(expires_at),
                    ttl_seconds: Some(ttl_seconds),
                }));
            }
            Ok(None)
        })
        .await
    }

    pub async fn register(
        &self,
        username: &str,
        password: &str,
        device_name: &str,
        client_version: &str,
        now_ms: i64,
    ) -> Result<AuthenticatedSession, AccountError> {
        let uname = validate_username(username)
            .ok_or_else(|| AccountError::coded("invalid_username", "用户名须为 3-32 位字母、数字或 ._-"))?;
        if !validate_password(password) {
            return Err(AccountError::coded("invalid_password", "密码须为 10-128 个字符，最多 512 字节"));
        }
        let pw = password.to_string();
        let dev = clean_device(device_name);
        let ver = clean_client_version(client_version);
        self.run_db(move |conn| {
            let (salt_hex, hash_hex) = hash_password(&pw, PasswordKdf::ScryptV2);
            let account_id = Uuid::new_v4().hyphenated().to_string();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: Option<i64> = tx
                .query_row("SELECT 1 FROM mobile_accounts WHERE username = ?1", params![uname], |r| r.get(0))
                .optional()?;
            if exists.is_some() {
                return Err(AccountError::coded("username_taken", "用户名已被占用"));
            }
            tx.execute(
                "INSERT INTO mobile_accounts
                 (account_id, username, password_salt, password_hash, password_kdf, created_at, last_seen_at, last_client_version)
                 VALUES (?1, ?2, ?3, ?4, 'scrypt-v2', ?5, ?5, ?6)",
                params![account_id, uname, salt_hex, hash_hex, now_ms, ver],
            )?;
            let (session_id, token, expires_at) =
                issue_session_tx(&tx, &account_id, &dev, SESSION_TTL_MS, None, "device", false, now_ms)?;
            tx.commit()?;
            Ok(AuthenticatedSession {
                account: AccountRecord { id: account_id, username: uname, qq_user_id: String::new() },
                session_id,
                token,
                token_version: 1,
                session_kind: "device".to_string(),
                expires_at,
                never_expires: false,
                client_access_code: None,
            })
        })
        .await
    }

    pub async fn register_with_invite(
        &self,
        input: InviteRegisterInput<'_>,
        now_ms: i64,
    ) -> Result<AuthenticatedSession, AccountError> {
        let uname = validate_username(input.username)
            .ok_or_else(|| AccountError::coded("invalid_username", "用户名无效"))?;
        if !validate_password(input.password) {
            return Err(AccountError::coded("invalid_password", "密码无效"));
        }
        let norm_code = normalize_invite_code(input.invite_code)
            .ok_or_else(|| AccountError::coded("invalid_invite_code", "邀请码无效或已过期"))?;
        let pw = input.password.to_string();
        let req_inv = input.required_invite_id.map(ToString::to_string);
        let dev = clean_device(input.device_name);
        let ver = clean_client_version(input.client_version);
        self.run_db(move |conn| {
            let (salt_hex, hash_hex) = hash_password(&pw, PasswordKdf::ScryptV2);
            let code_hash = digest_mobile_secret(&norm_code);
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let invite_row = tx
                .query_row(
                    "SELECT invite_id, bound_qq_user_id, max_uses, used_count, expires_at, revoked_at
                     FROM mobile_registration_invites WHERE invite_code_hash = ?1",
                    params![code_hash],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, Option<i64>>(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((invite_id, bound_qq, max_uses, used_count, expires_at, revoked_at)) = invite_row else {
                return Err(AccountError::coded("invalid_invite_code", "邀请码无效或已过期"));
            };
            if revoked_at.is_some()
                || expires_at <= now_ms
                || used_count >= max_uses
                || req_inv.as_deref().is_some_and(|r| r != invite_id)
            {
                return Err(AccountError::coded("invalid_invite_code", "邀请码无效或已过期"));
            }
            if tx
                .query_row("SELECT 1 FROM mobile_accounts WHERE username = ?1", params![uname], |r| r.get::<_, i64>(0))
                .optional()?
                .is_some()
            {
                return Err(AccountError::coded("username_taken", "用户名已被占用"));
            }
            if !bound_qq.is_empty()
                && tx
                    .query_row("SELECT 1 FROM mobile_qq_links WHERE qq_user_id = ?1", params![bound_qq], |r| r.get::<_, i64>(0))
                    .optional()?
                    .is_some()
            {
                return Err(AccountError::coded("qq_already_bound", "该 QQ 已绑定其他移动账号"));
            }
            let account_id = Uuid::new_v4().hyphenated().to_string();
            tx.execute(
                "INSERT INTO mobile_accounts
                 (account_id, username, password_salt, password_hash, password_kdf, created_at, last_seen_at, last_client_version)
                 VALUES (?1, ?2, ?3, ?4, 'scrypt-v2', ?5, ?5, ?6)",
                params![account_id, uname, salt_hex, hash_hex, now_ms, ver],
            )?;
            if !bound_qq.is_empty() {
                tx.execute(
                    "INSERT INTO mobile_qq_links (account_id, qq_user_id, created_at) VALUES (?1, ?2, ?3)",
                    params![account_id, bound_qq, now_ms],
                )?;
            }
            tx.execute(
                "UPDATE mobile_registration_invites SET used_count = used_count + 1 WHERE invite_id = ?1",
                params![invite_id],
            )?;
            let client_access_code = issue_client_access_key_tx(&tx, &account_id, now_ms)?;
            let (session_id, token, s_expires_at) =
                issue_session_tx(&tx, &account_id, &dev, SESSION_TTL_MS, None, "device", false, now_ms)?;
            tx.commit()?;
            Ok(AuthenticatedSession {
                account: AccountRecord { id: account_id, username: uname, qq_user_id: bound_qq },
                session_id,
                token,
                token_version: 1,
                session_kind: "device".to_string(),
                expires_at: s_expires_at,
                never_expires: false,
                client_access_code: Some(client_access_code),
            })
        })
        .await
    }

    /// Password login with constant-time dummy scrypt, transparent `scrypt-v1` -> `scrypt-v2` upgrade,
    /// optional `required_account_id` (for `client_key` scope), and optional `onboarding_invite_id`.
    #[allow(clippy::too_many_arguments)]
    pub async fn login(
        &self,
        username: &str,
        password: &str,
        device_name: &str,
        client_version: &str,
        required_account_id: Option<&str>,
        onboarding_invite_id: Option<&str>,
        now_ms: i64,
    ) -> Result<AuthenticatedSession, AccountError> {
        let uname = username.trim().to_ascii_lowercase();
        let pw = password.to_string();
        let dev = clean_device(device_name);
        let ver = clean_client_version(client_version);
        let req_acct = required_account_id.map(ToString::to_string);
        let req_inv = onboarding_invite_id.map(ToString::to_string);
        self.run_db(move |conn| {
            let row = conn
                .query_row(
                    "SELECT a.account_id, a.username, a.password_salt, a.password_hash, a.password_kdf, a.disabled_at, l.qq_user_id
                     FROM mobile_accounts a
                     LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
                     WHERE a.username = ?1",
                    params![uname],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<i64>>(5)?,
                            r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                        ))
                    },
                )
                .optional()?;

            let stored = row.as_ref().and_then(|r| {
                if r.5.is_some() {
                    return None;
                }
                let kdf = PasswordKdf::parse(&r.4)?;
                Some((r.2.as_str(), r.3.as_str(), kdf))
            });
            let matched = verify_password_constant_time(stored, &pw);
            let Some((account_id, actual_username, _, _, kdf_str, disabled_at, qq_user_id)) = row else {
                return Err(AccountError::coded("authentication_failed", "用户名或密码错误"));
            };
            if !matched || disabled_at.is_some() {
                return Err(AccountError::coded("authentication_failed", "用户名或密码错误"));
            }
            if req_acct.as_deref().is_some_and(|expected| expected != account_id) {
                return Err(AccountError::coded("authentication_failed", "接入凭据与目标账号不匹配"));
            }

            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Transparent scrypt-v1 -> scrypt-v2 upgrade inside the same transaction
            if kdf_str != PasswordKdf::ScryptV2.as_str() {
                let (new_salt, new_hash) = hash_password(&pw, PasswordKdf::ScryptV2);
                tx.execute(
                    "UPDATE mobile_accounts SET password_salt = ?1, password_hash = ?2, password_kdf = 'scrypt-v2' WHERE account_id = ?3",
                    params![new_salt, new_hash, account_id],
                )?;
            }
            tx.execute(
                "UPDATE mobile_accounts SET last_seen_at = ?1, last_client_version = CASE WHEN ?2 != '' THEN ?2 ELSE last_client_version END WHERE account_id = ?3",
                params![now_ms, ver, account_id],
            )?;

            let client_access_code = if let Some(inv_id) = req_inv {
                let updated = tx.execute(
                    "UPDATE mobile_registration_invites
                     SET used_count = used_count + 1
                     WHERE invite_id = ?1 AND revoked_at IS NULL AND expires_at > ?2 AND used_count < max_uses",
                    params![inv_id, now_ms],
                )?;
                if updated != 1 {
                    return Err(AccountError::coded("invalid_invite_code", "邀请码已失效"));
                }
                Some(issue_client_access_key_tx(&tx, &account_id, now_ms)?)
            } else {
                None
            };

            let (session_id, token, expires_at) =
                issue_session_tx(&tx, &account_id, &dev, SESSION_TTL_MS, None, "device", false, now_ms)?;
            tx.commit()?;
            Ok(AuthenticatedSession {
                account: AccountRecord { id: account_id, username: actual_username, qq_user_id },
                session_id,
                token,
                token_version: 1,
                session_kind: "device".to_string(),
                expires_at,
                never_expires: false,
                client_access_code,
            })
        })
        .await
    }

    /// Look up an active session by ID without rotating its token.
    /// Returns `(account, token_version, expires_at)` if valid and active.
    pub async fn get_session(
        &self,
        session_id: &str,
        now_ms: i64,
    ) -> Result<Option<(AccountRecord, i64, i64)>, AccountError> {
        let sid = session_id.to_string();
        self.run_db(move |conn| {
            let row = conn
                .query_row(
                    "SELECT s.token_version, s.expires_at, s.revoked_at,
                            a.account_id, a.username, a.disabled_at, COALESCE(l.qq_user_id, '')
                     FROM mobile_account_sessions s
                     JOIN mobile_accounts a ON a.account_id = s.account_id
                     LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
                     WHERE s.session_id = ?1",
                    params![sid],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<i64>>(5)?,
                            r.get::<_, String>(6)?,
                        ))
                    },
                )
                .optional()?;
            let Some((ver, expires_at, revoked_at, account_id, username, disabled_at, qq_user_id)) = row else {
                return Ok(None);
            };
            if revoked_at.is_some() || disabled_at.is_some() || (expires_at != 0 && expires_at <= now_ms) {
                return Ok(None);
            }
            Ok(Some((AccountRecord { id: account_id, username, qq_user_id }, ver, expires_at)))
        })
        .await
    }

    pub async fn logout(
        &self,
        session_id: &str,
        token_version: i64,
        now_ms: i64,
    ) -> Result<bool, AccountError> {
        let sid = session_id.to_string();
        self.run_db(move |conn| {
            let changed = conn.execute(
                "UPDATE mobile_account_sessions
                 SET revoked_at = ?1
                 WHERE session_id = ?2 AND token_version = ?3 AND revoked_at IS NULL",
                params![now_ms, sid, token_version],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn touch_account_last_seen(
        &self,
        account_id: &str,
        now_ms: i64,
        client_version: &str,
    ) -> Result<(), AccountError> {
        let acct_id = account_id.to_string();
        let ver = clean_client_version(client_version);
        self.run_db(move |conn| {
            conn.execute(
                "UPDATE mobile_accounts
                 SET last_seen_at = ?1,
                     last_client_version = CASE WHEN ?2 != '' THEN ?2 ELSE last_client_version END
                 WHERE account_id = ?3",
                params![now_ms, ver, acct_id],
            )?;
            Ok(())
        })
        .await
    }

    /// Single-use session resumption: rotates token, increments `token_version`, promotes `backup` -> `device`.
    pub async fn resume_session(
        &self,
        token: &str,
        device_name: Option<&str>,
        client_version: &str,
        required_account_id: Option<&str>,
        now_ms: i64,
    ) -> Result<AuthenticatedSession, AccountError> {
        if !is_mobile_secret(token) {
            return Err(AccountError::coded("authentication_failed", "登录凭据无效"));
        }
        let token_hash = digest_mobile_secret(token);
        let dev_opt = device_name.map(clean_device).filter(|d| !d.is_empty());
        let ver = clean_client_version(client_version);
        let req_acct = required_account_id.map(ToString::to_string);
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = tx
                .query_row(
                    "SELECT s.session_id, s.account_id, s.token_version, s.session_kind, s.expires_at, s.revoked_at,
                            a.username, a.disabled_at, l.qq_user_id
                     FROM mobile_account_sessions s
                     JOIN mobile_accounts a ON a.account_id = s.account_id
                     LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
                     WHERE s.token_hash = ?1",
                    params![token_hash],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, Option<i64>>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, Option<i64>>(7)?,
                            r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                        ))
                    },
                )
                .optional()?;
            let Some((session_id, account_id, token_version, session_kind, expires_at, revoked_at, username, disabled_at, qq_user_id)) = row else {
                return Err(AccountError::coded("authentication_failed", "登录凭据无效"));
            };
            if revoked_at.is_some()
                || disabled_at.is_some()
                || (expires_at != 0 && expires_at <= now_ms)
                || req_acct.as_deref().is_some_and(|e| e != account_id)
            {
                return Err(AccountError::coded("authentication_failed", "登录凭据无效"));
            }

            let new_token = generate_base64url_secret(32);
            let new_hash = digest_mobile_secret(&new_token);
            let next_ver = token_version + 1;
            let next_expires = now_ms + SESSION_TTL_MS;

            let updated = tx.execute(
                "UPDATE mobile_account_sessions
                 SET token_hash = ?1, token_version = ?2, session_kind = 'device',
                     expires_at = ?3, device_name = COALESCE(?4, device_name)
                 WHERE session_id = ?5 AND token_version = ?6 AND revoked_at IS NULL",
                params![new_hash, next_ver, next_expires, dev_opt, session_id, token_version],
            )?;
            if updated != 1 {
                return Err(AccountError::coded("authentication_failed", "会话已被并发更新"));
            }
            if session_kind == "backup" {
                prune_device_sessions_tx(&tx, &account_id, now_ms, Some(&session_id), 9)?;
            }
            tx.execute(
                "UPDATE mobile_accounts SET last_seen_at = ?1, last_client_version = CASE WHEN ?2 != '' THEN ?2 ELSE last_client_version END WHERE account_id = ?3",
                params![now_ms, ver, account_id],
            )?;
            tx.commit()?;
            Ok(AuthenticatedSession {
                account: AccountRecord { id: account_id, username, qq_user_id },
                session_id,
                token: new_token,
                token_version: next_ver,
                session_kind: "device".to_string(),
                expires_at: next_expires,
                never_expires: false,
                client_access_code: None,
            })
        })
        .await
    }

    pub async fn create_backup_session(
        &self,
        account_id: &str,
        opts: BackupSessionOptions,
        now_ms: i64,
    ) -> Result<AuthenticatedSession, AccountError> {
        if opts.never_expires && opts.ttl_days.is_some() {
            return Err(AccountError::coded("invalid_backup_ttl", "不能同时指定天数与永不过期"));
        }
        let ttl_days = opts.ttl_days.unwrap_or(DEFAULT_BACKUP_SESSION_TTL_DAYS);
        if !opts.never_expires
            && !(MIN_BACKUP_SESSION_TTL_DAYS..=MAX_BACKUP_SESSION_TTL_DAYS).contains(&ttl_days)
        {
            return Err(AccountError::coded("invalid_backup_ttl", "备份有效期须为 1-365 天"));
        }
        let acct_id = account_id.to_string();
        let dev = clean_device(opts.device_name.as_deref().unwrap_or("AN0 配置备份"));
        let ttl_ms = (ttl_days as i64) * DAY_MS;
        let never = opts.never_expires;
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = load_account_tx(&tx, &acct_id)?
                .ok_or_else(|| AccountError::coded("account_not_found", "账号不存在"))?;
            let (session_id, token, expires_at) =
                issue_session_tx(&tx, &acct_id, &dev, ttl_ms, None, "backup", never, now_ms)?;
            tx.commit()?;
            Ok(AuthenticatedSession {
                account: acct,
                session_id,
                token,
                token_version: 1,
                session_kind: "backup".to_string(),
                expires_at,
                never_expires: never,
                client_access_code: None,
            })
        })
        .await
    }

    pub async fn revoke_session(&self, account_id: &str, session_id: &str, now_ms: i64) -> Result<bool, AccountError> {
        let acct_id = account_id.to_string();
        let sid = session_id.to_string();
        self.run_db(move |conn| {
            let changed = conn.execute(
                "UPDATE mobile_account_sessions SET revoked_at = ?1 WHERE account_id = ?2 AND session_id = ?3 AND revoked_at IS NULL",
                params![now_ms, acct_id, sid],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn revoke_all_backup_sessions(
        &self,
        account_id: &str,
        now_ms: i64,
    ) -> Result<Vec<String>, AccountError> {
        let acct_id = account_id.to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut stmt = tx.prepare(
                "SELECT session_id FROM mobile_account_sessions
                 WHERE account_id = ?1 AND session_kind = 'backup' AND revoked_at IS NULL",
            )?;
            let ids: Vec<String> = stmt
                .query_map(params![acct_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            tx.execute(
                "UPDATE mobile_account_sessions SET revoked_at = ?1
                 WHERE account_id = ?2 AND session_kind = 'backup' AND revoked_at IS NULL",
                params![now_ms, acct_id],
            )?;
            tx.commit()?;
            Ok(ids)
        })
        .await
    }

    pub async fn change_password(
        &self,
        account_id: &str,
        current_password: &str,
        new_password: &str,
        device_name: &str,
        now_ms: i64,
    ) -> Result<AuthenticatedSession, AccountError> {
        if !validate_password(new_password) {
            return Err(AccountError::coded("invalid_password", "新密码格式无效"));
        }
        if current_password == new_password {
            return Err(AccountError::coded("password_unchanged", "新密码不能与旧密码相同"));
        }
        let acct_id = account_id.to_string();
        let cur_pw = current_password.to_string();
        let new_pw = new_password.to_string();
        let dev = clean_device(device_name);
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = tx
                .query_row(
                    "SELECT a.username, a.password_salt, a.password_hash, a.password_kdf, l.qq_user_id
                     FROM mobile_accounts a
                     LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
                     WHERE a.account_id = ?1 AND a.disabled_at IS NULL",
                    params![acct_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        ))
                    },
                )
                .optional()?;
            let Some((username, salt, hash, kdf_str, qq_user_id)) = row else {
                return Err(AccountError::coded("account_not_found", "账号不存在"));
            };
            let kdf = PasswordKdf::parse(&kdf_str).unwrap_or(PasswordKdf::ScryptV2);
            if !verify_password_constant_time(Some((&salt, &hash, kdf)), &cur_pw) {
                return Err(AccountError::coded("invalid_current_password", "当前密码错误"));
            }
            let (new_salt, new_hash) = hash_password(&new_pw, PasswordKdf::ScryptV2);
            tx.execute(
                "UPDATE mobile_accounts SET password_salt = ?1, password_hash = ?2, password_kdf = 'scrypt-v2' WHERE account_id = ?3",
                params![new_salt, new_hash, acct_id],
            )?;
            tx.execute(
                "UPDATE mobile_account_sessions SET revoked_at = ?1 WHERE account_id = ?2 AND revoked_at IS NULL",
                params![now_ms, acct_id],
            )?;
            let (session_id, token, expires_at) =
                issue_session_tx(&tx, &acct_id, &dev, SESSION_TTL_MS, None, "device", false, now_ms)?;
            tx.commit()?;
            Ok(AuthenticatedSession {
                account: AccountRecord { id: acct_id, username, qq_user_id },
                session_id,
                token,
                token_version: 1,
                session_kind: "device".to_string(),
                expires_at,
                never_expires: false,
                client_access_code: None,
            })
        })
        .await
    }

    pub async fn create_password_reset_token(
        &self,
        username: &str,
        now_ms: i64,
    ) -> Result<(String, i64), AccountError> {
        let uname = validate_username(username)
            .ok_or_else(|| AccountError::coded("invalid_username", "用户名无效"))?;
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let account_id: Option<String> = tx
                .query_row(
                    "SELECT account_id FROM mobile_accounts WHERE username = ?1 AND disabled_at IS NULL",
                    params![uname],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(account_id) = account_id else {
                return Err(AccountError::coded("account_not_found", "账号不存在"));
            };
            tx.execute("DELETE FROM mobile_password_reset_tokens WHERE account_id = ?1", params![account_id])?;
            let token = generate_base64url_secret(32);
            let hash = digest_mobile_secret(&token);
            let expires_at = now_ms + PASSWORD_RESET_TTL_MS;
            tx.execute(
                "INSERT INTO mobile_password_reset_tokens (token_hash, account_id, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![hash, account_id, now_ms, expires_at],
            )?;
            tx.commit()?;
            Ok((token, expires_at))
        })
        .await
    }

    pub async fn reset_password(
        &self,
        username: &str,
        token: &str,
        new_password: &str,
        required_account_id: Option<&str>,
        now_ms: i64,
    ) -> Result<String, AccountError> {
        let uname = validate_username(username)
            .ok_or_else(|| AccountError::coded("invalid_recovery_code", "找回码无效"))?;
        if !is_mobile_secret(token) {
            return Err(AccountError::coded("invalid_recovery_code", "找回码无效"));
        }
        if !validate_password(new_password) {
            return Err(AccountError::coded("invalid_password", "新密码格式无效"));
        }
        let hash = digest_mobile_secret(token);
        let new_pw = new_password.to_string();
        let req_acct = required_account_id.map(ToString::to_string);
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = tx
                .query_row(
                    "SELECT r.account_id, r.expires_at, r.used_at, a.username
                     FROM mobile_password_reset_tokens r
                     JOIN mobile_accounts a ON a.account_id = r.account_id
                     WHERE r.token_hash = ?1 AND a.disabled_at IS NULL",
                    params![hash],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, String>(3)?)),
                )
                .optional()?;
            let Some((account_id, expires_at, used_at, actual_username)) = row else {
                return Err(AccountError::coded("invalid_recovery_code", "找回码无效或已过期"));
            };
            if used_at.is_some()
                || expires_at <= now_ms
                || actual_username.to_ascii_lowercase() != uname
                || req_acct.as_deref().is_some_and(|expected| expected != account_id)
            {
                return Err(AccountError::coded("invalid_recovery_code", "找回码无效或已过期"));
            }
            let (new_salt, new_hash) = hash_password(&new_pw, PasswordKdf::ScryptV2);
            tx.execute(
                "UPDATE mobile_password_reset_tokens SET used_at = ?1 WHERE token_hash = ?2",
                params![now_ms, hash],
            )?;
            tx.execute(
                "UPDATE mobile_accounts SET password_salt = ?1, password_hash = ?2, password_kdf = 'scrypt-v2' WHERE account_id = ?3",
                params![new_salt, new_hash, account_id],
            )?;
            tx.execute(
                "UPDATE mobile_account_sessions SET revoked_at = ?1 WHERE account_id = ?2 AND revoked_at IS NULL",
                params![now_ms, account_id],
            )?;
            tx.commit()?;
            Ok(account_id)
        })
        .await
    }

    pub async fn create_registration_invite(
        &self,
        input: InviteCreateInput,
        now_ms: i64,
    ) -> Result<InviteRecord, AccountError> {
        let bound_qq = match input.bound_qq.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(q) => validate_qq(q).ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号无效"))?,
            None => String::new(),
        };
        let max_uses = if !bound_qq.is_empty() {
            1
        } else {
            input.max_uses.clamp(1, MAX_INVITE_USES)
        };
        let ttl_ms = if input.ttl_ms <= 0 {
            DEFAULT_INVITE_TTL_MS
        } else {
            input.ttl_ms.clamp(MIN_INVITE_TTL_MS, MAX_INVITE_TTL_MS)
        };
        let note = clean_note(&input.note);
        let created_by = input.created_by;
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let stale_cutoff = now_ms - MAX_INVITE_TTL_MS;
            tx.execute(
                "DELETE FROM mobile_registration_invites
                 WHERE (revoked_at IS NOT NULL AND revoked_at <= ?1) OR expires_at <= ?1",
                params![stale_cutoff],
            )?;
            let active_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM mobile_registration_invites
                 WHERE revoked_at IS NULL AND expires_at > ?1 AND used_count < max_uses",
                params![now_ms],
                |r| r.get(0),
            )?;
            if active_count >= MAX_ACTIVE_INVITES {
                return Err(AccountError::coded("invite_limit_reached", "活跃邀请码数量已达上限"));
            }
            if !bound_qq.is_empty()
                && tx
                    .query_row("SELECT 1 FROM mobile_qq_links WHERE qq_user_id = ?1", params![bound_qq], |r| r.get::<_, i64>(0))
                    .optional()?
                    .is_some()
            {
                return Err(AccountError::coded("qq_already_bound", "该 QQ 已绑定移动账号"));
            }
            let invite_id = Uuid::new_v4().hyphenated().to_string();
            let code = generate_invite_code();
            let access_code = generate_base64url_secret(32);
            let code_hint = invite_code_hint(&code);
            let acc_hint = access_token_hint(&access_code);
            let expires_at = now_ms + ttl_ms;
            tx.execute(
                "INSERT INTO mobile_registration_invites
                 (invite_id, invite_code_hash, invite_code_hint, access_token_hash, access_token_hint,
                  note, bound_qq_user_id, max_uses, used_count, created_by, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, ?11)",
                params![
                    invite_id,
                    digest_mobile_secret(&code),
                    code_hint,
                    digest_mobile_secret(&access_code),
                    acc_hint,
                    note,
                    bound_qq,
                    max_uses as i64,
                    created_by,
                    now_ms,
                    expires_at
                ],
            )?;
            tx.commit()?;
            Ok(InviteRecord {
                invite_id,
                invite_code: Some(code),
                invite_code_hint: code_hint,
                access_code: Some(access_code),
                access_code_hint: acc_hint,
                note,
                bound_qq,
                max_uses,
                used_count: 0,
                created_by,
                created_at: now_ms,
                expires_at,
                ttl_seconds: (ttl_ms / 1000) as u64,
                revoked_at: None,
            })
        })
        .await
    }

    pub async fn create_qq_pairing_token(
        &self,
        qq_user_id: &str,
        now_ms: i64,
    ) -> Result<(String, i64), AccountError> {
        let qq = validate_qq(qq_user_id)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM mobile_qq_pairing_tokens WHERE qq_user_id = ?1 OR expires_at <= ?2",
                params![qq, now_ms],
            )?;
            let token = generate_base64url_secret(32);
            let expires_at = now_ms + PAIRING_TTL_MS;
            tx.execute(
                "INSERT INTO mobile_qq_pairing_tokens (token_hash, qq_user_id, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![digest_mobile_secret(&token), qq, now_ms, expires_at],
            )?;
            tx.commit()?;
            Ok((token, expires_at))
        })
        .await
    }

    pub async fn bind_qq_with_token(
        &self,
        account_id: &str,
        qq_user_id: &str,
        token: &str,
        now_ms: i64,
    ) -> Result<AccountRecord, AccountError> {
        let qq = validate_qq(qq_user_id)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        if !is_mobile_secret(token) {
            return Err(AccountError::coded("invalid_pairing_token", "绑定码无效"));
        }
        let acct_id = account_id.to_string();
        let hash = digest_mobile_secret(token);
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = load_account_tx(&tx, &acct_id)?
                .ok_or_else(|| AccountError::coded("account_not_found", "账号不存在"))?;
            if !acct.qq_user_id.is_empty() {
                return Err(AccountError::coded("already_bound", "当前账号已绑定 QQ"));
            }
            let row = tx
                .query_row(
                    "SELECT qq_user_id, expires_at, used_at FROM mobile_qq_pairing_tokens WHERE token_hash = ?1",
                    params![hash],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?)),
                )
                .optional()?;
            let Some((tok_qq, exp, used)) = row else {
                return Err(AccountError::coded("invalid_pairing_token", "绑定码无效或已过期"));
            };
            if used.is_some() || exp <= now_ms || tok_qq != qq {
                return Err(AccountError::coded("invalid_pairing_token", "绑定码无效或已过期"));
            }
            if tx
                .query_row("SELECT 1 FROM mobile_qq_links WHERE qq_user_id = ?1", params![qq], |r| r.get::<_, i64>(0))
                .optional()?
                .is_some()
            {
                return Err(AccountError::coded("qq_already_bound", "该 QQ 已绑定其他移动账号"));
            }
            tx.execute(
                "UPDATE mobile_qq_pairing_tokens SET used_at = ?1 WHERE token_hash = ?2",
                params![now_ms, hash],
            )?;
            tx.execute(
                "INSERT INTO mobile_qq_links (account_id, qq_user_id, created_at) VALUES (?1, ?2, ?3)",
                params![acct_id, qq, now_ms],
            )?;
            tx.commit()?;
            Ok(AccountRecord { id: acct.id, username: acct.username, qq_user_id: qq })
        })
        .await
    }

    pub async fn create_qq_bind_challenge(
        &self,
        account_id: &str,
        qq_user_id: &str,
        now_ms: i64,
    ) -> Result<(String, i64), AccountError> {
        let qq = validate_qq(qq_user_id)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        let acct_id = account_id.to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = load_account_tx(&tx, &acct_id)?
                .ok_or_else(|| AccountError::coded("account_not_found", "账号不存在"))?;
            if !acct.qq_user_id.is_empty() {
                return Err(AccountError::coded("already_bound", "账号已绑定 QQ"));
            }
            if tx
                .query_row("SELECT 1 FROM mobile_qq_links WHERE qq_user_id = ?1", params![qq], |r| r.get::<_, i64>(0))
                .optional()?
                .is_some()
            {
                return Err(AccountError::coded("qq_already_bound", "该 QQ 已绑定其他账号"));
            }
            let code = generate_qq_bind_challenge_code();
            let expires_at = now_ms + PAIRING_TTL_MS;
            tx.execute(
                "INSERT OR REPLACE INTO mobile_qq_bind_challenges
                 (account_id, qq_user_id, code_hash, created_at, expires_at, used_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
                params![acct_id, qq, digest_mobile_secret(&code), now_ms, expires_at],
            )?;
            tx.commit()?;
            Ok((code, expires_at))
        })
        .await
    }

    pub async fn confirm_qq_bind_challenge(
        &self,
        sender_qq: &str,
        username: &str,
        code: &str,
        now_ms: i64,
    ) -> Result<AccountRecord, AccountError> {
        let qq = validate_qq(sender_qq)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        let uname = validate_username(username)
            .ok_or_else(|| AccountError::coded("invalid_bind_challenge", "绑定验证码无效"))?;
        let norm_code = normalize_qq_bind_challenge_code(code)
            .ok_or_else(|| AccountError::coded("invalid_bind_challenge", "绑定验证码无效"))?;
        let hash = digest_mobile_secret(&norm_code);
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = tx
                .query_row(
                    "SELECT c.account_id, c.qq_user_id, c.code_hash, c.expires_at, c.used_at, a.username
                     FROM mobile_qq_bind_challenges c
                     JOIN mobile_accounts a ON a.account_id = c.account_id
                     WHERE a.username = ?1 AND a.disabled_at IS NULL",
                    params![uname],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, Option<i64>>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((account_id, target_qq, stored_hash, exp, used, actual_username)) = row else {
                return Err(AccountError::coded("invalid_bind_challenge", "绑定验证码无效或已过期"));
            };
            if used.is_some()
                || exp <= now_ms
                || target_qq != qq
                || !constant_time_hex_eq(&stored_hash, &hash)
            {
                return Err(AccountError::coded("invalid_bind_challenge", "绑定验证码无效或已过期"));
            }
            if tx
                .query_row("SELECT 1 FROM mobile_qq_links WHERE account_id = ?1 OR qq_user_id = ?2", params![account_id, qq], |r| r.get::<_, i64>(0))
                .optional()?
                .is_some()
            {
                return Err(AccountError::coded("already_bound", "账号或 QQ 已完成绑定"));
            }
            tx.execute(
                "UPDATE mobile_qq_bind_challenges SET used_at = ?1 WHERE account_id = ?2",
                params![now_ms, account_id],
            )?;
            tx.execute(
                "INSERT INTO mobile_qq_links (account_id, qq_user_id, created_at) VALUES (?1, ?2, ?3)",
                params![account_id, qq, now_ms],
            )?;
            tx.commit()?;
            Ok(AccountRecord { id: account_id, username: actual_username, qq_user_id: qq })
        })
        .await
    }

    /// Transactional UTC daily quota reservation matching `mobile_account_store.js:reserveChatQuota`.
    pub async fn reserve_chat_quota(
        &self,
        session_id: &str,
        expected_token_version: i64,
        expected_qq: &str,
        account_limit: i64,
        server_limit: i64,
        now_ms: i64,
    ) -> Result<QuotaOutcome, AccountError> {
        let sid = session_id.to_string();
        let exp_qq = expected_qq.to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = require_session_sync(&tx, &sid, expected_token_version, now_ms)?;
            if acct.qq_user_id != exp_qq {
                return Err(AccountError::coded("account_changed", "账号绑定状态已变更"));
            }
            let day = utc_day_string(now_ms);
            let prune_day = utc_day_minus_days(now_ms, 7);
            tx.execute("DELETE FROM mobile_chat_usage WHERE day < ?1", params![prune_day])?;

            let acct_owner = format!("account:{}", acct.id);
            let cur_acct: i64 = tx
                .query_row(
                    "SELECT attempts FROM mobile_chat_usage WHERE day = ?1 AND owner = ?2",
                    params![day, acct_owner],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            if cur_acct >= account_limit {
                return Err(AccountError::coded("account_daily_limit", "今日账号对话额度已用完"));
            }
            let cur_srv: i64 = tx
                .query_row(
                    "SELECT attempts FROM mobile_chat_usage WHERE day = ?1 AND owner = 'server'",
                    params![day],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            if cur_srv >= server_limit {
                return Err(AccountError::coded("server_daily_limit", "今日全服对话额度已达上限"));
            }
            tx.execute(
                "INSERT INTO mobile_chat_usage (day, owner, attempts) VALUES (?1, ?2, 1)
                 ON CONFLICT(day, owner) DO UPDATE SET attempts = attempts + 1",
                params![day, acct_owner],
            )?;
            tx.execute(
                "INSERT INTO mobile_chat_usage (day, owner, attempts) VALUES (?1, 'server', 1)
                 ON CONFLICT(day, owner) DO UPDATE SET attempts = attempts + 1",
                params![day],
            )?;
            tx.commit()?;
            Ok(QuotaOutcome {
                day,
                account_attempts: cur_acct + 1,
                server_attempts: cur_srv + 1,
            })
        })
        .await
    }

    pub async fn create_official_identity_request(
        &self,
        bot_id: &str,
        open_id: &str,
        qq_user_id: &str,
        now_ms: i64,
    ) -> Result<OfficialIdentityRequest, AccountError> {
        let qq = validate_qq(qq_user_id)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        let bid = bot_id.trim().to_string();
        let oid = open_id.trim().to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM qq_official_identity_requests WHERE expires_at <= ?1",
                params![now_ms],
            )?;
            if let Some((rid, created_at, expires_at)) = tx
                .query_row(
                    "SELECT request_id, created_at, expires_at FROM qq_official_identity_requests
                     WHERE bot_id = ?1 AND open_id = ?2 AND qq_user_id = ?3",
                    params![bid, oid, qq],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )
                .optional()?
            {
                tx.commit()?;
                return Ok(OfficialIdentityRequest {
                    request_id: rid,
                    bot_id: bid,
                    open_id: oid,
                    qq_user_id: qq,
                    created_at,
                    expires_at,
                });
            }
            let total: i64 = tx.query_row("SELECT COUNT(*) FROM qq_official_identity_requests", [], |r| r.get(0))?;
            if total >= MAX_PENDING_OFFICIAL_IDENTITY_REQUESTS {
                return Err(AccountError::coded("server_busy", "待审批绑定申请已满"));
            }
            let request_id = generate_hex_bytes(6);
            let expires_at = now_ms + OFFICIAL_IDENTITY_REQUEST_TTL_MS;
            tx.execute(
                "INSERT INTO qq_official_identity_requests
                 (request_id, bot_id, open_id, qq_user_id, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![request_id, bid, oid, qq, now_ms, expires_at],
            )?;
            tx.commit()?;
            Ok(OfficialIdentityRequest {
                request_id,
                bot_id: bid,
                open_id: oid,
                qq_user_id: qq,
                created_at: now_ms,
                expires_at,
            })
        })
        .await
    }

    pub async fn resolve_official_identity_qq(
        &self,
        bot_id: &str,
        open_id: &str,
    ) -> Result<Option<String>, AccountError> {
        let bid = bot_id.trim().to_string();
        let oid = open_id.trim().to_string();
        self.run_db(move |conn| {
            let res = conn
                .query_row(
                    "SELECT qq_user_id FROM qq_official_identity_links WHERE bot_id = ?1 AND open_id = ?2",
                    params![bid, oid],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(res)
        })
        .await
    }

    pub async fn create_official_identity_token(
        &self,
        qq_user_id: &str,
        now_ms: i64,
    ) -> Result<(String, i64), AccountError> {
        let qq = validate_qq(qq_user_id)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM qq_official_identity_tokens WHERE qq_user_id = ?1 OR expires_at <= ?2",
                params![qq, now_ms],
            )?;
            let token = generate_base64url_secret(24);
            let expires_at = now_ms + PAIRING_TTL_MS;
            tx.execute(
                "INSERT INTO qq_official_identity_tokens (token_hash, qq_user_id, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![digest_mobile_secret(&token), qq, now_ms, expires_at],
            )?;
            tx.commit()?;
            Ok((token, expires_at))
        })
        .await
    }

    pub async fn bind_official_open_id(
        &self,
        bot_id: &str,
        open_id: &str,
        token: &str,
        now_ms: i64,
    ) -> Result<String, AccountError> {
        let bid = bot_id.trim().to_string();
        let oid = open_id.trim().to_string();
        let tok = token.trim();
        if bid.is_empty() || oid.is_empty() || tok.len() != 32 {
            return Err(AccountError::coded("invalid_pairing_token", "绑定码格式无效"));
        }
        let hash = digest_mobile_secret(tok);
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = tx
                .query_row(
                    "SELECT qq_user_id, expires_at, used_at FROM qq_official_identity_tokens WHERE token_hash = ?1",
                    params![hash],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?)),
                )
                .optional()?;
            let Some((qq, exp, used)) = row else {
                return Err(AccountError::coded("invalid_pairing_token", "绑定码无效或已过期"));
            };
            if used.is_some() || exp <= now_ms {
                return Err(AccountError::coded("invalid_pairing_token", "绑定码无效或已过期"));
            }
            tx.execute(
                "UPDATE qq_official_identity_tokens SET used_at = ?1 WHERE token_hash = ?2",
                params![now_ms, hash],
            )?;
            tx.execute(
                "DELETE FROM qq_official_identity_links WHERE bot_id = ?1 AND (open_id = ?2 OR qq_user_id = ?3)",
                params![bid, oid, qq],
            )?;
            tx.execute(
                "INSERT INTO qq_official_identity_links (bot_id, open_id, qq_user_id, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![bid, oid, qq, now_ms],
            )?;
            tx.execute(
                "DELETE FROM qq_official_identity_requests WHERE bot_id = ?1 AND (open_id = ?2 OR qq_user_id = ?3)",
                params![bid, oid, qq],
            )?;
            tx.commit()?;
            Ok(qq)
        })
        .await
    }

    pub async fn unbind_official_open_id(
        &self,
        bot_id: &str,
        open_id: &str,
    ) -> Result<bool, AccountError> {
        let bid = bot_id.trim().to_string();
        let oid = open_id.trim().to_string();
        self.run_db(move |conn| {
            let changed = conn.execute(
                "DELETE FROM qq_official_identity_links WHERE bot_id = ?1 AND open_id = ?2",
                params![bid, oid],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn unbind_official_identity_by_qq(&self, qq_user_id: &str) -> Result<bool, AccountError> {
        let qq = validate_qq(qq_user_id)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        self.run_db(move |conn| {
            let changed = conn.execute(
                "DELETE FROM qq_official_identity_links WHERE qq_user_id = ?1",
                params![qq],
            )?;
            Ok(changed > 0)
        })
        .await
    }

    pub async fn list_pending_official_identity_requests(
        &self,
        limit: usize,
        offset: usize,
        now_ms: i64,
    ) -> Result<(Vec<OfficialIdentityRequest>, bool), AccountError> {
        let lim = limit.clamp(1, 50) as i64;
        let off = offset as i64;
        self.run_db(move |conn| {
            conn.execute(
                "DELETE FROM qq_official_identity_requests WHERE expires_at <= ?1",
                params![now_ms],
            )?;
            let mut stmt = conn.prepare(
                "SELECT request_id, bot_id, open_id, qq_user_id, created_at, expires_at
                 FROM qq_official_identity_requests
                 WHERE expires_at > ?1
                 ORDER BY created_at ASC LIMIT ?2 OFFSET ?3",
            )?;
            let mut rows = stmt
                .query_map(params![now_ms, lim + 1, off], |r| {
                    Ok(OfficialIdentityRequest {
                        request_id: r.get(0)?,
                        bot_id: r.get(1)?,
                        open_id: r.get(2)?,
                        qq_user_id: r.get(3)?,
                        created_at: r.get(4)?,
                        expires_at: r.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let has_more = rows.len() > lim as usize;
            rows.truncate(lim as usize);
            Ok((rows, has_more))
        })
        .await
    }

    pub async fn approve_official_identity_request(
        &self,
        request_id: &str,
        expected_qq: &str,
        now_ms: i64,
    ) -> Result<(OfficialIdentityRequest, bool), AccountError> {
        let rid = request_id.trim().to_ascii_lowercase();
        let qq = validate_qq(expected_qq)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = tx
                .query_row(
                    "SELECT request_id, bot_id, open_id, qq_user_id, created_at, expires_at
                     FROM qq_official_identity_requests WHERE request_id = ?1",
                    params![rid],
                    |r| {
                        Ok(OfficialIdentityRequest {
                            request_id: r.get(0)?,
                            bot_id: r.get(1)?,
                            open_id: r.get(2)?,
                            qq_user_id: r.get(3)?,
                            created_at: r.get(4)?,
                            expires_at: r.get(5)?,
                        })
                    },
                )
                .optional()?;
            let Some(req) = row else {
                return Err(AccountError::coded("request_not_found", "未找到该绑定申请"));
            };
            if req.expires_at <= now_ms {
                tx.execute(
                    "DELETE FROM qq_official_identity_requests WHERE request_id = ?1",
                    params![rid],
                )?;
                tx.commit()?;
                return Ok((req, true));
            }
            if req.qq_user_id != qq {
                return Err(AccountError::coded(
                    "qq_mismatch",
                    "输入的 QQ 号与该申请记录不一致，已拒绝批准",
                ));
            }
            tx.execute(
                "DELETE FROM qq_official_identity_links WHERE bot_id = ?1 AND (open_id = ?2 OR qq_user_id = ?3)",
                params![req.bot_id, req.open_id, req.qq_user_id],
            )?;
            tx.execute(
                "INSERT INTO qq_official_identity_links (bot_id, open_id, qq_user_id, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![req.bot_id, req.open_id, req.qq_user_id, now_ms],
            )?;
            tx.execute(
                "DELETE FROM qq_official_identity_requests WHERE request_id = ?1",
                params![rid],
            )?;
            tx.commit()?;
            Ok((req, false))
        })
        .await
    }

    pub async fn reject_official_identity_request(
        &self,
        request_id: &str,
        now_ms: i64,
    ) -> Result<bool, AccountError> {
        let rid = request_id.trim().to_ascii_lowercase();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exp: Option<i64> = tx
                .query_row(
                    "SELECT expires_at FROM qq_official_identity_requests WHERE request_id = ?1",
                    params![rid],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(expires_at) = exp else {
                return Err(AccountError::coded("request_not_found", "未找到该绑定申请"));
            };
            tx.execute(
                "DELETE FROM qq_official_identity_requests WHERE request_id = ?1",
                params![rid],
            )?;
            tx.commit()?;
            Ok(expires_at <= now_ms)
        })
        .await
    }

    pub async fn get_account_for_qq(&self, qq_user_id: &str) -> Result<Option<AccountRecord>, AccountError> {
        let Some(qq) = validate_qq(qq_user_id) else {
            return Ok(None);
        };
        self.run_db(move |conn| {
            conn.query_row(
                "SELECT a.account_id, a.username, l.qq_user_id
                 FROM mobile_qq_links l
                 JOIN mobile_accounts a ON a.account_id = l.account_id
                 WHERE l.qq_user_id = ?1 AND a.disabled_at IS NULL",
                params![qq],
                |r| {
                    Ok(AccountRecord {
                        id: r.get(0)?,
                        username: r.get(1)?,
                        qq_user_id: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(AccountError::from)
        })
        .await
    }

    pub async fn unbind_qq_by_admin(
        &self,
        qq_user_id: &str,
        now_ms: i64,
    ) -> Result<Option<AccountRecord>, AccountError> {
        let qq = validate_qq(qq_user_id)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = tx
                .query_row(
                    "SELECT a.account_id, a.username, l.qq_user_id
                     FROM mobile_qq_links l
                     JOIN mobile_accounts a ON a.account_id = l.account_id
                     WHERE l.qq_user_id = ?1 AND a.disabled_at IS NULL",
                    params![qq],
                    |r| {
                        Ok(AccountRecord {
                            id: r.get(0)?,
                            username: r.get(1)?,
                            qq_user_id: r.get(2)?,
                        })
                    },
                )
                .optional()?;
            tx.execute(
                "DELETE FROM mobile_qq_pairing_tokens WHERE qq_user_id = ?1",
                params![qq],
            )?;
            tx.execute(
                "DELETE FROM mobile_qq_bind_challenges WHERE qq_user_id = ?1",
                params![qq],
            )?;
            if let Some(ref a) = acct {
                tx.execute(
                    "DELETE FROM mobile_qq_links WHERE account_id = ?1",
                    params![a.id],
                )?;
                tx.execute(
                    "UPDATE mobile_account_sessions SET revoked_at = ?1 WHERE account_id = ?2 AND revoked_at IS NULL",
                    params![now_ms, a.id],
                )?;
            }
            tx.commit()?;
            Ok(acct)
        })
        .await
    }

    pub async fn list_accounts(&self, limit: usize) -> Result<Vec<AdminAccountRow>, AccountError> {
        let cap = limit.clamp(1, 200) as i64;
        self.run_db(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT a.account_id, a.username, COALESCE(l.qq_user_id, ''), a.created_at,
                        a.last_seen_at, a.last_client_version, l.created_at
                 FROM mobile_accounts a
                 LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
                 WHERE a.disabled_at IS NULL
                 ORDER BY a.created_at ASC LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![cap], |r| {
                    Ok(AdminAccountRow {
                        id: r.get(0)?,
                        username: r.get(1)?,
                        qq_user_id: r.get(2)?,
                        created_at: r.get(3)?,
                        last_seen_at: r.get(4)?,
                        last_client_version: r.get(5)?,
                        bound_at: r.get(6)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn list_sessions(
        &self,
        account_id: &str,
        now_ms: i64,
    ) -> Result<Vec<SessionRecord>, AccountError> {
        let acct_id = account_id.to_string();
        self.run_db(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT session_id, session_kind, device_name, created_at, expires_at
                 FROM mobile_account_sessions
                 WHERE account_id = ?1 AND revoked_at IS NULL AND (expires_at = 0 OR expires_at > ?2)
                 ORDER BY created_at DESC",
            )?;
            let rows = stmt
                .query_map(params![acct_id, now_ms], |r| {
                    let kind: String = r.get(1)?;
                    let expires_at: i64 = r.get(4)?;
                    Ok(SessionRecord {
                        session_id: r.get(0)?,
                        never_expires: kind == "backup" && expires_at == 0,
                        session_kind: kind,
                        device_name: r.get(2)?,
                        created_at: r.get(3)?,
                        expires_at,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn rename_account(
        &self,
        account_id: &str,
        new_username: &str,
    ) -> Result<(AccountRecord, String), AccountError> {
        let next_name = validate_username(new_username)
            .ok_or_else(|| AccountError::coded("invalid_username", "用户名无效"))?;
        let acct_id = account_id.to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = load_account_tx(&tx, &acct_id)?
                .ok_or_else(|| AccountError::coded("account_not_found", "账号不存在"))?;
            if acct.username.eq_ignore_ascii_case(&next_name) {
                return Err(AccountError::coded("username_unchanged", "新用户名与当前用户名相同"));
            }
            if tx
                .query_row(
                    "SELECT 1 FROM mobile_accounts WHERE username = ?1 AND account_id != ?2",
                    params![next_name, acct_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .is_some()
            {
                return Err(AccountError::coded("username_taken", "用户名已被占用"));
            }
            tx.execute(
                "UPDATE mobile_accounts SET username = ?1 WHERE account_id = ?2",
                params![next_name, acct_id],
            )?;
            tx.commit()?;
            let prev = acct.username;
            Ok((AccountRecord { id: acct.id, username: next_name, qq_user_id: acct.qq_user_id }, prev))
        })
        .await
    }

    /// Deletes account & cascades sessions/keys/QQ links (chat history in `an0.db` is preserved).
    pub async fn delete_account(&self, account_id: &str) -> Result<AccountRecord, AccountError> {
        let acct_id = account_id.to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = load_account_tx(&tx, &acct_id)?
                .ok_or_else(|| AccountError::coded("account_not_found", "账号不存在"))?;
            tx.execute("DELETE FROM mobile_accounts WHERE account_id = ?1", params![acct_id])?;
            tx.commit()?;
            Ok(acct)
        })
        .await
    }

    pub async fn admin_bind_qq(
        &self,
        account_id: &str,
        qq_user_id: &str,
        now_ms: i64,
    ) -> Result<AccountRecord, AccountError> {
        let qq = validate_qq(qq_user_id)
            .ok_or_else(|| AccountError::coded("invalid_qq", "QQ 号格式无效"))?;
        let acct_id = account_id.to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = load_account_tx(&tx, &acct_id)?
                .ok_or_else(|| AccountError::coded("account_not_found", "账号不存在"))?;
            if tx
                .query_row(
                    "SELECT 1 FROM mobile_qq_links WHERE qq_user_id = ?1 AND account_id != ?2",
                    params![qq, acct_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .is_some()
            {
                return Err(AccountError::coded("qq_already_bound", "该 QQ 已绑定其他移动账号"));
            }
            tx.execute(
                "INSERT OR REPLACE INTO mobile_qq_links (account_id, qq_user_id, created_at) VALUES (?1, ?2, ?3)",
                params![acct_id, qq, now_ms],
            )?;
            tx.commit()?;
            Ok(AccountRecord { id: acct.id, username: acct.username, qq_user_id: qq })
        })
        .await
    }

    pub async fn admin_unbind_qq(
        &self,
        account_id: &str,
        now_ms: i64,
    ) -> Result<AccountRecord, AccountError> {
        let acct_id = account_id.to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = load_account_tx(&tx, &acct_id)?
                .ok_or_else(|| AccountError::coded("account_not_found", "账号不存在"))?;
            tx.execute("DELETE FROM mobile_qq_links WHERE account_id = ?1", params![acct_id])?;
            tx.execute(
                "UPDATE mobile_account_sessions SET revoked_at = ?1 WHERE account_id = ?2 AND revoked_at IS NULL",
                params![now_ms, acct_id],
            )?;
            tx.commit()?;
            Ok(AccountRecord { id: acct.id, username: acct.username, qq_user_id: String::new() })
        })
        .await
    }

    pub async fn admin_unbind_qq_keep_sessions(
        &self,
        account_id: &str,
    ) -> Result<(AccountRecord, bool, String), AccountError> {
        let acct_id = account_id.to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let acct = load_account_tx(&tx, &acct_id)?
                .ok_or_else(|| AccountError::coded("account_not_found", "账号不存在"))?;
            let prev = acct.qq_user_id.clone();
            let changed = tx.execute("DELETE FROM mobile_qq_links WHERE account_id = ?1", params![acct_id])? > 0;
            tx.commit()?;
            Ok((AccountRecord { id: acct.id, username: acct.username, qq_user_id: String::new() }, changed, prev))
        })
        .await
    }

    pub async fn has_bound_mobile_account(&self, qq_user_id: &str) -> Result<bool, AccountError> {
        let Some(qq) = validate_qq(qq_user_id) else {
            return Ok(false);
        };
        self.run_db(move |conn| {
            let found = conn
                .query_row("SELECT 1 FROM mobile_qq_links WHERE qq_user_id = ?1", params![qq], |_| Ok(true))
                .optional()?
                .unwrap_or(false);
            Ok(found)
        })
        .await
    }

    pub async fn list_registration_invites(&self) -> Result<Vec<InviteRecord>, AccountError> {
        self.run_db(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT invite_id, invite_code_hint, access_token_hint, note, bound_qq_user_id,
                        max_uses, used_count, created_by, created_at, expires_at, revoked_at
                 FROM mobile_registration_invites
                 ORDER BY created_at DESC LIMIT 20",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let created_at: i64 = r.get(8)?;
                    let expires_at: i64 = r.get(9)?;
                    Ok(InviteRecord {
                        invite_id: r.get(0)?,
                        invite_code: None,
                        invite_code_hint: r.get(1)?,
                        access_code: None,
                        access_code_hint: r.get(2)?,
                        note: r.get(3)?,
                        bound_qq: r.get(4)?,
                        max_uses: r.get::<_, i64>(5)? as u64,
                        used_count: r.get::<_, i64>(6)? as u64,
                        created_by: r.get(7)?,
                        created_at,
                        expires_at,
                        ttl_seconds: ((expires_at - created_at).max(0) / 1000) as u64,
                        revoked_at: r.get(10)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    pub async fn revoke_registration_invite(
        &self,
        invite_id: &str,
        now_ms: i64,
    ) -> Result<i64, AccountError> {
        let id = invite_id.to_string();
        self.run_db(move |conn| {
            let changed = conn.execute(
                "UPDATE mobile_registration_invites SET revoked_at = ?1 WHERE invite_id = ?2 AND revoked_at IS NULL",
                params![now_ms, id],
            )?;
            if changed == 0 {
                return Err(AccountError::coded("invite_not_found", "邀请码不存在或已撤销"));
            }
            Ok(now_ms)
        })
        .await
    }

    pub async fn delete_registration_invite(
        &self,
        invite_id: &str,
        now_ms: i64,
    ) -> Result<(), AccountError> {
        let id = invite_id.to_string();
        self.run_db(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = tx
                .query_row(
                    "SELECT used_count, expires_at, revoked_at FROM mobile_registration_invites WHERE invite_id = ?1",
                    params![id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?)),
                )
                .optional()?;
            let Some((used_count, expires_at, revoked_at)) = row else {
                return Err(AccountError::coded("invite_not_found", "邀请码不存在"));
            };
            if used_count > 0 {
                return Err(AccountError::coded("invite_used_protected", "已使用的邀请码不可删除"));
            }
            if revoked_at.is_none() && expires_at > now_ms {
                return Err(AccountError::coded("invite_still_active", "生效中的邀请码请先撤销"));
            }
            tx.execute("DELETE FROM mobile_registration_invites WHERE invite_id = ?1", params![id])?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn prune_expired_invites(&self, now_ms: i64) -> Result<usize, AccountError> {
        self.run_db(move |conn| {
            let deleted = conn.execute(
                "DELETE FROM mobile_registration_invites
                 WHERE used_count = 0 AND (revoked_at IS NOT NULL OR expires_at <= ?1)",
                params![now_ms],
            )?;
            Ok(deleted)
        })
        .await
    }
}

fn load_account_tx(conn: &Connection, account_id: &str) -> Result<Option<AccountRecord>, rusqlite::Error> {
    conn.query_row(
        "SELECT a.account_id, a.username, COALESCE(l.qq_user_id, '')
         FROM mobile_accounts a
         LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
         WHERE a.account_id = ?1 AND a.disabled_at IS NULL",
        params![account_id],
        |r| Ok(AccountRecord { id: r.get(0)?, username: r.get(1)?, qq_user_id: r.get(2)? }),
    )
    .optional()
}

fn require_session_sync(
    conn: &Connection,
    session_id: &str,
    expected_token_version: i64,
    now_ms: i64,
) -> Result<AccountRecord, AccountError> {
    let row = conn
        .query_row(
            "SELECT s.token_version, s.expires_at, s.revoked_at, a.account_id, a.username, a.disabled_at, COALESCE(l.qq_user_id, '')
             FROM mobile_account_sessions s
             JOIN mobile_accounts a ON a.account_id = s.account_id
             LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
             WHERE s.session_id = ?1",
            params![session_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((ver, exp, revoked, id, username, disabled, qq_user_id)) = row else {
        return Err(AccountError::coded("session_expired", "会话无效或已过期"));
    };
    if revoked.is_some()
        || disabled.is_some()
        || ver != expected_token_version
        || (exp != 0 && exp <= now_ms)
    {
        return Err(AccountError::coded("session_expired", "会话无效或已过期"));
    }
    Ok(AccountRecord { id, username, qq_user_id })
}

fn prune_device_sessions_tx(
    conn: &Connection,
    account_id: &str,
    now_ms: i64,
    keep_session_id: Option<&str>,
    max_other: i64,
) -> Result<(), rusqlite::Error> {
    if let Some(keep) = keep_session_id {
        conn.execute(
            "UPDATE mobile_account_sessions SET revoked_at = ?1 WHERE session_id IN (
                SELECT session_id FROM mobile_account_sessions
                WHERE account_id = ?2 AND revoked_at IS NULL AND session_kind = 'device' AND session_id != ?3
                ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?4
            )",
            params![now_ms, account_id, keep, max_other],
        )?;
    } else {
        conn.execute(
            "UPDATE mobile_account_sessions SET revoked_at = ?1 WHERE session_id IN (
                SELECT session_id FROM mobile_account_sessions
                WHERE account_id = ?2 AND revoked_at IS NULL AND session_kind = 'device'
                ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?3
            )",
            params![now_ms, account_id, max_other],
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn issue_session_tx(
    conn: &Connection,
    account_id: &str,
    device_name: &str,
    ttl_ms: i64,
    keep_session_id: Option<&str>,
    session_kind: &str,
    never_expires: bool,
    now_ms: i64,
) -> Result<(String, String, i64), rusqlite::Error> {
    let kind = if session_kind == "backup" { "backup" } else { "device" };
    let is_never = kind == "backup" && never_expires;
    conn.execute(
        "DELETE FROM mobile_account_sessions
         WHERE account_id = ?1 AND (revoked_at IS NOT NULL OR (expires_at > 0 AND expires_at <= ?2))",
        params![account_id, now_ms],
    )?;
    if kind == "backup" {
        conn.execute(
            "UPDATE mobile_account_sessions SET revoked_at = ?1 WHERE session_id IN (
                SELECT session_id FROM mobile_account_sessions
                WHERE account_id = ?2 AND revoked_at IS NULL AND session_kind = 'backup'
                ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?3
            )",
            params![now_ms, account_id, MAX_ACTIVE_BACKUP_SESSIONS - 1],
        )?;
    } else {
        let max_other = if keep_session_id.is_some() { 8 } else { 9 };
        prune_device_sessions_tx(conn, account_id, now_ms, keep_session_id, max_other)?;
    }
    let session_id = Uuid::new_v4().hyphenated().to_string();
    let token = generate_base64url_secret(32);
    let expires_at = if is_never { 0 } else { now_ms + ttl_ms };
    conn.execute(
        "INSERT INTO mobile_account_sessions
         (session_id, account_id, token_hash, token_version, session_kind, device_name, created_at, expires_at)
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7)",
        params![session_id, account_id, digest_mobile_secret(&token), kind, device_name, now_ms, expires_at],
    )?;
    Ok((session_id, token, expires_at))
}

fn issue_client_access_key_tx(
    conn: &Connection,
    account_id: &str,
    now_ms: i64,
) -> Result<String, rusqlite::Error> {
    let ver: i64 = conn
        .query_row("SELECT version FROM mobile_server_access WHERE id = 1", [], |r| r.get(0))
        .optional()?
        .unwrap_or(1);
    conn.execute(
        "UPDATE mobile_client_access_keys SET revoked_at = ?1 WHERE account_id = ?2 AND revoked_at IS NULL",
        params![now_ms, account_id],
    )?;
    let key_id = Uuid::new_v4().hyphenated().to_string();
    let token = generate_base64url_secret(32);
    conn.execute(
        "INSERT INTO mobile_client_access_keys
         (key_id, account_id, token_hash, server_access_version, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![key_id, account_id, digest_mobile_secret(&token), ver, now_ms],
    )?;
    Ok(token)
}

fn chmod_account_files(db_path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db_path.display()));
        if p.exists() {
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
        }
    }
}

fn add_account_column_if_missing(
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

fn init_account_tables(conn: &mut Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mobile_server_access (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            token_hash TEXT NOT NULL,
            version INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS mobile_chat_usage (
            day TEXT NOT NULL,
            owner TEXT NOT NULL,
            attempts INTEGER NOT NULL,
            PRIMARY KEY (day, owner)
        );
        CREATE TABLE IF NOT EXISTS mobile_accounts (
            account_id TEXT PRIMARY KEY,
            username TEXT NOT NULL UNIQUE COLLATE NOCASE,
            password_salt TEXT NOT NULL,
            password_hash TEXT NOT NULL,
            password_kdf TEXT NOT NULL DEFAULT 'scrypt-v2',
            created_at INTEGER NOT NULL,
            last_seen_at INTEGER,
            last_client_version TEXT NOT NULL DEFAULT '',
            disabled_at INTEGER
        );
        CREATE TABLE IF NOT EXISTS mobile_account_sessions (
            session_id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL REFERENCES mobile_accounts(account_id) ON DELETE CASCADE,
            token_hash TEXT NOT NULL UNIQUE,
            token_version INTEGER NOT NULL DEFAULT 1,
            session_kind TEXT NOT NULL DEFAULT 'device',
            device_name TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            revoked_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_mobile_sessions_account
            ON mobile_account_sessions(account_id, revoked_at, expires_at);
        CREATE TABLE IF NOT EXISTS mobile_password_reset_tokens (
            token_hash TEXT PRIMARY KEY,
            account_id TEXT NOT NULL REFERENCES mobile_accounts(account_id) ON DELETE CASCADE,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            used_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_mobile_password_reset_account
            ON mobile_password_reset_tokens(account_id, expires_at, used_at);
        CREATE TABLE IF NOT EXISTS mobile_qq_links (
            account_id TEXT PRIMARY KEY REFERENCES mobile_accounts(account_id) ON DELETE CASCADE,
            qq_user_id TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS mobile_qq_pairing_tokens (
            token_hash TEXT PRIMARY KEY,
            qq_user_id TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            used_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_mobile_pairing_expiry
            ON mobile_qq_pairing_tokens(expires_at, used_at);
        CREATE TABLE IF NOT EXISTS qq_official_identity_links (
            bot_id TEXT NOT NULL,
            open_id TEXT NOT NULL,
            qq_user_id TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (bot_id, open_id),
            UNIQUE (bot_id, qq_user_id)
        );
        CREATE TABLE IF NOT EXISTS qq_official_identity_tokens (
            token_hash TEXT PRIMARY KEY,
            qq_user_id TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            used_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_qq_official_identity_tokens_expiry
            ON qq_official_identity_tokens(expires_at, used_at);
        CREATE TABLE IF NOT EXISTS qq_official_identity_requests (
            request_id TEXT PRIMARY KEY,
            bot_id TEXT NOT NULL,
            open_id TEXT NOT NULL,
            qq_user_id TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_qq_official_requests_openid
            ON qq_official_identity_requests(bot_id, open_id);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_qq_official_requests_qq
            ON qq_official_identity_requests(bot_id, qq_user_id);
        CREATE INDEX IF NOT EXISTS idx_qq_official_requests_expiry
            ON qq_official_identity_requests(expires_at, created_at);
        CREATE TABLE IF NOT EXISTS mobile_registration_invites (
            invite_id TEXT PRIMARY KEY,
            invite_code_hash TEXT NOT NULL UNIQUE,
            invite_code_hint TEXT NOT NULL,
            access_token_hash TEXT NOT NULL UNIQUE,
            access_token_hint TEXT NOT NULL,
            note TEXT NOT NULL DEFAULT '',
            bound_qq_user_id TEXT NOT NULL DEFAULT '',
            max_uses INTEGER NOT NULL DEFAULT 1,
            used_count INTEGER NOT NULL DEFAULT 0,
            created_by TEXT NOT NULL REFERENCES mobile_accounts(account_id) ON DELETE CASCADE,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            revoked_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_mobile_reg_invites_active
            ON mobile_registration_invites(revoked_at, expires_at);
        CREATE TABLE IF NOT EXISTS mobile_client_access_keys (
            key_id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL REFERENCES mobile_accounts(account_id) ON DELETE CASCADE,
            token_hash TEXT NOT NULL UNIQUE,
            server_access_version INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            revoked_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_mobile_client_access_keys_account
            ON mobile_client_access_keys(account_id, revoked_at, server_access_version);
        CREATE TABLE IF NOT EXISTS mobile_qq_bind_challenges (
            account_id TEXT PRIMARY KEY REFERENCES mobile_accounts(account_id) ON DELETE CASCADE,
            qq_user_id TEXT NOT NULL,
            code_hash TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            used_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_mobile_qq_bind_challenges_expiry
            ON mobile_qq_bind_challenges(expires_at, used_at);",
    )?;

    // Legacy migrations: note `password_kdf` defaults to `scrypt-v1` on old DB upgrade!
    add_account_column_if_missing(conn, "mobile_account_sessions", "token_version", "INTEGER NOT NULL DEFAULT 1")?;
    add_account_column_if_missing(conn, "mobile_account_sessions", "session_kind", "TEXT NOT NULL DEFAULT 'device'")?;
    add_account_column_if_missing(conn, "mobile_accounts", "password_kdf", "TEXT NOT NULL DEFAULT 'scrypt-v1'")?;
    add_account_column_if_missing(conn, "mobile_accounts", "last_seen_at", "INTEGER")?;
    add_account_column_if_missing(conn, "mobile_accounts", "last_client_version", "TEXT NOT NULL DEFAULT ''")?;
    add_account_column_if_missing(conn, "mobile_registration_invites", "bound_qq_user_id", "TEXT NOT NULL DEFAULT ''")?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn full_account_lifecycle_scrypt_v1_upgrade_backup_pool_and_quotas() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("mobile_client_db/account.db");

        // Pre-seed a legacy scrypt-v1 account without password_kdf column
        {
            fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let raw = Connection::open(&db_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE mobile_accounts (
                    account_id TEXT PRIMARY KEY,
                    username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                    password_salt TEXT NOT NULL,
                    password_hash TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    disabled_at INTEGER
                );",
            )
            .unwrap();
            let (s1, h1) = hash_password("legacy-pass-1234", PasswordKdf::ScryptV1);
            raw.execute(
                "INSERT INTO mobile_accounts (account_id, username, password_salt, password_hash, created_at)
                 VALUES ('11111111-1111-4111-8111-111111111111', 'legacyuser', ?1, ?2, 1000)",
                params![s1, h1],
            )
            .unwrap();
        }

        let store = AccountStore::open(&db_path).unwrap();
        assert_eq!(fs::metadata(&db_path).unwrap().permissions().mode() & 0o777, 0o600);
        let now = 1_798_718_400_000_i64;

        // Access key + handshake
        let key = store.ensure_server_access_key(now).await.unwrap();
        let raw_tok = key.created_token.clone().unwrap();
        let auth = store
            .verify_handshake_credential(&format!("Bearer {raw_tok}"), now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(auth.scope, HandshakeScope::Global);

        // Login legacy user -> transparently upgrades to scrypt-v2
        let sess = store
            .login("LegacyUser", "legacy-pass-1234", "Pixel", "AN0 0.8.14 (Build 71)", None, None, now)
            .await
            .unwrap();
        assert_eq!(sess.account.username, "legacyuser");
        {
            let conn = store.conn.lock().unwrap();
            let kdf: String = conn
                .query_row("SELECT password_kdf FROM mobile_accounts WHERE username = 'legacyuser'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(kdf, "scrypt-v2");
        }

        // Backup session survives 12 device logins (isolated pool!) & promotes on single-use resume
        let backup = store
            .create_backup_session(
                &sess.account.id,
                BackupSessionOptions { device_name: Some("bak".into()), ttl_days: None, never_expires: true },
                now,
            )
            .await
            .unwrap();
        assert_eq!(backup.expires_at, 0);
        assert!(backup.never_expires);
        for i in 0..12 {
            store
                .login("legacyuser", "legacy-pass-1234", &format!("dev-{i}"), "", None, None, now + i * 10)
                .await
                .unwrap();
        }
        let promoted = store.resume_session(&backup.token, Some("Restored"), "", None, now + 500).await.unwrap();
        assert_eq!(promoted.session_kind, "device");
        assert_eq!(promoted.token_version, 2);
        // Replay of old backup token MUST fail
        assert!(store.resume_session(&backup.token, None, "", None, now + 600).await.is_err());

        // Transactional UTC daily quota
        let q1 = store
            .reserve_chat_quota(&promoted.session_id, promoted.token_version, "", 2, 10, now + 700)
            .await
            .unwrap();
        assert_eq!(q1.account_attempts, 1);
        store
            .reserve_chat_quota(&promoted.session_id, promoted.token_version, "", 2, 10, now + 800)
            .await
            .unwrap();
        let err = store
            .reserve_chat_quota(&promoted.session_id, promoted.token_version, "", 2, 10, now + 900)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "account_daily_limit");

        // Self-service QQ bind challenge
        let (bind_code, _) = store.create_qq_bind_challenge(&sess.account.id, "123456789", now + 1000).await.unwrap();
        let bound = store.confirm_qq_bind_challenge("123456789", "legacyuser", &bind_code, now + 1100).await.unwrap();
        assert_eq!(bound.qq_user_id, "123456789");
        assert_eq!(mobile_memory_user_id(&bound), "123456789");
        assert!(store.has_bound_mobile_account("123456789").await.unwrap());

        // Invite creation + onboarding register + client_access_key + used-invite delete protection
        let inv = store
            .create_registration_invite(
                InviteCreateInput {
                    created_by: sess.account.id.clone(),
                    note: "friend".into(),
                    max_uses: 2,
                    ttl_ms: DEFAULT_INVITE_TTL_MS,
                    bound_qq: Some("987654321".into()), // forces max_uses = 1
                },
                now + 2000,
            )
            .await
            .unwrap();
        assert_eq!(inv.max_uses, 1);
        let invited = store
            .register_with_invite(
                InviteRegisterInput {
                    username: "invited_user",
                    password: "InvitedUser#2026!",
                    invite_code: inv.invite_code.as_deref().unwrap(),
                    required_invite_id: Some(&inv.invite_id),
                    device_name: "Mate",
                    client_version: "AN0 0.8.14 (Build 71)",
                },
                now + 2100,
            )
            .await
            .unwrap();
        assert_eq!(invited.account.qq_user_id, "987654321");
        let client_key = invited.client_access_code.as_deref().unwrap();
        let ck_auth = store
            .verify_handshake_credential(&format!("Bearer {client_key}"), now + 2200)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ck_auth.scope, HandshakeScope::ClientKey);
        assert_eq!(ck_auth.account_id.as_deref(), Some(invited.account.id.as_str()));

        // Used invite cannot be deleted (`invite_used_protected`)
        let del_err = store
            .delete_registration_invite(&inv.invite_id, now + 2300)
            .await
            .unwrap_err();
        assert_eq!(del_err.code(), "invite_used_protected");

        // Admin unbind QQ revokes all active sessions for target account
        store.admin_unbind_qq(&invited.account.id, now + 2400).await.unwrap();
        assert!(
            store
                .resume_session(&invited.token, None, "", None, now + 2500)
                .await
                .is_err()
        );
    }
}
