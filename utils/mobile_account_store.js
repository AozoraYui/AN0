import fs from 'node:fs'
import path from 'node:path'
import { promisify } from 'node:util'
import { randomBytes, randomUUID, scrypt as scryptCallback, timingSafeEqual, createHash } from 'node:crypto'
import sqlite3 from 'sqlite3'
import { EventEmitter } from 'node:events'
import { digestMobileSecret, matchesMobileAccessKey } from './mobile_ws_security.js'
import { isSupportedPlatformId } from './platform_compat.js'
import { PLUGIN_MOBILE_ACCOUNT_DB_FILE } from './plugin_paths.js'

const scrypt = promisify(scryptCallback)
const SESSION_TTL_MS = 30 * 24 * 60 * 60 * 1000
const DAY_MS = 24 * 60 * 60 * 1000
const BACKUP_SESSION_TTL_MS = 7 * DAY_MS
export const MIN_BACKUP_SESSION_TTL_DAYS = 1
export const MAX_BACKUP_SESSION_TTL_DAYS = 365
export const MAX_ACTIVE_BACKUP_SESSIONS = 5
const SESSION_KIND_DEVICE = 'device'
const SESSION_KIND_BACKUP = 'backup'
const PAIRING_TTL_MS = 5 * 60 * 1000
export const DEFAULT_INVITE_TTL_MS = 5 * 60 * 1000
export const MIN_INVITE_TTL_MS = 60 * 1000
export const MAX_INVITE_TTL_MS = 7 * 24 * 60 * 60 * 1000
const MAX_ACTIVE_INVITES = 20
const MAX_INVITE_USES = 10
const INVITE_CODE_ALPHABET = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789'
const PASSWORD_RESET_TTL_MS = 10 * 60 * 1000
const OFFICIAL_BOT_PAIRING_TTL_MS = 5 * 60 * 1000
const OFFICIAL_IDENTITY_REQUEST_TTL_MS = 2 * 60 * 60 * 1000
const MAX_PENDING_OFFICIAL_IDENTITY_REQUESTS = 1000
const DUMMY_SALT = Buffer.from('ai-plugin-mobile-account-dummy-salt')
const hashToken = token => createHash('sha256').update(token).digest('hex')

export class MobileAccountError extends Error {
    constructor(code, message) { super(message); this.code = code }
}
function fail(code, message) { throw new MobileAccountError(code, message) }
function usernameOf(value) {
    if (typeof value !== 'string' || !/^[a-z0-9_.-]{3,32}$/i.test(value.trim())) {
        fail('invalid_username', '用户名须为 3-32 位字母、数字或 ._-')
    }
    return value.trim().toLowerCase()
}
function passwordOf(value) {
    if (typeof value !== 'string' || Array.from(value).length < 10 || Array.from(value).length > 128 || Buffer.byteLength(value) > 512) {
        fail('invalid_password', '密码须为 10-128 个字符，最多 512 字节')
    }
    return value
}
function qqOf(value) {
    if (typeof value !== 'string' || !/^\d{5,12}$/.test(value)) fail('invalid_qq', 'QQ 号格式无效')
    return value
}
const deviceOf = value => typeof value === 'string' ? value.replace(/[\x00-\x1f\x7f]/g, '').trim().slice(0, 80) : ''
const inviteNoteOf = value => typeof value === 'string' ? value.replace(/[\x00-\x1f\x7f]/g, '').trim().slice(0, 40) : ''
const clientVersionOf = value => typeof value === 'string' ? value.replace(/[\x00-\x1f\x7f]/g, '').trim().slice(0, 64) : ''
const validToken = value => typeof value === 'string' && /^[A-Za-z0-9_-]{43}$/.test(value)
function generateInviteCode() {
    const bytes = randomBytes(12)
    let raw = ''
    for (let i = 0; i < 12; i++) raw += INVITE_CODE_ALPHABET[bytes[i] & 31]
    return `AN0-${raw.slice(0, 4)}-${raw.slice(4, 8)}-${raw.slice(8, 12)}`
}
function generateQqBindChallengeCode() {
    const bytes = randomBytes(8)
    let raw = ''
    for (let i = 0; i < 8; i++) raw += INVITE_CODE_ALPHABET[bytes[i] & 31]
    return `${raw.slice(0, 4)}-${raw.slice(4, 8)}`
}
export function normalizeQqBindChallengeCode(value) {
    if (typeof value !== 'string') return ''
    const cleaned = value.trim().toUpperCase().replace(/[\s-]+/g, '')
    if (!/^[ABCDEFGHJKLMNPQRSTUVWXYZ23456789]{8}$/.test(cleaned)) return ''
    return `${cleaned.slice(0, 4)}-${cleaned.slice(4, 8)}`
}
export function normalizeInviteCode(value) {
    if (typeof value !== 'string') return ''
    const cleaned = value.trim().toUpperCase().replace(/[\s-]+/g, '')
    let body = ''
    if (cleaned.length === 15 && cleaned.startsWith('AN0')) body = cleaned.slice(3)
    else if (cleaned.length === 12) body = cleaned
    else return ''
    if (!/^[ABCDEFGHJKLMNPQRSTUVWXYZ23456789]{12}$/.test(body)) return ''
    return `AN0-${body.slice(0, 4)}-${body.slice(4, 8)}-${body.slice(8, 12)}`
}
const publicAccount = row => row ? { id: row.account_id, username: row.username, qqUserId: row.qq_user_id || '' } : null

export const MOBILE_ACCOUNT_DB_FILE = PLUGIN_MOBILE_ACCOUNT_DB_FILE
export const mobileMemoryUserId = account => account.qqUserId || `mobile_${account.id}`

export class MobileAccountStore extends EventEmitter {
    constructor({ dbPath = MOBILE_ACCOUNT_DB_FILE, clock = () => Date.now() } = {}) {
        super()
        this.pendingOperations = 0
        this.dbPath = path.resolve(dbPath)
        this.clock = clock
        this.queue = Promise.resolve()
        this.closing = false
        this.identityRequestCleanupTimer = null
        fs.mkdirSync(path.dirname(this.dbPath), { recursive: true, mode: 0o700 })
        fs.chmodSync(path.dirname(this.dbPath), 0o700)
        let opened, failed
        this._opened = new Promise((resolve, reject) => { opened = resolve; failed = reject })
        this.db = new sqlite3.Database(this.dbPath, error => error ? failed(error) : opened())
        this._ready = this._initialize()
        // Startup failures are surfaced by waitForReady, and their file handles are closed.
        this._ready.catch(() => { void this.close().catch(() => {}) })
    }
    async _initialize() {
        await this._opened
        this.db.configure('busyTimeout', 5000)
        await this._exec('PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;')
        await this._exec(`
            CREATE TABLE IF NOT EXISTS mobile_server_access (
                id INTEGER PRIMARY KEY CHECK (id = 1), token_hash TEXT NOT NULL,
                version INTEGER NOT NULL, updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS mobile_chat_usage (
                day TEXT NOT NULL, owner TEXT NOT NULL, attempts INTEGER NOT NULL,
                PRIMARY KEY (day, owner)
            );
            CREATE TABLE IF NOT EXISTS mobile_accounts (
                account_id TEXT PRIMARY KEY, username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                password_salt TEXT NOT NULL, password_hash TEXT NOT NULL,
                password_kdf TEXT NOT NULL DEFAULT 'scrypt-v2',
                created_at INTEGER NOT NULL, last_seen_at INTEGER, last_client_version TEXT NOT NULL DEFAULT '', disabled_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS mobile_account_sessions (
                session_id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL REFERENCES mobile_accounts(account_id) ON DELETE CASCADE,
                token_hash TEXT NOT NULL UNIQUE, token_version INTEGER NOT NULL DEFAULT 1,
                session_kind TEXT NOT NULL DEFAULT 'device',
                device_name TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL, revoked_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_mobile_sessions_account ON mobile_account_sessions(account_id, revoked_at, expires_at);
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
                qq_user_id TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS mobile_qq_pairing_tokens (
                token_hash TEXT PRIMARY KEY, qq_user_id TEXT NOT NULL,
                created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, used_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_mobile_pairing_expiry ON mobile_qq_pairing_tokens(expires_at, used_at);
            CREATE TABLE IF NOT EXISTS qq_official_identity_links (
                bot_id TEXT NOT NULL, open_id TEXT NOT NULL, qq_user_id TEXT NOT NULL, created_at INTEGER NOT NULL,
                PRIMARY KEY (bot_id, open_id), UNIQUE (bot_id, qq_user_id)
            );
            CREATE TABLE IF NOT EXISTS qq_official_identity_tokens (
                token_hash TEXT PRIMARY KEY, qq_user_id TEXT NOT NULL UNIQUE,
                created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, used_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_qq_official_identity_tokens_expiry
                ON qq_official_identity_tokens(expires_at, used_at);
            CREATE TABLE IF NOT EXISTS qq_official_identity_requests (
                request_id TEXT PRIMARY KEY, bot_id TEXT NOT NULL, open_id TEXT NOT NULL,
                qq_user_id TEXT NOT NULL, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL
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
                ON mobile_qq_bind_challenges(expires_at, used_at);
        `)
        const columns = await this._all('PRAGMA table_info(mobile_account_sessions)')
        if (!columns.some(row => row.name === 'token_version')) {
            await this._exec('ALTER TABLE mobile_account_sessions ADD COLUMN token_version INTEGER NOT NULL DEFAULT 1')
        }
        if (!columns.some(row => row.name === 'session_kind')) {
            await this._exec("ALTER TABLE mobile_account_sessions ADD COLUMN session_kind TEXT NOT NULL DEFAULT 'device'")
        }
        const accountColumns = await this._all('PRAGMA table_info(mobile_accounts)')
        if (!accountColumns.some(row => row.name === 'password_kdf')) {
            await this._exec("ALTER TABLE mobile_accounts ADD COLUMN password_kdf TEXT NOT NULL DEFAULT 'scrypt-v1'")
        }
        if (!accountColumns.some(row => row.name === 'last_seen_at')) {
            await this._exec('ALTER TABLE mobile_accounts ADD COLUMN last_seen_at INTEGER')
        }
        if (!accountColumns.some(row => row.name === 'last_client_version')) {
            await this._exec("ALTER TABLE mobile_accounts ADD COLUMN last_client_version TEXT NOT NULL DEFAULT ''")
        }
        const inviteColumns = await this._all('PRAGMA table_info(mobile_registration_invites)')
        if (!inviteColumns.some(row => row.name === 'bound_qq_user_id')) {
            await this._exec("ALTER TABLE mobile_registration_invites ADD COLUMN bound_qq_user_id TEXT NOT NULL DEFAULT ''")
        }
        await this._expireQQOfficialIdentityRequests()
        for (const suffix of ['', '-wal', '-shm']) {
            if (fs.existsSync(this.dbPath + suffix)) fs.chmodSync(this.dbPath + suffix, 0o600)
        }
        this.identityRequestCleanupTimer = setInterval(() => {
            void this._op(() => this._expireQQOfficialIdentityRequests()).catch(() => {})
        }, 15 * 60 * 1000)
        this.identityRequestCleanupTimer.unref?.()
    }
    async _expireQQOfficialIdentityRequests(now = this.clock()) {
        await this._run('DELETE FROM qq_official_identity_requests WHERE expires_at <= ?', [now])
    }
    async waitForReady() { await this._ready }
    _run(sql, args = []) {
        return new Promise((resolve, reject) => this.db.run(sql, args, function(error) {
            error ? reject(error) : resolve({ changes: this.changes, lastID: this.lastID })
        }))
    }
    _get(sql, args = []) { return new Promise((resolve, reject) => this.db.get(sql, args, (err, row) => err ? reject(err) : resolve(row || null))) }
    _all(sql, args = []) { return new Promise((resolve, reject) => this.db.all(sql, args, (err, rows) => err ? reject(err) : resolve(rows || []))) }
    _exec(sql) { return new Promise((resolve, reject) => this.db.exec(sql, err => err ? reject(err) : resolve())) }
    // Every public operation reserves the same queue, including reads and authorization leases.
    // No unrelated SQL can accidentally run inside another operation's transaction.
    _op(callback) {
        if (this.closing) return Promise.reject(new Error('Account store is closing'))
        if (this.pendingOperations >= 32) return Promise.reject(new MobileAccountError('server_busy', '账户服务繁忙，请稍后重试'))
        this.pendingOperations++
        const pending = this.queue.then(async () => { await this._ready; return callback() })
            .finally(() => { this.pendingOperations-- })
        this.queue = pending.catch(() => {})
        return pending
    }
    async _transaction(callback) {
        await this._exec('BEGIN IMMEDIATE')
        try {
            const result = await callback()
            await this._exec('COMMIT')
            return result
        } catch (error) {
            await this._exec('ROLLBACK').catch(() => {})
            throw error
        }
    }
    async _digest(password, salt, kdf = 'scrypt-v2') {
        // Both versions use 16 MiB; v2 raises CPU cost without increasing the
        // Yunzai process's memory footprint per password verification.
        if (!['scrypt-v1', 'scrypt-v2'].includes(kdf)) throw new Error('Unknown password KDF')
        return Buffer.from(await scrypt(password, salt, 64, { N: 16384, r: 8, p: kdf === 'scrypt-v2' ? 5 : 1, maxmem: 64 * 1024 * 1024 }))
    }
    async _passwordMatches(row, password) {
        let valid = true
        try { passwordOf(password) } catch { valid = false }
        const actual = await this._digest(valid ? password : '', row ? Buffer.from(row.password_salt, 'hex') : DUMMY_SALT, row?.password_kdf || 'scrypt-v2')
        const expected = row ? Buffer.from(row.password_hash, 'hex') : Buffer.alloc(64)
        return actual.length === expected.length && timingSafeEqual(actual, expected) && valid && Boolean(row)
    }
    async _pruneDeviceSessions(accountId, now, keepSessionId = null, maxOther = 9) {
        if (keepSessionId) {
            await this._run(`UPDATE mobile_account_sessions SET revoked_at = ? WHERE session_id IN (
                SELECT session_id FROM mobile_account_sessions
                WHERE account_id = ? AND revoked_at IS NULL AND session_kind = ? AND session_id != ?
                ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?
            )`, [now, accountId, SESSION_KIND_DEVICE, keepSessionId, maxOther])
        } else {
            await this._run(`UPDATE mobile_account_sessions SET revoked_at = ? WHERE session_id IN (
                SELECT session_id FROM mobile_account_sessions
                WHERE account_id = ? AND revoked_at IS NULL AND session_kind = ?
                ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?
            )`, [now, accountId, SESSION_KIND_DEVICE, maxOther])
        }
    }
    async _issueSession(accountId, deviceName, {
        ttlMs = SESSION_TTL_MS,
        keepSessionId = null,
        sessionKind = SESSION_KIND_DEVICE,
        neverExpires = false
    } = {}) {
        const now = this.clock()
        const kind = sessionKind === SESSION_KIND_BACKUP ? SESSION_KIND_BACKUP : SESSION_KIND_DEVICE
        const isNeverExpires = kind === SESSION_KIND_BACKUP && neverExpires === true
        // Remove already revoked or time-expired rows (expires_at = 0 denotes non-expiring backup tokens).
        await this._run('DELETE FROM mobile_account_sessions WHERE account_id = ? AND (revoked_at IS NOT NULL OR (expires_at > 0 AND expires_at <= ?))', [accountId, now])
        if (kind === SESSION_KIND_BACKUP) {
            // Backup transfer tokens live in an isolated pool so routine device logins never evict them,
            // and issuing backup tokens never evicts active device sessions.
            await this._run(`UPDATE mobile_account_sessions SET revoked_at = ? WHERE session_id IN (
                SELECT session_id FROM mobile_account_sessions
                WHERE account_id = ? AND revoked_at IS NULL AND session_kind = ?
                ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?
            )`, [now, accountId, SESSION_KIND_BACKUP, MAX_ACTIVE_BACKUP_SESSIONS - 1])
        } else {
            await this._pruneDeviceSessions(accountId, now, keepSessionId, keepSessionId ? 8 : 9)
        }
        const sessionId = randomUUID(), token = randomBytes(32).toString('base64url')
        const expiresAt = isNeverExpires ? 0 : now + ttlMs
        await this._run(`INSERT INTO mobile_account_sessions
            (session_id, account_id, token_hash, session_kind, device_name, created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?)`,
        [sessionId, accountId, hashToken(token), kind, deviceOf(deviceName), now, expiresAt])
        return { sessionId, token, expiresAt, neverExpires: isNeverExpires, sessionKind: kind, deviceName: deviceOf(deviceName), tokenVersion: 1 }
    }
    async _session(sessionId) {
        const row = await this._get(`SELECT s.*, a.username, a.disabled_at, l.qq_user_id
            FROM mobile_account_sessions s JOIN mobile_accounts a ON a.account_id = s.account_id
            LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id WHERE s.session_id = ?`, [sessionId])
        if (!row || row.revoked_at !== null || row.disabled_at !== null || (row.expires_at > 0 && row.expires_at <= this.clock())) return null
        return {
            sessionId: row.session_id,
            tokenVersion: row.token_version,
            expiresAt: row.expires_at,
            neverExpires: row.expires_at === 0,
            sessionKind: row.session_kind || SESSION_KIND_DEVICE,
            deviceName: row.device_name || "",
            account: publicAccount(row)
        }
    }
    async _requireSession(sessionId, tokenVersion) {
        const session = await this._session(sessionId)
        if (!session || (tokenVersion !== undefined && session.tokenVersion !== tokenVersion)) fail('session_expired', '会话已失效，请重新登录')
        return session
    }
    register(username, password, deviceName = '') {
        return this._op(async () => {
            username = usernameOf(username); password = passwordOf(password)
            const salt = randomBytes(16), digest = await this._digest(password, salt), accountId = randomUUID()
            try {
                return await this._transaction(async () => {
                    const now = this.clock()
                    await this._run(`INSERT INTO mobile_accounts (account_id, username, password_salt, password_hash, created_at, last_seen_at, password_kdf)
                        VALUES (?, ?, ?, ?, ?, ?, 'scrypt-v2')`, [accountId, username, salt.toString('hex'), digest.toString('hex'), now, now])
                    return { account: { id: accountId, username, qqUserId: '' }, ...await this._issueSession(accountId, deviceName) }
                })
            } catch (error) {
                if (error.code === 'SQLITE_CONSTRAINT') fail('username_taken', '用户名已被使用')
                throw error
            }
        })
    }
    login(username, password, deviceName = '') {
        return this._op(async () => {
            try { username = usernameOf(username) } catch { username = '' }
            const row = await this._get(`SELECT a.*, l.qq_user_id FROM mobile_accounts a
                LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id WHERE a.username = ?`, [username])
            if (!await this._passwordMatches(row, password) || row.disabled_at !== null) fail('authentication_failed', '用户名或密码错误')
            return this._transaction(async () => {
                if (row.password_kdf !== 'scrypt-v2') {
                    const salt = randomBytes(16), digest = await this._digest(password, salt)
                    await this._run("UPDATE mobile_accounts SET password_salt = ?, password_hash = ?, password_kdf = 'scrypt-v2' WHERE account_id = ?",
                        [salt.toString('hex'), digest.toString('hex'), row.account_id])
                }
                const now = this.clock()
                await this._run('UPDATE mobile_accounts SET last_seen_at = ? WHERE account_id = ?', [now, row.account_id])
                return { account: publicAccount(row), ...await this._issueSession(row.account_id, deviceName) }
            })
        })
    }
    loginWithOnboardingInvite(username, password, deviceName = '', { requiredInviteId = null, serverAccessVersion = 1 } = {}) {
        return this._op(async () => {
            try { username = usernameOf(username) } catch { username = '' }
            const row = await this._get(`SELECT a.*, l.qq_user_id FROM mobile_accounts a
                LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id WHERE a.username = ?`, [username])
            if (!await this._passwordMatches(row, password) || row.disabled_at !== null) fail('authentication_failed', '用户名或密码错误')
            const inviteId = typeof requiredInviteId === 'string' ? requiredInviteId.trim().toLowerCase() : ''
            if (!/^[0-9a-f-]{36}$/i.test(inviteId)) {
                fail('invalid_invite_code', '临时接入码无效、已过期或已用完')
            }
            return this._transaction(async () => {
                const now = this.clock()
                const updated = await this._run(`UPDATE mobile_registration_invites
                    SET used_count = used_count + 1
                    WHERE invite_id = ? AND revoked_at IS NULL AND expires_at > ? AND used_count < max_uses`,
                [inviteId, now])
                if (updated.changes !== 1) fail('invalid_invite_code', '临时接入码无效、已过期或已用完')
                if (row.password_kdf !== 'scrypt-v2') {
                    const salt = randomBytes(16), digest = await this._digest(password, salt)
                    await this._run("UPDATE mobile_accounts SET password_salt = ?, password_hash = ?, password_kdf = 'scrypt-v2', last_seen_at = ? WHERE account_id = ?",
                        [salt.toString('hex'), digest.toString('hex'), now, row.account_id])
                } else {
                    await this._run('UPDATE mobile_accounts SET last_seen_at = ? WHERE account_id = ?', [now, row.account_id])
                }
                const session = await this._issueSession(row.account_id, deviceName)
                const clientAccessCode = randomBytes(32).toString('base64url')
                await this._run(`INSERT INTO mobile_client_access_keys (key_id, account_id, token_hash, server_access_version, created_at)
                    VALUES (?, ?, ?, ?, ?)`,
                [randomUUID(), row.account_id, digestMobileSecret(clientAccessCode), serverAccessVersion, now])
                return {
                    account: publicAccount(row),
                    ...session,
                    clientAccessCode
                }
            })
        })
    }
    touchAccountLastSeen(accountId, timestamp = this.clock(), clientVersion = '') {
        const id = String(accountId ?? '').trim().toLowerCase()
        if (!/^[0-9a-f-]{36}$/i.test(id)) return Promise.resolve(false)
        const ts = Number.isFinite(timestamp) && timestamp > 0 ? Math.floor(timestamp) : this.clock()
        const version = clientVersionOf(clientVersion)
        return this._op(async () => {
            const res = version
                ? await this._run(
                    'UPDATE mobile_accounts SET last_seen_at = CASE WHEN last_seen_at IS NULL OR last_seen_at < ? THEN ? ELSE last_seen_at END, last_client_version = ? WHERE account_id = ?',
                    [ts, ts, version, id]
                )
                : await this._run(
                    'UPDATE mobile_accounts SET last_seen_at = CASE WHEN last_seen_at IS NULL OR last_seen_at < ? THEN ? ELSE last_seen_at END WHERE account_id = ?',
                    [ts, ts, id]
                )
            return res.changes > 0
        })
    }
    resumeSession(token, deviceName = '') {
        return this._op(() => this._transaction(async () => {
            if (!validToken(token)) return null
            const row = await this._get('SELECT session_id FROM mobile_account_sessions WHERE token_hash = ?', [hashToken(token)])
            const current = row && await this._session(row.session_id)
            if (!current) return null
            const now = this.clock()
            const next = randomBytes(32).toString('base64url'), expiresAt = now + SESSION_TTL_MS
            const promotedFromBackup = current.sessionKind === SESSION_KIND_BACKUP
            await this._run(`UPDATE mobile_account_sessions SET token_hash = ?, token_version = token_version + 1,
                session_kind = ?, expires_at = ?, device_name = CASE WHEN ? = '' THEN device_name ELSE ? END WHERE session_id = ?`,
            [hashToken(next), SESSION_KIND_DEVICE, expiresAt, deviceOf(deviceName), deviceOf(deviceName), current.sessionId])
            if (promotedFromBackup) {
                await this._pruneDeviceSessions(current.account.id, now, current.sessionId, 9)
            }
            await this._run('UPDATE mobile_accounts SET last_seen_at = ? WHERE account_id = ?', [now, current.account.id])
            const resolvedDeviceName = deviceOf(deviceName) || current.deviceName || ""
            return {
                ...current,
                token: next,
                tokenVersion: current.tokenVersion + 1,
                expiresAt,
                neverExpires: false,
                sessionKind: SESSION_KIND_DEVICE,
                deviceName: resolvedDeviceName,
                promotedFromBackup
            }
        }))
    }
    async _replaceServerAccessKey({ revokeClientKeys = false, revokeInvites = false } = {}) {
        const token = randomBytes(32).toString('base64url')
        const shouldRevokeClientKeys = revokeClientKeys === true
        const shouldRevokeInvites = revokeInvites === true
        const result = await this._transaction(async () => {
            const row = await this._get('SELECT version FROM mobile_server_access WHERE id = 1')
            const version = (row?.version || 0) + 1, updatedAt = this.clock(), tokenHash = digestMobileSecret(token)
            await this._run(`INSERT INTO mobile_server_access (id, token_hash, version, updated_at) VALUES (1, ?, ?, ?)
                ON CONFLICT(id) DO UPDATE SET token_hash = excluded.token_hash, version = excluded.version, updated_at = excluded.updated_at`,
            [tokenHash, version, updatedAt])
            if (shouldRevokeClientKeys) {
                await this._run('UPDATE mobile_client_access_keys SET revoked_at = ? WHERE revoked_at IS NULL', [updatedAt])
            }
            if (shouldRevokeInvites) {
                await this._run('UPDATE mobile_registration_invites SET revoked_at = ? WHERE revoked_at IS NULL', [updatedAt])
            }
            return { tokenHash, version, updatedAt, revokeClientKeys: shouldRevokeClientKeys, revokeInvites: shouldRevokeInvites }
        })
        // Publish only after commit; never include the plaintext in an event.
        this.emit('server-access-changed', result)
        return { ...result, token }
    }
    ensureServerAccessKey() {
        return this._op(async () => {
            const row = await this._get('SELECT token_hash, version, updated_at FROM mobile_server_access WHERE id = 1')
            if (!row) return this._replaceServerAccessKey({ revokeClientKeys: false, revokeInvites: false })
            if (!/^[a-f0-9]{64}$/.test(row.token_hash) || !Number.isSafeInteger(row.version) || row.version < 1) throw new Error('Invalid mobile server access key record')
            return { tokenHash: row.token_hash, version: row.version, updatedAt: row.updated_at }
        })
    }
    rotateServerAccessKey(options = {}) { return this._op(() => this._replaceServerAccessKey(options)) }
    reserveChatQuota(sessionId, tokenVersion, expectedQq, { accountLimit, serverLimit }) {
        return this._op(() => this._transaction(async () => {
            const session = await this._requireSession(sessionId, tokenVersion)
            if (session.account.qqUserId !== expectedQq) fail('account_changed', '绑定状态已变化，请重新发送')
            if (![accountLimit, serverLimit].every(value => Number.isSafeInteger(value) && value > 0)) throw new TypeError('Invalid chat quota')
            const day = new Date(this.clock()).toISOString().slice(0, 10), owner = `account:${session.account.id}`
            const account = await this._get('SELECT attempts FROM mobile_chat_usage WHERE day = ? AND owner = ?', [day, owner])
            const server = await this._get("SELECT attempts FROM mobile_chat_usage WHERE day = ? AND owner = 'server'", [day])
            if ((account?.attempts || 0) >= accountLimit) fail('account_daily_limit', '今日对话次数已达上限')
            if ((server?.attempts || 0) >= serverLimit) fail('server_daily_limit', '服务器今日对话次数已达上限')
            for (const id of [owner, 'server']) {
                await this._run(`INSERT INTO mobile_chat_usage (day, owner, attempts) VALUES (?, ?, 1)
                    ON CONFLICT(day, owner) DO UPDATE SET attempts = attempts + 1`, [day, id])
            }
            // Counts only, never message text. Retain one week of quota accounting.
            const oldest = new Date(this.clock() - 7 * 86400000).toISOString().slice(0, 10)
            await this._run('DELETE FROM mobile_chat_usage WHERE day < ?', [oldest])
        }))
    }
    getSession(sessionId) { return this._op(() => this._session(sessionId)) }
    // Serialize authorization with binding/revocation through completion of a short memory commit.
    // Callbacks must not call another public account-store method (that would acquire this queue twice).
    withSession(sessionId, tokenVersion, expectedQq, callback) {
        return this._op(async () => {
            const session = await this._session(sessionId)
            if (!session || session.tokenVersion !== tokenVersion) fail('session_expired', '会话已失效，请重新登录')
            if (session.account.qqUserId !== expectedQq) fail('account_changed', '绑定状态已变化，请重新发送')
            return callback(session)
        })
    }
    logout(sessionId, tokenVersion) {
        return this._op(async () => {
            await this._requireSession(sessionId, tokenVersion)
            return (await this._run('UPDATE mobile_account_sessions SET revoked_at = ? WHERE session_id = ? AND revoked_at IS NULL', [this.clock(), sessionId])).changes > 0
        })
    }
    listSessions(sessionId, tokenVersion) {
        return this._op(async () => {
            const session = await this._requireSession(sessionId, tokenVersion)
            return (await this._all(`SELECT session_id, session_kind, device_name, created_at, expires_at FROM mobile_account_sessions
                WHERE account_id = ? AND revoked_at IS NULL AND (expires_at = 0 OR expires_at > ?) ORDER BY created_at DESC, rowid DESC`, [session.account.id, this.clock()]))
                .map(row => ({
                    sessionId: row.session_id,
                    sessionKind: row.session_kind || SESSION_KIND_DEVICE,
                    deviceName: row.device_name,
                    createdAt: row.created_at,
                    expiresAt: row.expires_at,
                    neverExpires: row.expires_at === 0,
                    current: row.session_id === sessionId
                }))
        })
    }
    revokeSession(sessionId, targetId, tokenVersion) {
        return this._op(async () => {
            const session = await this._requireSession(sessionId, tokenVersion)
            return (await this._run(`UPDATE mobile_account_sessions SET revoked_at = ?
                WHERE session_id = ? AND account_id = ? AND revoked_at IS NULL`, [this.clock(), targetId, session.account.id])).changes > 0
        })
    }
    revokeAllBackupSessions(sessionId, tokenVersion) {
        return this._op(() => this._transaction(async () => {
            const session = await this._requireSession(sessionId, tokenVersion)
            const now = this.clock()
            const rows = await this._all(
                `SELECT session_id FROM mobile_account_sessions
                 WHERE account_id = ? AND session_kind = ? AND revoked_at IS NULL AND (expires_at = 0 OR expires_at > ?)`,
                [session.account.id, SESSION_KIND_BACKUP, now]
            )
            if (rows.length === 0) return { revokedCount: 0, sessionIds: [] }
            await this._run(
                `UPDATE mobile_account_sessions SET revoked_at = ?
                 WHERE account_id = ? AND session_kind = ? AND revoked_at IS NULL`,
                [now, session.account.id, SESSION_KIND_BACKUP]
            )
            return { revokedCount: rows.length, sessionIds: rows.map(r => r.session_id) }
        }))
    }
    issueBackupSession(sessionId, tokenVersion, deviceName = '', { ttlDays, neverExpires } = {}) {
        return this._op(() => this._transaction(async () => {
            const session = await this._requireSession(sessionId, tokenVersion)
            if (neverExpires !== undefined && typeof neverExpires !== 'boolean') {
                fail('invalid_backup_ttl', '备份令牌有效期参数无效')
            }
            const isNeverExpires = neverExpires === true
            let ttlMs = BACKUP_SESSION_TTL_MS
            if (isNeverExpires) {
                if (ttlDays !== undefined && ttlDays !== null) {
                    fail('invalid_backup_ttl', '长期有效与指定天数不能同时设置')
                }
                ttlMs = 0
            } else if (ttlDays !== undefined && ttlDays !== null) {
                if (!Number.isInteger(ttlDays) || ttlDays < MIN_BACKUP_SESSION_TTL_DAYS || ttlDays > MAX_BACKUP_SESSION_TTL_DAYS) {
                    fail('invalid_backup_ttl', `备份令牌有效期须为 ${MIN_BACKUP_SESSION_TTL_DAYS}–${MAX_BACKUP_SESSION_TTL_DAYS} 天或选择长期有效`)
                }
                ttlMs = ttlDays * DAY_MS
            }
            const label = deviceOf(deviceName) || 'AN0 配置备份'
            return {
                account: session.account,
                ...await this._issueSession(session.account.id, label, {
                    ttlMs,
                    sessionKind: SESSION_KIND_BACKUP,
                    neverExpires: isNeverExpires
                })
            }
        }))
    }
    changePassword(sessionId, currentPassword, newPassword, tokenVersion) {
        return this._op(() => this._transaction(async () => {
            const session = await this._requireSession(sessionId, tokenVersion)
            passwordOf(newPassword)
            const row = await this._get('SELECT * FROM mobile_accounts WHERE account_id = ?', [session.account.id])
            if (!await this._passwordMatches(row, currentPassword)) fail('invalid_current_password', '当前密码错误')
            if (currentPassword === newPassword) fail('password_unchanged', '新密码不能与当前密码相同')
            const prevSession = await this._get('SELECT device_name FROM mobile_account_sessions WHERE session_id = ?', [sessionId])
            const salt = randomBytes(16), digest = await this._digest(newPassword, salt)
            const now = this.clock()
            await this._run("UPDATE mobile_accounts SET password_salt = ?, password_hash = ?, password_kdf = 'scrypt-v2' WHERE account_id = ?", [salt.toString('hex'), digest.toString('hex'), session.account.id])
            await this._run('UPDATE mobile_account_sessions SET revoked_at = ? WHERE account_id = ? AND revoked_at IS NULL', [now, session.account.id])
            return { account: session.account, ...await this._issueSession(session.account.id, prevSession?.device_name || '') }
        }))
    }
    renameUsername(sessionId, newUsername, tokenVersion) {
        return this._op(() => this._transaction(async () => {
            const session = await this._requireSession(sessionId, tokenVersion)
            const normalized = usernameOf(newUsername)
            const previousUsername = session.account.username
            if (normalized === previousUsername) fail('username_unchanged', '新用户名与当前用户名相同')
            try {
                await this._run('UPDATE mobile_accounts SET username = ? WHERE account_id = ?', [normalized, session.account.id])
            } catch (error) {
                if (error.code === 'SQLITE_CONSTRAINT') fail('username_taken', '用户名已被使用')
                throw error
            }
            await this._run('DELETE FROM mobile_qq_bind_challenges WHERE account_id = ?', [session.account.id])
            return {
                account: { ...session.account, username: normalized },
                previousUsername
            }
        }))
    }
    createPasswordResetToken(username) {
        return this._op(() => this._transaction(async () => {
            const normalizedUsername = usernameOf(username), now = this.clock()
            const account = await this._get('SELECT account_id, username, disabled_at FROM mobile_accounts WHERE username = ?', [normalizedUsername])
            if (!account || account.disabled_at !== null) fail('account_not_found', '移动端账户不存在或已停用')
            await this._run('DELETE FROM mobile_password_reset_tokens WHERE account_id = ? OR expires_at <= ? OR used_at IS NOT NULL', [account.account_id, now])
            const token = randomBytes(32).toString('base64url'), expiresAt = now + PASSWORD_RESET_TTL_MS
            await this._run('INSERT INTO mobile_password_reset_tokens (token_hash, account_id, created_at, expires_at) VALUES (?, ?, ?, ?)', [hashToken(token), account.account_id, now, expiresAt])
            return { token, username: account.username, expiresAt }
        }))
    }
    resetPassword(username, token, newPassword, { requiredAccountId = null } = {}) {
        return this._op(() => this._transaction(async () => {
            const normalizedUsername = usernameOf(username)
            passwordOf(newPassword)
            if (!validToken(token)) fail('invalid_recovery_code', '恢复码无效、已过期或已使用')
            const now = this.clock()
            const account = await this._get(`SELECT a.account_id, a.username, a.disabled_at, t.token_hash
                FROM mobile_accounts a JOIN mobile_password_reset_tokens t ON t.account_id = a.account_id
                WHERE a.username = ? AND t.token_hash = ? AND t.used_at IS NULL AND t.expires_at > ?`,
            [normalizedUsername, hashToken(token), now])
            if (!account || account.disabled_at !== null) fail('invalid_recovery_code', '恢复码无效、已过期或已使用')
            if (requiredAccountId && account.account_id !== requiredAccountId) fail('invalid_recovery_code', '恢复码无效、已过期或已使用')
            const salt = randomBytes(16), digest = await this._digest(newPassword, salt)
            await this._run(`UPDATE mobile_accounts SET password_salt = ?, password_hash = ?, password_kdf = 'scrypt-v2'
                WHERE account_id = ?`, [salt.toString('hex'), digest.toString('hex'), account.account_id])
            await this._run('UPDATE mobile_password_reset_tokens SET used_at = ? WHERE token_hash = ?', [now, account.token_hash])
            await this._run('DELETE FROM mobile_password_reset_tokens WHERE account_id = ? AND token_hash != ?', [account.account_id, account.token_hash])
            await this._run('UPDATE mobile_account_sessions SET revoked_at = ? WHERE account_id = ? AND revoked_at IS NULL', [now, account.account_id])
            return { id: account.account_id, username: account.username }
        }))
    }
    createPairingToken(qqUserId) {
        return this._op(() => this._transaction(async () => {
            const qq = qqOf(qqUserId), now = this.clock(), token = randomBytes(32).toString('base64url')
            if (await this._get('SELECT account_id FROM mobile_qq_links WHERE qq_user_id = ?', [qq])) fail('qq_already_bound', '该 QQ 已绑定账号，请先解除旧绑定')
            // Issuing a replacement invalidates every previous code for this QQ.
            await this._run('DELETE FROM mobile_qq_pairing_tokens WHERE qq_user_id = ? OR expires_at <= ? OR used_at IS NOT NULL', [qq, now])
            await this._run('INSERT INTO mobile_qq_pairing_tokens (token_hash, qq_user_id, created_at, expires_at) VALUES (?, ?, ?, ?)', [hashToken(token), qq, now, now + PAIRING_TTL_MS])
            return { token, qqUserId: qq, expiresAt: now + PAIRING_TTL_MS }
        }))
    }
    bindQq(sessionId, token, qqUserId, tokenVersion) {
        return this._op(() => this._transaction(async () => {
            const session = await this._requireSession(sessionId, tokenVersion)
            if (session.account.qqUserId) fail('already_bound', '当前账号已有 QQ 绑定')
            const pairing = validToken(token) && await this._get(`SELECT qq_user_id FROM mobile_qq_pairing_tokens
                WHERE token_hash = ? AND used_at IS NULL AND expires_at > ?`, [hashToken(token), this.clock()])
            if (!pairing || qqOf(qqUserId) !== pairing.qq_user_id) fail('invalid_pairing_token', '绑定码无效、已过期或不属于该 QQ')
            if (await this._get('SELECT account_id FROM mobile_qq_links WHERE qq_user_id = ?', [pairing.qq_user_id])) fail('qq_already_bound', '该 QQ 已绑定账号')
            await this._run('INSERT INTO mobile_qq_links (account_id, qq_user_id, created_at) VALUES (?, ?, ?)', [session.account.id, pairing.qq_user_id, this.clock()])
            await this._run('UPDATE mobile_qq_pairing_tokens SET used_at = ? WHERE token_hash = ?', [this.clock(), hashToken(token)])
            await this._run('DELETE FROM mobile_qq_bind_challenges WHERE account_id = ? OR qq_user_id = ?', [session.account.id, pairing.qq_user_id])
            return { ...session.account, qqUserId: pairing.qq_user_id }
        }))
    }
    getAccountForQq(qqUserId) {
        return this._op(async () => publicAccount(await this._get(`SELECT a.account_id, a.username, l.qq_user_id FROM mobile_qq_links l
            JOIN mobile_accounts a ON a.account_id = l.account_id WHERE l.qq_user_id = ?`, [qqOf(qqUserId)])))
    }
    createQqBindChallenge(sessionId, qqUserId, tokenVersion) {
        return this._op(() => this._transaction(async () => {
            const session = await this._requireSession(sessionId, tokenVersion)
            if (session.account.qqUserId) fail('already_bound', '当前账号已有 QQ 绑定')
            const qq = qqOf(qqUserId), now = this.clock()
            if (await this._get('SELECT account_id FROM mobile_qq_links WHERE qq_user_id = ?', [qq])) {
                fail('qq_already_bound', '该 QQ 已绑定其他账号，请先解除旧绑定')
            }
            await this._run('DELETE FROM mobile_qq_bind_challenges WHERE account_id = ? OR expires_at <= ? OR used_at IS NOT NULL', [session.account.id, now])
            let code = '', codeHash = ''
            for (let attempt = 0; attempt < 5; attempt++) {
                code = generateQqBindChallengeCode()
                codeHash = digestMobileSecret(code)
                if (!await this._get('SELECT account_id FROM mobile_qq_bind_challenges WHERE code_hash = ?', [codeHash])) break
            }
            const expiresAt = now + PAIRING_TTL_MS
            await this._run(`INSERT INTO mobile_qq_bind_challenges
                (account_id, qq_user_id, code_hash, created_at, expires_at) VALUES (?, ?, ?, ?, ?)`,
            [session.account.id, qq, codeHash, now, expiresAt])
            return {
                accountId: session.account.id,
                username: session.account.username,
                qqUserId: qq,
                code,
                command: `#an0绑定 ${session.account.username} ${code}`,
                expiresAt,
                ttlSeconds: Math.round(PAIRING_TTL_MS / 1000)
            }
        }))
    }
    confirmQqBindChallenge({ senderQq, username, code } = {}) {
        return this._op(() => this._transaction(async () => {
            const qq = qqOf(senderQq)
            const normalizedUsername = usernameOf(username)
            const normalizedCode = normalizeQqBindChallengeCode(code)
            if (!normalizedCode) fail('invalid_bind_challenge', '绑定验证码无效、已过期或已使用')
            const now = this.clock()
            const row = await this._get(`SELECT c.account_id, c.qq_user_id, a.username, a.disabled_at
                FROM mobile_qq_bind_challenges c
                JOIN mobile_accounts a ON a.account_id = c.account_id
                WHERE c.code_hash = ? AND c.used_at IS NULL AND c.expires_at > ?`,
            [digestMobileSecret(normalizedCode), now])
            if (!row || row.disabled_at !== null || row.qq_user_id !== qq || row.username !== normalizedUsername) {
                fail('invalid_bind_challenge', '验证未通过：请确认使用申请时填写的本人 QQ 发送最新验证指令（5 分钟内有效）')
            }
            if (await this._get('SELECT qq_user_id FROM mobile_qq_links WHERE account_id = ?', [row.account_id])) {
                fail('already_bound', '该移动账号已绑定其他 QQ')
            }
            if (await this._get('SELECT account_id FROM mobile_qq_links WHERE qq_user_id = ?', [qq])) {
                fail('qq_already_bound', '该 QQ 已绑定其他移动账号')
            }
            await this._run('INSERT INTO mobile_qq_links (account_id, qq_user_id, created_at) VALUES (?, ?, ?)', [row.account_id, qq, now])
            await this._run('DELETE FROM mobile_qq_bind_challenges WHERE account_id = ? OR qq_user_id = ?', [row.account_id, qq])
            await this._run('DELETE FROM mobile_qq_pairing_tokens WHERE qq_user_id = ?', [qq])
            return { id: row.account_id, username: row.username, qqUserId: qq }
        }))
    }
    unbindQqByAdmin(qqUserId) {
        return this._op(() => this._transaction(async () => {
            const qq = qqOf(qqUserId), row = await this._get('SELECT account_id FROM mobile_qq_links WHERE qq_user_id = ?', [qq])
            await this._run('DELETE FROM mobile_qq_pairing_tokens WHERE qq_user_id = ?', [qq])
            await this._run('DELETE FROM mobile_qq_bind_challenges WHERE qq_user_id = ?', [qq])
            if (!row) return false
            await this._run('DELETE FROM mobile_qq_links WHERE qq_user_id = ?', [qq])
            await this._run('UPDATE mobile_account_sessions SET revoked_at = ? WHERE account_id = ?', [this.clock(), row.account_id])
            return true
        }))
    }
    listAccountsForAdmin(limit = 200) {
        const safeLimit = Number.isInteger(limit) ? Math.max(1, Math.min(limit, 500)) : 200
        return this._op(async () => {
            const rows = await this._all(`SELECT a.account_id, a.username, a.created_at,
                    COALESCE(a.last_seen_at, (SELECT MAX(s.created_at) FROM mobile_account_sessions s WHERE s.account_id = a.account_id)) AS last_seen_at,
                    a.last_client_version,
                    l.qq_user_id, l.created_at AS bound_at
                FROM mobile_accounts a
                LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
                WHERE a.disabled_at IS NULL
                ORDER BY a.created_at DESC
                LIMIT ?`, [safeLimit])
            return rows.map(row => ({
                id: row.account_id,
                username: row.username,
                qqUserId: row.qq_user_id || '',
                createdAt: row.created_at,
                lastSeenAt: row.last_seen_at || null,
                lastClientVersion: row.last_client_version || '',
                boundAt: row.bound_at || null
            }))
        })
    }
    renameAccountByAdmin({ accountId, newUsername } = {}) {
        return this._op(() => this._transaction(async () => {
            const id = String(accountId ?? '').trim().toLowerCase()
            if (!/^[0-9a-f-]{36}$/i.test(id)) fail('account_not_found', '目标用户不存在')
            const normalized = usernameOf(newUsername)
            const row = await this._get(`SELECT a.account_id, a.username, a.created_at,
                    COALESCE(a.last_seen_at, (SELECT MAX(s.created_at) FROM mobile_account_sessions s WHERE s.account_id = a.account_id)) AS last_seen_at,
                    a.last_client_version,
                    l.qq_user_id, l.created_at AS bound_at
                FROM mobile_accounts a
                LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
                WHERE a.account_id = ? AND a.disabled_at IS NULL`, [id])
            if (!row) fail('account_not_found', '目标移动账号不存在或已停用')
            if (row.username === normalized) fail('username_unchanged', '新用户名与当前用户名相同')
            try {
                await this._run('UPDATE mobile_accounts SET username = ? WHERE account_id = ?', [normalized, id])
            } catch (error) {
                if (error.code === 'SQLITE_CONSTRAINT') fail('username_taken', '用户名已被使用')
                throw error
            }
            await this._run('DELETE FROM mobile_qq_bind_challenges WHERE account_id = ?', [id])
            return {
                id: row.account_id,
                username: normalized,
                previousUsername: row.username,
                qqUserId: row.qq_user_id || '',
                createdAt: row.created_at,
                lastSeenAt: row.last_seen_at || null,
                lastClientVersion: row.last_client_version || '',
                boundAt: row.bound_at || null
            }
        }))
    }
    deleteAccountByAdmin({ accountId } = {}) {
        return this._op(() => this._transaction(async () => {
            const id = String(accountId ?? '').trim().toLowerCase()
            if (!/^[0-9a-f-]{36}$/i.test(id)) fail('account_not_found', '目标用户不存在')
            const row = await this._get(`SELECT a.account_id, a.username, l.qq_user_id
                FROM mobile_accounts a
                LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id
                WHERE a.account_id = ?`, [id])
            if (!row) fail('account_not_found', '目标用户不存在')
            await this._run('DELETE FROM mobile_accounts WHERE account_id = ?', [id])
            return {
                id: row.account_id,
                username: row.username,
                qqUserId: row.qq_user_id || ''
            }
        }))
    }
    bindAccountQqByAdmin({ accountId, qqUserId } = {}) {
        return this._op(() => this._transaction(async () => {
            const id = String(accountId ?? '').trim().toLowerCase()
            if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(id)) {
                fail('invalid_account_id', '目标账号 ID 格式无效')
            }
            const qq = qqOf(typeof qqUserId === 'string' ? qqUserId.trim() : qqUserId)
            const now = this.clock()
            const account = await this._get(
                'SELECT account_id, username FROM mobile_accounts WHERE account_id = ? AND disabled_at IS NULL',
                [id]
            )
            if (!account) fail('account_not_found', '目标移动账号不存在或已停用')
            const occupied = await this._get(`SELECT l.account_id, a.username
                FROM mobile_qq_links l
                JOIN mobile_accounts a ON a.account_id = l.account_id
                WHERE l.qq_user_id = ?`, [qq])
            if (occupied && occupied.account_id !== id) {
                fail('qq_already_bound', `该 QQ 号已绑定账号 ${occupied.username}，请先解除原账号绑定`)
            }
            const current = await this._get('SELECT qq_user_id FROM mobile_qq_links WHERE account_id = ?', [id])
            const previousQqUserId = current?.qq_user_id || ''
            if (previousQqUserId !== qq) {
                await this._run('DELETE FROM mobile_qq_links WHERE account_id = ?', [id])
                await this._run('INSERT INTO mobile_qq_links (account_id, qq_user_id, created_at) VALUES (?, ?, ?)', [id, qq, now])
            }
            await this._run('DELETE FROM mobile_qq_pairing_tokens WHERE qq_user_id = ?', [qq])
            if (previousQqUserId && previousQqUserId !== qq) {
                await this._run('DELETE FROM mobile_qq_pairing_tokens WHERE qq_user_id = ?', [previousQqUserId])
            }
            await this._run('DELETE FROM mobile_qq_bind_challenges WHERE account_id = ? OR qq_user_id = ?', [id, qq])
            return {
                id: account.account_id,
                username: account.username,
                qqUserId: qq,
                previousQqUserId,
                changed: previousQqUserId !== qq
            }
        }))
    }
    unbindAccountQqByAdmin({ accountId } = {}) {
        return this._op(() => this._transaction(async () => {
            const id = String(accountId ?? '').trim().toLowerCase()
            if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(id)) {
                fail('invalid_account_id', '目标账号 ID 格式无效')
            }
            const account = await this._get(
                'SELECT account_id, username FROM mobile_accounts WHERE account_id = ? AND disabled_at IS NULL',
                [id]
            )
            if (!account) fail('account_not_found', '目标移动账号不存在或已停用')
            const current = await this._get('SELECT qq_user_id FROM mobile_qq_links WHERE account_id = ?', [id])
            const previousQqUserId = current?.qq_user_id || ''
            await this._run('DELETE FROM mobile_qq_links WHERE account_id = ?', [id])
            await this._run('DELETE FROM mobile_qq_bind_challenges WHERE account_id = ?', [id])
            if (previousQqUserId) {
                await this._run('DELETE FROM mobile_qq_pairing_tokens WHERE qq_user_id = ?', [previousQqUserId])
                await this._run('DELETE FROM mobile_qq_bind_challenges WHERE qq_user_id = ?', [previousQqUserId])
            }
            return {
                id: account.account_id,
                username: account.username,
                qqUserId: '',
                previousQqUserId,
                changed: Boolean(previousQqUserId)
            }
        }))
    }
    async _getVerifiedIdentityMapForQQ(qqUserId) {
        const qq = qqOf(qqUserId)
        const mobileAccount = await this._get(`SELECT a.account_id FROM mobile_qq_links l
            JOIN mobile_accounts a ON a.account_id = l.account_id WHERE l.qq_user_id = ?`, [qq])
        const officialIdentities = await this._all(`SELECT bot_id, open_id FROM qq_official_identity_links
            WHERE qq_user_id = ? ORDER BY bot_id, open_id`, [qq])
        const identities = [
            { platform: 'qq', user_id: qq },
            ...officialIdentities.map(identity => ({
                platform: 'qq_official_bot', bot_id: identity.bot_id, open_id: identity.open_id
            })),
            ...(mobileAccount ? [{ platform: 'mobile_client', account_id: mobileAccount.account_id }] : [])
        ]
        return { canonical_user_id: `qq:${qq}`, verified_identities: identities }
    }
    getVerifiedIdentityMapForQQ(qqUserId) {
        return this._op(() => this._getVerifiedIdentityMapForQQ(qqUserId))
    }
    getVerifiedIdentityMapForOfficialOpenId(botId, openId) {
        const bot = String(botId ?? '').trim(), id = String(openId ?? '').trim()
        if (!/^[A-Za-z0-9_-]{1,128}$/.test(bot) || !isSupportedPlatformId(id) || /^\d{5,15}$/.test(id)) return Promise.resolve(null)
        return this._op(async () => {
            const row = await this._get('SELECT qq_user_id FROM qq_official_identity_links WHERE bot_id = ? AND open_id = ?', [bot, id])
            return row ? this._getVerifiedIdentityMapForQQ(row.qq_user_id) : null
        })
    }
    getVerifiedIdentityMapForMobileAccount(accountId) {
        const id = String(accountId ?? '').trim().toLowerCase()
        if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(id)) return Promise.resolve(null)
        return this._op(async () => {
            const row = await this._get(`SELECT l.qq_user_id FROM mobile_accounts a
                LEFT JOIN mobile_qq_links l ON l.account_id = a.account_id WHERE a.account_id = ?`, [id])
            if (!row) return null
            if (row.qq_user_id) return this._getVerifiedIdentityMapForQQ(row.qq_user_id)
            return {
                canonical_user_id: `mobile_${id}`,
                verified_identities: [{ platform: 'mobile_client', account_id: id }]
            }
        })
    }
    createQQOfficialIdentityToken(qqUserId) {
        return this._op(() => this._transaction(async () => {
            const qq = qqOf(qqUserId), now = this.clock()
            const token = randomBytes(24).toString('base64url')
            await this._run('DELETE FROM qq_official_identity_tokens WHERE qq_user_id = ? OR expires_at <= ? OR used_at IS NOT NULL', [qq, now])
            await this._run(`INSERT INTO qq_official_identity_tokens (token_hash, qq_user_id, created_at, expires_at)
                VALUES (?, ?, ?, ?)`, [hashToken(token), qq, now, now + OFFICIAL_BOT_PAIRING_TTL_MS])
            return { token, qqUserId: qq, expiresAt: now + OFFICIAL_BOT_PAIRING_TTL_MS }
        }))
    }
    createQQOfficialIdentityRequest(botId, openId, qqUserId) {
        return this._op(() => this._transaction(async () => {
            const botIdValue = String(botId ?? '').trim(), openIdValue = String(openId ?? '').trim()
            const qq = qqOf(qqUserId), now = this.clock()
            if (!/^[A-Za-z0-9_-]{1,128}$/.test(botIdValue)) fail('invalid_bot_id', '官方机器人标识无效')
            if (!isSupportedPlatformId(openIdValue) || /^\d{5,15}$/.test(openIdValue)) {
                fail('invalid_openid', '官方机器人用户 ID 格式无效')
            }
            await this._expireQQOfficialIdentityRequests(now)
            if (await this._get('SELECT 1 FROM qq_official_identity_links WHERE bot_id = ? AND (open_id = ? OR qq_user_id = ?)', [botIdValue, openIdValue, qq])) {
                fail('identity_already_linked', '当前官方机器人身份或该 QQ 已经绑定，请联系管理员处理')
            }
            const pending = await this._get(`SELECT request_id, open_id, qq_user_id, expires_at FROM qq_official_identity_requests
                WHERE bot_id = ? AND (open_id = ? OR qq_user_id = ?)`, [botIdValue, openIdValue, qq])
            if (pending) {
                if (pending.open_id === openIdValue && pending.qq_user_id === qq) {
                    return { requestId: pending.request_id, qqUserId: qq, expiresAt: pending.expires_at, existing: true }
                }
                fail('identity_request_pending', '该官方机器人身份或 QQ 号已有待审核申请，请等待管理员处理或联系管理员')
            }
            const pendingCount = await this._get('SELECT COUNT(*) AS count FROM qq_official_identity_requests')
            if ((pendingCount?.count || 0) >= MAX_PENDING_OFFICIAL_IDENTITY_REQUESTS) {
                fail('identity_request_capacity', '待审核申请数量已达上限，请稍后再试或联系管理员')
            }
            const expiresAt = now + OFFICIAL_IDENTITY_REQUEST_TTL_MS
            let requestId
            for (let attempt = 0; attempt < 3; attempt++) {
                requestId = randomBytes(6).toString('hex')
                if (!await this._get('SELECT 1 FROM qq_official_identity_requests WHERE request_id = ?', [requestId])) break
                requestId = ''
            }
            if (!requestId) throw new Error('Unable to allocate official identity request ID')
            await this._run(`INSERT INTO qq_official_identity_requests
                (request_id, bot_id, open_id, qq_user_id, created_at, expires_at)
                VALUES (?, ?, ?, ?, ?, ?)`, [requestId, botIdValue, openIdValue, qq, now, expiresAt])
            return { requestId, qqUserId: qq, expiresAt, existing: false }
        }))
    }
    listPendingQQOfficialIdentityRequests(limit = 10, offset = 0) {
        return this._op(() => this._transaction(async () => {
            const now = this.clock()
            await this._expireQQOfficialIdentityRequests(now)
            const safeLimit = Number.isInteger(limit) ? Math.max(1, Math.min(limit, 50)) : 10
            const safeOffset = Number.isInteger(offset) ? Math.max(0, Math.min(offset, 10_000)) : 0
            const rows = await this._all(`SELECT request_id, bot_id, open_id, qq_user_id, created_at, expires_at
                FROM qq_official_identity_requests WHERE expires_at > ?
                ORDER BY created_at ASC, rowid ASC LIMIT ? OFFSET ?`, [now, safeLimit + 1, safeOffset])
            return { requests: rows.slice(0, safeLimit), hasMore: rows.length > safeLimit }
        }))
    }
    approveQQOfficialIdentityRequest(requestId, expectedQqUserId) {
        return this._op(() => this._transaction(async () => {
            const id = String(requestId ?? '').trim().toLowerCase(), expectedQq = qqOf(expectedQqUserId)
            const now = this.clock()
            if (!/^[a-f0-9]{12}$/.test(id)) fail('invalid_request_id', '申请编号格式无效')
            const request = await this._get('SELECT * FROM qq_official_identity_requests WHERE request_id = ?', [id])
            if (!request) fail('request_not_pending', '申请不存在、已过期或已处理')
            if (request.expires_at <= now) {
                await this._run('DELETE FROM qq_official_identity_requests WHERE request_id = ?', [id])
                return { expired: true }
            }
            if (request.qq_user_id !== expectedQq) fail('request_qq_mismatch', '申请编号对应的 QQ 号与确认的 QQ 号不一致，未执行绑定')
            if (await this._get('SELECT 1 FROM qq_official_identity_links WHERE bot_id = ? AND (open_id = ? OR qq_user_id = ?)',
                [request.bot_id, request.open_id, request.qq_user_id])) {
                fail('identity_already_linked', '该官方机器人身份或 QQ 已绑定其他身份，未执行绑定')
            }
            await this._run(`INSERT INTO qq_official_identity_links (bot_id, open_id, qq_user_id, created_at)
                VALUES (?, ?, ?, ?)`, [request.bot_id, request.open_id, request.qq_user_id, now])
            const result = await this._run(`DELETE FROM qq_official_identity_requests
                WHERE request_id = ? AND expires_at > ?`, [id, now])
            if (result.changes !== 1) fail('request_not_pending', '申请状态已变化，请刷新列表后重试')
            return { requestId: id, botId: request.bot_id, openId: request.open_id, qqUserId: request.qq_user_id }
        }))
    }
    rejectQQOfficialIdentityRequest(requestId) {
        return this._op(() => this._transaction(async () => {
            const id = String(requestId ?? '').trim().toLowerCase()
            const now = this.clock()
            if (!/^[a-f0-9]{12}$/.test(id)) fail('invalid_request_id', '申请编号格式无效')
            const result = await this._run('DELETE FROM qq_official_identity_requests WHERE request_id = ? AND expires_at > ?', [id, now])
            if (result.changes !== 1) {
                const expired = await this._run('DELETE FROM qq_official_identity_requests WHERE request_id = ? AND expires_at <= ?', [id, now])
                if (expired.changes === 1) return { expired: true }
                fail('request_not_pending', '申请不存在、已过期或已处理')
            }
            return true
        }))
    }
    bindQQOfficialOpenId(botId, openId, token) {
        return this._op(() => this._transaction(async () => {
            const botIdValue = String(botId ?? '').trim(), openIdValue = String(openId ?? '').trim()
            if (!/^[A-Za-z0-9_-]{1,128}$/.test(botIdValue)) fail('invalid_bot_id', '官方机器人标识无效')
            if (!isSupportedPlatformId(openIdValue) || /^\d{5,15}$/.test(openIdValue)) {
                fail('invalid_openid', '官方机器人用户 ID 格式无效')
            }
            const pairing = typeof token === 'string' && /^[A-Za-z0-9_-]{32}$/.test(token)
                ? await this._get(`SELECT qq_user_id FROM qq_official_identity_tokens
                    WHERE token_hash = ? AND used_at IS NULL AND expires_at > ?`, [hashToken(token), this.clock()])
                : null
            if (!pairing) fail('invalid_pairing_token', '绑定码无效、已过期或已使用')
            if (await this._get('SELECT qq_user_id FROM qq_official_identity_links WHERE bot_id = ? AND open_id = ?', [botIdValue, openIdValue])) {
                fail('openid_already_linked', '当前官方机器人身份已绑定 QQ')
            }
            if (await this._get('SELECT open_id FROM qq_official_identity_links WHERE bot_id = ? AND qq_user_id = ?', [botIdValue, pairing.qq_user_id])) {
                fail('qq_already_linked', '该 QQ 已绑定当前官方机器人')
            }
            await this._run('INSERT INTO qq_official_identity_links (bot_id, open_id, qq_user_id, created_at) VALUES (?, ?, ?, ?)',
                [botIdValue, openIdValue, pairing.qq_user_id, this.clock()])
            await this._run('UPDATE qq_official_identity_tokens SET used_at = ? WHERE token_hash = ?',
                [this.clock(), hashToken(token)])
            return { qqUserId: pairing.qq_user_id }
        }))
    }
    getQQForOfficialOpenId(botId, openId) {
        return this._op(async () => {
            const botIdValue = String(botId ?? '').trim(), openIdValue = String(openId ?? '').trim()
            if (!/^[A-Za-z0-9_-]{1,128}$/.test(botIdValue) || !isSupportedPlatformId(openIdValue) || /^\d{5,15}$/.test(openIdValue)) return ''
            const row = await this._get('SELECT qq_user_id FROM qq_official_identity_links WHERE bot_id = ? AND open_id = ?', [botIdValue, openIdValue])
            return row?.qq_user_id || ''
        })
    }
    unbindQQOfficialOpenId(botId, openId) {
        return this._op(() => this._transaction(async () => {
            const botIdValue = String(botId ?? '').trim(), openIdValue = String(openId ?? '').trim()
            if (!/^[A-Za-z0-9_-]{1,128}$/.test(botIdValue) || !isSupportedPlatformId(openIdValue) || /^\d{5,15}$/.test(openIdValue)) return false
            const result = await this._run('DELETE FROM qq_official_identity_links WHERE bot_id = ? AND open_id = ?', [botIdValue, openIdValue])
            return result.changes > 0
        }))
    }
    unbindQQOfficialIdentityByQq(qqUserId) {
        return this._op(() => this._transaction(async () => {
            const qq = qqOf(qqUserId)
            await this._run('DELETE FROM qq_official_identity_tokens WHERE qq_user_id = ?', [qq])
            const result = await this._run('DELETE FROM qq_official_identity_links WHERE qq_user_id = ?', [qq])
            return result.changes > 0
        }))
    }
    createRegistrationInvite({ createdBy, note = '', maxUses = 1, ttlMs = DEFAULT_INVITE_TTL_MS, boundQqUserId = '' } = {}) {
        return this._op(() => this._transaction(async () => {
            if (typeof createdBy !== 'string' || !createdBy.trim()) fail('forbidden', '缺少管理员账户信息')
            const normalizedMaxUses = Number(maxUses)
            if (!Number.isInteger(normalizedMaxUses) || normalizedMaxUses < 1 || normalizedMaxUses > MAX_INVITE_USES) {
                fail('invalid_field_value', `可用次数须为 1-${MAX_INVITE_USES} 之间的整数`)
            }
            const boundQq = typeof boundQqUserId === 'string' && boundQqUserId.trim() ? qqOf(boundQqUserId.trim()) : ''
            if (boundQq && normalizedMaxUses !== 1) {
                fail('invalid_field_value', '预绑定 QQ 的邀请码仅限单次使用（1 次）')
            }
            const normalizedTtlMs = Number(ttlMs)
            if (!Number.isFinite(normalizedTtlMs) || normalizedTtlMs < MIN_INVITE_TTL_MS || normalizedTtlMs > MAX_INVITE_TTL_MS) {
                fail('invalid_field_value', '邀请码与临时接入码窗口期须在 1 分钟至 7 天之间')
            }
            if (boundQq && await this._get('SELECT account_id FROM mobile_qq_links WHERE qq_user_id = ?', [boundQq])) {
                fail('qq_already_bound', '该 QQ 已绑定其他移动账号，请先解除旧绑定')
            }
            const now = this.clock()
            const retentionCutoff = now - 7 * 86400000
            await this._run('DELETE FROM mobile_registration_invites WHERE (expires_at <= ? OR (revoked_at IS NOT NULL AND revoked_at <= ?))',
                [retentionCutoff, retentionCutoff])
            const activeRow = await this._get(`SELECT COUNT(*) AS count FROM mobile_registration_invites
                WHERE revoked_at IS NULL AND expires_at > ? AND used_count < max_uses`, [now])
            if ((activeRow?.count || 0) >= MAX_ACTIVE_INVITES) {
                fail('invite_limit_reached', `当前有效邀请码数量已达上限（${MAX_ACTIVE_INVITES}），请先撤销旧邀请码`)
            }
            const inviteId = randomUUID()
            const inviteCode = generateInviteCode()
            const accessToken = randomBytes(32).toString('base64url')
            const inviteCodeHint = `${inviteCode.slice(0, 8)}-****-****`
            const accessTokenHint = `${accessToken.slice(0, 6)}…${accessToken.slice(-4)}`
            const cleanNote = inviteNoteOf(note)
            const expiresAt = now + Math.trunc(normalizedTtlMs)
            await this._run(`INSERT INTO mobile_registration_invites
                (invite_id, invite_code_hash, invite_code_hint, access_token_hash, access_token_hint, note, bound_qq_user_id, max_uses, used_count, created_by, created_at, expires_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?)`,
            [inviteId, digestMobileSecret(inviteCode), inviteCodeHint, digestMobileSecret(accessToken), accessTokenHint, cleanNote, boundQq, normalizedMaxUses, createdBy, now, expiresAt])
            return {
                inviteId,
                inviteCode,
                inviteCodeHint,
                accessToken,
                accessTokenHint,
                note: cleanNote,
                boundQqUserId: boundQq,
                maxUses: normalizedMaxUses,
                usedCount: 0,
                createdBy,
                createdAt: now,
                expiresAt,
                ttlSeconds: Math.max(60, Math.round((expiresAt - now) / 1000))
            }
        }))
    }
    listRegistrationInvites(limit = 20) {
        return this._op(async () => {
            const now = this.clock()
            const safeLimit = Math.max(1, Math.min(Number(limit) || 20, 50))
            const rows = await this._all(`SELECT i.invite_id, i.invite_code_hint, i.access_token_hint, i.note, i.bound_qq_user_id,
                    i.max_uses, i.used_count, i.created_by, a.username AS created_by_username,
                    i.created_at, i.expires_at, i.revoked_at
                FROM mobile_registration_invites i
                LEFT JOIN mobile_accounts a ON a.account_id = i.created_by
                ORDER BY CASE WHEN i.revoked_at IS NULL AND i.expires_at > ? AND i.used_count < i.max_uses THEN 0 ELSE 1 END,
                         i.created_at DESC
                LIMIT ?`, [now, safeLimit])
            return rows.map(row => {
                let status = 'active'
                if (row.revoked_at !== null) status = 'revoked'
                else if (row.used_count >= row.max_uses) status = 'used'
                else if (row.expires_at <= now) status = 'expired'
                return {
                    inviteId: row.invite_id,
                    inviteCodeHint: row.invite_code_hint,
                    accessTokenHint: row.access_token_hint,
                    note: row.note || '',
                    boundQqUserId: row.bound_qq_user_id || '',
                    maxUses: row.max_uses,
                    usedCount: row.used_count,
                    createdBy: row.created_by,
                    createdByUsername: row.created_by_username || '',
                    createdAt: row.created_at,
                    expiresAt: row.expires_at,
                    ttlSeconds: Math.max(60, Math.round((row.expires_at - row.created_at) / 1000)),
                    revokedAt: row.revoked_at,
                    status
                }
            })
        })
    }
    revokeRegistrationInvite(inviteId) {
        return this._op(() => this._transaction(async () => {
            if (typeof inviteId !== 'string' || !/^[0-9a-f-]{36}$/i.test(inviteId.trim())) {
                fail('invite_not_found', '邀请码记录不存在')
            }
            const id = inviteId.trim().toLowerCase()
            const row = await this._get('SELECT invite_id, revoked_at FROM mobile_registration_invites WHERE invite_id = ?', [id])
            if (!row) fail('invite_not_found', '邀请码记录不存在')
            const revokedAt = row.revoked_at ?? this.clock()
            if (row.revoked_at === null) {
                await this._run('UPDATE mobile_registration_invites SET revoked_at = ? WHERE invite_id = ?', [revokedAt, id])
            }
            return { inviteId: id, revokedAt }
        }))
    }
    deleteRegistrationInvite(inviteId) {
        return this._op(() => this._transaction(async () => {
            if (typeof inviteId !== 'string' || !/^[0-9a-f-]{36}$/i.test(inviteId.trim())) {
                fail('invite_not_found', '邀请码记录不存在')
            }
            const id = inviteId.trim().toLowerCase()
            const now = this.clock()
            const row = await this._get('SELECT invite_id, used_count, expires_at, revoked_at FROM mobile_registration_invites WHERE invite_id = ?', [id])
            if (!row) fail('invite_not_found', '邀请码记录不存在')
            if (row.used_count > 0) fail('invite_used_protected', '已使用过的邀请码会保留作审计记录，不支持删除')
            if (row.revoked_at === null && row.expires_at > now) {
                fail('invite_still_active', '该邀请码仍在有效期内，请先撤销后再清理')
            }
            await this._run('DELETE FROM mobile_registration_invites WHERE invite_id = ?', [id])
            return { inviteId: id }
        }))
    }
    pruneExpiredUnusedInvites() {
        return this._op(() => this._transaction(async () => {
            const now = this.clock()
            const res = await this._run(
                'DELETE FROM mobile_registration_invites WHERE used_count = 0 AND revoked_at IS NULL AND expires_at <= ?',
                [now]
            )
            return { deletedCount: res.changes || 0 }
        }))
    }
    verifyHandshakeCredential(authHeader, serverAccessKey) {
        if (matchesMobileAccessKey(authHeader, serverAccessKey)) {
            return Promise.resolve({ scope: 'global', accessVersion: serverAccessKey.version })
        }
        if (typeof authHeader !== 'string' || !/^Bearer [A-Za-z0-9_-]{43}$/.test(authHeader)) {
            return Promise.resolve(null)
        }
        const tokenHash = digestMobileSecret(authHeader.slice(7))
        return this._op(async () => {
            const now = this.clock()
            const clientKey = await this._get(`SELECT k.key_id, k.account_id, k.server_access_version, a.disabled_at
                FROM mobile_client_access_keys k
                JOIN mobile_accounts a ON a.account_id = k.account_id
                WHERE k.token_hash = ? AND k.revoked_at IS NULL`,
            [tokenHash])
            if (clientKey && clientKey.disabled_at === null) {
                return {
                    scope: 'client_key',
                    keyId: clientKey.key_id,
                    accountId: clientKey.account_id,
                    accessVersion: serverAccessKey?.version || 0
                }
            }
            const invite = await this._get(`SELECT invite_id, created_at, expires_at
                FROM mobile_registration_invites
                WHERE access_token_hash = ? AND revoked_at IS NULL AND expires_at > ? AND used_count < max_uses`,
            [tokenHash, now])
            if (invite) {
                return {
                    scope: 'invite_onboarding',
                    inviteId: invite.invite_id,
                    expiresAt: invite.expires_at,
                    ttlSeconds: Math.max(60, Math.round((invite.expires_at - invite.created_at) / 1000)),
                    accessVersion: serverAccessKey?.version || 0
                }
            }
            return null
        })
    }
    registerWithInvite(username, password, deviceName = '', { inviteCode, requiredInviteId = null, issueClientAccessKey = false, serverAccessVersion = 1 } = {}) {
        return this._op(async () => {
            username = usernameOf(username); password = passwordOf(password)
            const normalizedCode = normalizeInviteCode(inviteCode)
            if (!normalizedCode) fail('invalid_invite_code', '邀请码无效、已过期或已用完')
            const codeHash = digestMobileSecret(normalizedCode)
            const salt = randomBytes(16), digest = await this._digest(password, salt), accountId = randomUUID()
            try {
                return await this._transaction(async () => {
                    const now = this.clock()
                    const invite = await this._get(`SELECT invite_id, bound_qq_user_id, max_uses, used_count, expires_at, revoked_at
                        FROM mobile_registration_invites
                        WHERE invite_code_hash = ?`, [codeHash])
                    if (!invite || invite.revoked_at !== null || invite.expires_at <= now || invite.used_count >= invite.max_uses) {
                        fail('invalid_invite_code', '邀请码无效、已过期或已用完')
                    }
                    if (requiredInviteId && invite.invite_id !== requiredInviteId) {
                        fail('invalid_invite_code', '邀请码与当前临时接入码不匹配')
                    }
                    const preboundQq = typeof invite.bound_qq_user_id === 'string' ? invite.bound_qq_user_id.trim() : ''
                    if (preboundQq && await this._get('SELECT account_id FROM mobile_qq_links WHERE qq_user_id = ?', [preboundQq])) {
                        fail('qq_already_bound', '该邀请码预绑定的 QQ 已绑定其他移动账号')
                    }
                    const updated = await this._run(`UPDATE mobile_registration_invites
                        SET used_count = used_count + 1
                        WHERE invite_id = ? AND revoked_at IS NULL AND expires_at > ? AND used_count < max_uses`,
                    [invite.invite_id, now])
                    if (updated.changes !== 1) fail('invalid_invite_code', '邀请码无效、已过期或已用完')
                    await this._run(`INSERT INTO mobile_accounts (account_id, username, password_salt, password_hash, created_at, last_seen_at, password_kdf)
                        VALUES (?, ?, ?, ?, ?, ?, 'scrypt-v2')`, [accountId, username, salt.toString('hex'), digest.toString('hex'), now, now])
                    if (preboundQq) {
                        await this._run('INSERT INTO mobile_qq_links (account_id, qq_user_id, created_at) VALUES (?, ?, ?)', [accountId, preboundQq, now])
                        await this._run('DELETE FROM mobile_qq_pairing_tokens WHERE qq_user_id = ?', [preboundQq])
                        await this._run('DELETE FROM mobile_qq_bind_challenges WHERE qq_user_id = ?', [preboundQq])
                    }
                    const session = await this._issueSession(accountId, deviceName)
                    let clientAccessCode = null
                    if (issueClientAccessKey) {
                        clientAccessCode = randomBytes(32).toString('base64url')
                        await this._run(`INSERT INTO mobile_client_access_keys (key_id, account_id, token_hash, server_access_version, created_at)
                            VALUES (?, ?, ?, ?, ?)`,
                        [randomUUID(), accountId, digestMobileSecret(clientAccessCode), serverAccessVersion, now])
                    }
                    return {
                        account: { id: accountId, username, qqUserId: preboundQq },
                        ...session,
                        inviteId: invite.invite_id,
                        clientAccessCode
                    }
                })
            } catch (error) {
                if (error.code === 'SQLITE_CONSTRAINT') fail('username_taken', '用户名已被使用')
                throw error
            }
        })
    }
    close() {
        if (this.closePromise) return this.closePromise
        this.closing = true
        clearInterval(this.identityRequestCleanupTimer)
        this.identityRequestCleanupTimer = null
        this.closePromise = (async () => {
            await this.queue
            await this._ready.catch(() => {})
            if (!await this._opened.then(() => true, () => false)) return
            await new Promise((resolve, reject) => this.db.close(err => err ? reject(err) : resolve()))
        })()
        return this.closePromise
    }
}

export function getMobileAccountStore() {
    const key = Symbol.for('ai-plugin.mobile-account-store')
    if (!globalThis[key] || globalThis[key].closing) globalThis[key] = new MobileAccountStore()
    return globalThis[key]
}
