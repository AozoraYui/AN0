import { pluginLogger as logger } from './plugin_logger.js'
import fs from 'node:fs'
import path from 'node:path'
import sqlite3 from 'sqlite3'
import { getDBTimestamp, ensureDir } from './common.js'
import { normalizeAgentTaskPlan } from './agent_plan.js'
import { queueDeleteVectorWhere, queueGroupMessageVectorIndex, queueHistoryRowsVectorIndex, queueSummaryVectorIndex, queueUserProfileVectorIndex, replaceHistoryRowsVectorIndex } from './vector_memory.js'
import { PLUGIN_ROOT, PLUGIN_DATABASE_DIR, getPluginConfigDir } from './plugin_paths.js'

const _path = process.cwd()
const PLUGIN_DIR = PLUGIN_ROOT
const DATA_DIR = PLUGIN_DATABASE_DIR
const LEGACY_DB_DIRS = [
    DATA_DIR,
    getPluginConfigDir(),
    path.join(_path, 'data', 'ai_assistant')
]
const LEGACY_DB_FILES = ['ai_plugin.db', 'ai_assistant.db']

export const DB_FILE = path.join(DATA_DIR, 'an0.db')

export function escapeLikePattern(value) {
    return String(value ?? '').replace(/[\\%_]/g, '\\$&')
}

function moveFileSync(from, to) {
    try {
        fs.renameSync(from, to)
    } catch (err) {
        if (err.code !== 'EXDEV') throw err
        fs.copyFileSync(from, to)
        fs.unlinkSync(from)
    }
}

export function migrateLegacyDatabase(targetDbFile = DB_FILE, legacyDirs = LEGACY_DB_DIRS) {
    const resolvedTarget = path.resolve(targetDbFile)
    ensureDir(path.dirname(resolvedTarget))

    if (fs.existsSync(resolvedTarget)) return { migrated: false, path: resolvedTarget }

    for (const legacyDir of legacyDirs) {
        for (const legacyName of LEGACY_DB_FILES) {
            const legacyFile = path.resolve(legacyDir, legacyName)
            if (legacyFile === resolvedTarget || !fs.existsSync(legacyFile)) continue

            try {
                const suffixes = ['', '-wal', '-shm']
                for (const suffix of suffixes) {
                    const from = legacyFile + suffix
                    if (!fs.existsSync(from)) continue
                    const to = resolvedTarget + suffix
                    moveFileSync(from, to)
                }
                logger.info(`[AI-Plugin] 已将旧 SQLite 数据库迁移至: ${resolvedTarget}`)
                return { migrated: true, from: legacyFile, path: resolvedTarget }
            } catch (err) {
                logger.error(`[AI-Plugin] 迁移旧 SQLite 数据库失败: ${err.message}`)
                return { migrated: false, error: err.message, path: resolvedTarget }
            }
        }
    }
    return { migrated: false, path: resolvedTarget }
}

function normalizeGroupMessageRow(row) {
    return {
        id: row.id,
        groupId: row.group_id,
        messageId: row.message_id,
        seq: row.seq,
        userId: row.user_id,
        nickname: row.nickname,
        normalizedText: row.normalized_text,
        imageSummary: row.image_summary || '',
        imageMeta: (() => {
            try { return JSON.parse(row.image_meta || '[]') } catch { return [] }
        })(),
        isCommand: row.is_command === 1,
        isBot: row.is_bot === 1,
        createdAt: row.created_at
    }
}

function parseJsonArray(value) {
    try {
        const parsed = JSON.parse(value || '[]')
        return Array.isArray(parsed) ? parsed : []
    } catch {
        return []
    }
}

const SQL_EXCLUDE_DRAW_ONLY = "(CASE WHEN json_valid(meta) = 1 THEN CASE WHEN json_type(meta, '$.draw_only') = 'true' THEN 0 ELSE 1 END ELSE 1 END = 1)"

function isContextExcludedTurn(meta) {
    return meta?.draw_only === true
}

function parseJsonObject(value) {
    try {
        const parsed = JSON.parse(value || '{}')
        return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : {}
    } catch {
        return {}
    }
}

function appendLimitClause(query, params, limit, defaultLimit, maxLimit = Infinity) {
    const num = Number(limit)
    if (num === Infinity) return query
    const fallback = Number(defaultLimit) || 60
    const normalized = Math.max(1, Math.floor(Number.isFinite(num) && num > 0 ? num : fallback))
    const finalLimit = maxLimit === Infinity ? normalized : Math.min(normalized, maxLimit)
    params.push(finalLimit)
    return `${query} LIMIT ?`
}

export class AIDatabase {
    constructor({ dbPath = DB_FILE } = {}) {
        if (dbPath === DB_FILE) migrateLegacyDatabase()
        else fs.mkdirSync(path.dirname(dbPath), { recursive: true })
        this.db = new sqlite3.Database(dbPath)
        this.db.configure('busyTimeout', 5000)
        this.db.run('PRAGMA journal_mode = WAL')
        this.db.run('PRAGMA foreign_keys = ON')
        this.db.run('PRAGMA wal_autocheckpoint = 1000')
        this.userHistoriesCreatedAtOffset = 'Z'
        this._txQueue = Promise.resolve()
        this._initPromise = this.initTables()
    }

    _enqueueTx(task) {
        const next = this._txQueue.then(task, task)
        this._txQueue = next.then(() => {}, () => {})
        return next
    }

    _run(sql, params = []) {
        return new Promise((resolve, reject) => {
            this.db.run(sql, params, function(err) {
                if (err) reject(err)
                else resolve({ lastID: this.lastID, changes: this.changes })
            })
        })
    }

    async waitForReady() {
        await this._initPromise
    }

    initTables() {
        return new Promise((resolve, reject) => {
            this.db.exec(`
                -- 全量锚点表（对应 memory_checkpoints/用户_日期.txt）
                CREATE TABLE IF NOT EXISTS memory_checkpoints (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    user_id TEXT NOT NULL,
                    content TEXT NOT NULL,
                    date_str TEXT NOT NULL,
                    message_count INTEGER DEFAULT 0,
                    checkpoint_type TEXT DEFAULT 'incremental',
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(user_id, date_str)
                );

                CREATE INDEX IF NOT EXISTS idx_checkpoints_user_date 
                ON memory_checkpoints(user_id, date_str);

                -- 增量锚点表（对应 summary_cache/日期/用户.txt）
                CREATE TABLE IF NOT EXISTS summary_cache (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    user_id TEXT NOT NULL,
                    content TEXT NOT NULL,
                    date_str TEXT NOT NULL,
                    base_checkpoint_date TEXT,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(user_id, date_str)
                );

                CREATE INDEX IF NOT EXISTS idx_summary_user_date 
                ON summary_cache(user_id, date_str);

                -- 群聊流水表（畅聊模式使用，保存文本、图片元信息和可选视觉摘要，不存图片本体）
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

                CREATE INDEX IF NOT EXISTS idx_group_logs_group_created
                ON group_message_logs(group_id, created_at);

                CREATE INDEX IF NOT EXISTS idx_group_logs_group_user
                ON group_message_logs(group_id, user_id);

                CREATE INDEX IF NOT EXISTS idx_group_logs_user_created
                ON group_message_logs(user_id, created_at);

                CREATE INDEX IF NOT EXISTS idx_group_logs_created
                ON group_message_logs(created_at);

                CREATE INDEX IF NOT EXISTS idx_group_logs_user_recent
                ON group_message_logs(user_id, id);

                CREATE INDEX IF NOT EXISTS idx_group_logs_group_recent
                ON group_message_logs(group_id, id);

                -- 好友私聊/群临时会话流水（只保存文本和图片元信息，不保存图片本体）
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

                CREATE INDEX IF NOT EXISTS idx_direct_logs_user_created
                ON direct_message_logs(user_id, created_at);

                CREATE INDEX IF NOT EXISTS idx_direct_logs_scope_group
                ON direct_message_logs(scope_type, group_id, created_at);

                -- 机器人主动发送的合并转发原文，避免 OneBot 无法回读临时 resid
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

                CREATE INDEX IF NOT EXISTS idx_outbound_forward_group_message
                ON outbound_forward_messages(group_id, message_id);

                CREATE INDEX IF NOT EXISTS idx_outbound_forward_created
                ON outbound_forward_messages(created_at);

                -- 出站消息投递状态：用于进程重启后的幂等恢复，不保存原始消息正文
                CREATE TABLE IF NOT EXISTS outbound_delivery_states (
                    delivery_key TEXT PRIMARY KEY,
                    status TEXT NOT NULL,
                    result_json TEXT,
                    error TEXT,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    expires_at INTEGER NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_outbound_delivery_expires
                ON outbound_delivery_states(expires_at);

                CREATE INDEX IF NOT EXISTS idx_outbound_delivery_status_updated
                ON outbound_delivery_states(status, updated_at);

                -- 群成员称呼/外号记忆（来自本群公开聊天，不作为事实断言）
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

                CREATE INDEX IF NOT EXISTS idx_group_aliases_group_target
                ON group_member_aliases(group_id, target_user_id);

                CREATE INDEX IF NOT EXISTS idx_group_aliases_group_alias
                ON group_member_aliases(group_id, alias);

                -- 用户档案表
                CREATE TABLE IF NOT EXISTS user_profiles (
                    user_id TEXT PRIMARY KEY,
                    info TEXT NOT NULL,
                    last_updated DATETIME DEFAULT CURRENT_TIMESTAMP
                );

                -- Agent 任务会话：记录 #c 多步工具任务的目标、状态和执行摘要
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

                CREATE INDEX IF NOT EXISTS idx_agent_tasks_user_status
                ON agent_tasks(user_id, status, updated_at);

                CREATE INDEX IF NOT EXISTS idx_agent_tasks_group_status
                ON agent_tasks(group_id, status, updated_at);

                -- Agent 执行步骤：记录每轮计划、工具调用、观察和最终验证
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

                CREATE INDEX IF NOT EXISTS idx_agent_steps_task
                ON agent_steps(task_id, step_index, id);

                -- 迁移状态表
                CREATE TABLE IF NOT EXISTS migration_status (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    json_migrated BOOLEAN DEFAULT 0,
                    checkpoints_migrated BOOLEAN DEFAULT 0,
                    summary_migrated BOOLEAN DEFAULT 0,
                    migration_time DATETIME
                );
            `, (err) => {
                if (err) {
                    reject(err)
                    return
                }

                // 为已存在的表添加 checkpoint_type 字段（如果不存在）
                this.db.run(`ALTER TABLE memory_checkpoints ADD COLUMN checkpoint_type TEXT DEFAULT 'incremental'`, (alterErr) => {
                    // 忽略字段已存在的错误
                    if (alterErr && alterErr.message && !alterErr.message.includes('duplicate column')) {
                        logger.debug('[AI-Plugin] checkpoint_type 字段迁移:', alterErr.message)
                    }

                    // 将所有现有记录的 checkpoint_type 设置为 'incremental'（兼容旧数据）
                    this.db.run(`UPDATE memory_checkpoints SET checkpoint_type = 'incremental' WHERE checkpoint_type IS NULL`, (updateErr) => {
                        if (updateErr) {
                            logger.debug('[AI-Plugin] checkpoint_type 数据迁移:', updateErr.message)
                        }

                        // 为 summary_cache 表添加 base_checkpoint_date 字段（如果不存在）
                        this.db.run(`ALTER TABLE summary_cache ADD COLUMN base_checkpoint_date TEXT`, (summaryAlterErr) => {
                            if (summaryAlterErr && summaryAlterErr.message && !summaryAlterErr.message.includes('duplicate column')) {
                                logger.debug('[AI-Plugin] base_checkpoint_date 字段迁移:', summaryAlterErr.message)
                            }

                            const schemaMigrations = [
                                `ALTER TABLE group_message_logs ADD COLUMN image_summary TEXT`,
                                `ALTER TABLE agent_tasks ADD COLUMN plan_json TEXT`,
                                `ALTER TABLE agent_tasks ADD COLUMN current_step_id TEXT`,
                                `ALTER TABLE agent_tasks ADD COLUMN version INTEGER NOT NULL DEFAULT 1`,
                                `ALTER TABLE agent_tasks ADD COLUMN scene_id TEXT`
                            ]
                            const runSchemaMigration = (index = 0) => {
                                if (index >= schemaMigrations.length) {
                                    this.checkAndCreateUserHistoriesTable(resolve, reject)
                                    return
                                }
                                this.db.run(schemaMigrations[index], (schemaAlterErr) => {
                                    if (schemaAlterErr && schemaAlterErr.message && !schemaAlterErr.message.includes('duplicate column')) {
                                        logger.debug('[AI-Plugin] 数据库字段迁移:', schemaAlterErr.message)
                                    }
                                    runSchemaMigration(index + 1)
                                })
                            }
                            runSchemaMigration()
                        })
                    })
                })
            })
        })
    }

    checkAndCreateUserHistoriesTable(resolve, reject) {
        // 检查 user_histories 和 conversations 表是否存在
        this.db.all("SELECT name FROM sqlite_master WHERE type='table' AND name IN ('user_histories', 'conversations')", (err, rows) => {
            if (err) {
                reject(err)
                return
            }

            const tableNames = rows.map(r => r.name)
            const hasUserHistories = tableNames.includes('user_histories')
            const hasConversations = tableNames.includes('conversations')

            if (hasUserHistories) {
                // user_histories 已存在，直接使用
                this.initMigrationStatus(resolve, reject)
            } else if (hasConversations) {
                // 只有 conversations，重命名为 user_histories
                this.db.run('ALTER TABLE conversations RENAME TO user_histories', (err) => {
                    if (err) {
                        logger.error('[AI-Plugin] 重命名旧表失败:', err.message)
                        reject(err)
                        return
                    }
                    logger.info('[AI-Plugin] 已将 conversations 表重命名为 user_histories')
                    this.initMigrationStatus(resolve, reject)
                })
            } else {
                // 两个表都不存在，创建 user_histories
                this.db.exec(`
                    CREATE TABLE user_histories (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        user_id TEXT NOT NULL,
                        role TEXT NOT NULL,
                        parts TEXT NOT NULL,
                        meta TEXT NOT NULL DEFAULT '{}',
                        created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                        date_str TEXT NOT NULL
                    );

                    CREATE INDEX idx_user_histories_user_date 
                    ON user_histories(user_id, date_str);

                    CREATE INDEX idx_user_histories_user_id 
                    ON user_histories(user_id);
                `, (err) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    this.initMigrationStatus(resolve, reject)
                })
            }
        })
    }

    detectUserHistoriesCreatedAtOffset(done) {
        this.db.all('PRAGMA table_info(user_histories)', (err, cols) => {
            if (!err && Array.isArray(cols)) {
                const createdAtCol = cols.find(col => col?.name === 'created_at')
                const dflt = String(createdAtCol?.dflt_value || '')
                this.userHistoriesCreatedAtOffset = /\+\s*8\s*hours/i.test(dflt) ? '+08:00' : 'Z'
            } else {
                this.userHistoriesCreatedAtOffset = 'Z'
            }
            done()
        })
    }

    getUserHistoriesCreatedAtOffset() {
        return this.userHistoriesCreatedAtOffset || 'Z'
    }

    initMigrationStatus(resolve, reject) {
        const finishInit = () => this.detectUserHistoriesCreatedAtOffset(resolve)
        this.db.get('SELECT json_migrated FROM migration_status WHERE id = 1', (err, row) => {
            if (err || !row) {
                this.db.run('INSERT INTO migration_status (id, json_migrated, checkpoints_migrated, summary_migrated) VALUES (1, 0, 0, 0)', (err) => {
                    if (err) reject(err)
                    else this.db.run("ALTER TABLE user_histories ADD COLUMN meta TEXT NOT NULL DEFAULT '{}'", finishInit)
                })
            } else {
                // 修复旧数据的 created_at，使其跟随 date_str 的日期（同时兼容 UTC created_at 与北京时间 date_str 跨零点 8 小时差）
                this.db.run("UPDATE user_histories SET created_at = date_str || ' 12:00:00' WHERE created_at IS NULL OR (strftime('%Y-%m-%d', created_at) != date_str AND strftime('%Y-%m-%d', datetime(created_at, '+8 hours')) != date_str)", (err) => {
                    if (err) {
                        // 忽略更新错误
                    }
                    // 添加 message_count 列（如果不存在）
                    this.db.run('ALTER TABLE memory_checkpoints ADD COLUMN message_count INTEGER DEFAULT 0', () => {
                        this.db.run("ALTER TABLE user_histories ADD COLUMN meta TEXT NOT NULL DEFAULT '{}'", finishInit)
                    })
                })
            }
        })
    }

    getConversationHistory(userId) {
        return new Promise((resolve, reject) => {
            const userIdStr = String(userId)
            this.db.all('SELECT role, parts, meta, date_str, created_at FROM user_histories WHERE user_id = ? ORDER BY id ASC', [userIdStr], (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    role: row.role,
                    parts: JSON.parse(row.parts),
                    meta: parseJsonObject(row.meta),
                    date_str: row.date_str,
                    ...(row.created_at ? { created_at: row.created_at } : {})
                })).filter(row => !isContextExcludedTurn(row.meta)))
            })
        })
    }

    _parseUserHistoryRow(row) {
        let parts = []
        try {
            const parsedParts = JSON.parse(row.parts)
            if (Array.isArray(parsedParts)) parts = parsedParts
        } catch { parts = [] }
        return {
            id: row.id,
            role: row.role,
            parts,
            meta: parseJsonObject(row.meta),
            date_str: row.date_str,
            created_at: row.created_at
        }
    }

    async getConversationHistoryPage(userId, options = {}) {
        await this.waitForReady()
        const userIdStr = String(userId || '')
        if (!userIdStr) return { items: [], hasMore: false, nextBeforeId: null, nextAfterId: null }
        const limit = Math.max(1, Math.min(50, Math.floor(Number(options.limit) || 30)))
        const beforeId = Number.isSafeInteger(options.beforeId) && options.beforeId > 0
            ? options.beforeId
            : null
        const afterId = beforeId === null && Number.isSafeInteger(options.afterId) && options.afterId > 0
            ? options.afterId
            : null
        const ascending = afterId !== null
        const source = options.source === 'all' ? 'all' : 'mobile'
        const maxScanRows = Math.max(limit * 4, Math.min(4000, Math.floor(Number(options.maxScanRows) || 2000)))
        const chunkSize = source === 'all' ? limit + 1 : Math.min(200, Math.max(limit * 4, 80))

        const matched = []
        let cursor = ascending ? afterId : beforeId
        let scanned = 0
        let exhausted = false

        while (matched.length <= limit && scanned < maxScanRows) {
            const fetchCount = Math.min(chunkSize, maxScanRows - scanned + (source === 'all' ? 1 : 0))
            const sql = ascending
                ? 'SELECT id, role, parts, meta, date_str, created_at FROM user_histories WHERE user_id = ? AND id > ? ORDER BY id ASC LIMIT ?'
                : (cursor !== null
                    ? 'SELECT id, role, parts, meta, date_str, created_at FROM user_histories WHERE user_id = ? AND id < ? ORDER BY id DESC LIMIT ?'
                    : 'SELECT id, role, parts, meta, date_str, created_at FROM user_histories WHERE user_id = ? ORDER BY id DESC LIMIT ?')
            const params = cursor !== null ? [userIdStr, cursor, fetchCount] : [userIdStr, fetchCount]
            const rows = await new Promise((resolve, reject) => {
                this.db.all(sql, params, (err, result) => {
                    if (err) reject(err)
                    else resolve(result || [])
                })
            })
            if (rows.length === 0) {
                exhausted = true
                break
            }
            let brokeEarly = false
            for (const row of rows) {
                scanned++
                cursor = row.id
                const parsed = this._parseUserHistoryRow(row)
                if (source === 'mobile' && parsed.meta.source !== 'mobile_chat') continue
                matched.push(parsed)
                if (matched.length > limit) {
                    brokeEarly = true
                    break
                }
            }
            if (!brokeEarly && rows.length < fetchCount) {
                exhausted = true
                break
            }
        }

        const hasExtraMatch = matched.length > limit
        const pageSlice = hasExtraMatch ? matched.slice(0, limit) : matched
        const items = ascending ? pageSlice : pageSlice.reverse()
        const hasMore = hasExtraMatch || !exhausted
        const nextBeforeId = !ascending && hasMore
            ? (hasExtraMatch ? (items[0]?.id ?? null) : cursor)
            : null
        const nextAfterId = ascending && hasMore
            ? (hasExtraMatch ? (items[items.length - 1]?.id ?? null) : cursor)
            : null
        return { items, hasMore, nextBeforeId, nextAfterId, createdAtOffset: this.getUserHistoriesCreatedAtOffset() }
    }

    async getConversationHistoryRange(userId, options = {}) {
        await this.waitForReady()
        const userIdStr = String(userId || '')
        const createdAtOffset = this.getUserHistoriesCreatedAtOffset()
        const startId = Number.isSafeInteger(options.startId) && options.startId > 0 ? options.startId : null
        const endId = Number.isSafeInteger(options.endId) && options.endId > 0 ? options.endId : null
        if (!userIdStr || startId === null || endId === null || endId < startId) {
            return { items: [], hasMore: false, nextAfterId: null, createdAtOffset }
        }
        const afterId = Number.isSafeInteger(options.afterId) && options.afterId > 0 ? options.afterId : null
        const effectiveMinId = afterId !== null ? Math.max(startId, afterId + 1) : startId
        if (effectiveMinId > endId) {
            return { items: [], hasMore: false, nextAfterId: null, createdAtOffset }
        }
        const limit = Math.max(1, Math.min(200, Math.floor(Number(options.limit) || 100)))
        const source = options.source === 'mobile' ? 'mobile' : 'all'
        const chunkSize = source === 'all' ? limit + 1 : Math.min(400, Math.max(limit * 2, 120))
        const matched = []
        let cursor = effectiveMinId - 1
        let exhausted = false

        while (matched.length <= limit) {
            const rows = await new Promise((resolve, reject) => {
                this.db.all(
                    'SELECT id, role, parts, meta, date_str, created_at FROM user_histories WHERE user_id = ? AND id > ? AND id <= ? ORDER BY id ASC LIMIT ?',
                    [userIdStr, cursor, endId, chunkSize],
                    (err, result) => {
                        if (err) reject(err)
                        else resolve(result || [])
                    }
                )
            })
            if (rows.length === 0) {
                exhausted = true
                break
            }
            let brokeEarly = false
            for (const row of rows) {
                cursor = row.id
                const parsed = this._parseUserHistoryRow(row)
                if (source === 'mobile' && parsed.meta.source !== 'mobile_chat') continue
                matched.push(parsed)
                if (matched.length > limit) {
                    brokeEarly = true
                    break
                }
            }
            if (!brokeEarly && (rows.length < chunkSize || cursor >= endId)) {
                exhausted = true
                break
            }
        }

        const hasExtraMatch = matched.length > limit
        const items = hasExtraMatch ? matched.slice(0, limit) : matched
        const hasMore = hasExtraMatch || !exhausted
        const nextAfterId = hasMore ? (items[items.length - 1]?.id ?? cursor) : null
        return { items, hasMore, nextAfterId, createdAtOffset }
    }

    async forEachConversationHistoryBatch(userId, options = {}, onBatch) {
        await this.waitForReady()
        const userIdStr = String(userId || '')
        const createdAtOffset = this.getUserHistoriesCreatedAtOffset()
        if (!userIdStr || typeof onBatch !== 'function') {
            return { createdAtOffset }
        }
        const source = options.source === 'mobile' ? 'mobile' : 'all'
        const batchSize = Math.max(50, Math.min(1000, Math.floor(Number(options.batchSize) || 500)))
        let cursor = 0
        while (true) {
            const rows = await new Promise((resolve, reject) => {
                this.db.all(
                    'SELECT id, role, parts, meta, date_str, created_at FROM user_histories WHERE user_id = ? AND id > ? ORDER BY id ASC LIMIT ?',
                    [userIdStr, cursor, batchSize],
                    (err, result) => {
                        if (err) reject(err)
                        else resolve(result || [])
                    }
                )
            })
            if (rows.length === 0) break
            cursor = rows[rows.length - 1].id
            const parsedBatch = []
            for (const row of rows) {
                const parsed = this._parseUserHistoryRow(row)
                if (source === 'mobile' && parsed.meta.source !== 'mobile_chat') continue
                parsedBatch.push(parsed)
            }
            if (parsedBatch.length > 0) {
                await onBatch(parsedBatch, createdAtOffset)
            }
            if (rows.length < batchSize) break
        }
        return { createdAtOffset }
    }

    async searchConversationHistory(userId, options = {}) {
        await this.waitForReady()
        const userIdStr = String(userId || '')
        const createdAtOffset = this.getUserHistoriesCreatedAtOffset()
        const tokens = String(options.query || '').trim().toLowerCase().split(/\s+/).filter(Boolean).slice(0, 6)
        if (!userIdStr || tokens.length === 0) {
            return { items: [], hasMore: false, nextBeforeId: null, scannedLimitReached: false, createdAtOffset }
        }
        const limit = Math.max(1, Math.min(50, Math.floor(Number(options.limit) || 20)))
        const beforeId = Number.isSafeInteger(options.beforeId) && options.beforeId > 0
            ? options.beforeId
            : null
        const source = options.source === 'all' ? 'all' : 'mobile'
        const roleFilter = options.role === 'user'
            ? 'user'
            : ((options.role === 'assistant' || options.role === 'model') ? 'model' : null)
        const maxScanRows = Math.max(limit * 4, Math.min(10000, Math.floor(Number(options.maxScanRows) || 5000)))
        const chunkSize = 250
        const customMatcher = typeof options.matcher === 'function' ? options.matcher : null

        const defaultMatcher = (parsed) => {
            const chunks = []
            for (const part of parsed.parts || []) {
                if (typeof part?.text === 'string' && part.text) chunks.push(part.text)
            }
            if (Array.isArray(parsed.meta?.images)) {
                for (const img of parsed.meta.images) {
                    if (typeof img?.caption === 'string' && img.caption) chunks.push(img.caption)
                }
            }
            const haystack = chunks.join('\n').toLowerCase()
            if (!haystack) return false
            return tokens.every(token => haystack.includes(token))
        }

        const matchedDesc = []
        let cursor = beforeId
        let scanned = 0
        let exhausted = false

        while (matchedDesc.length <= limit && scanned < maxScanRows) {
            const fetchCount = Math.min(chunkSize, maxScanRows - scanned + 1)
            const conditions = ['user_id = ?']
            const params = [userIdStr]
            if (roleFilter) {
                conditions.push('role = ?')
                params.push(roleFilter)
            }
            if (cursor !== null) {
                conditions.push('id < ?')
                params.push(cursor)
            }
            params.push(fetchCount)
            const sql = `SELECT id, role, parts, meta, date_str, created_at FROM user_histories WHERE ${conditions.join(' AND ')} ORDER BY id DESC LIMIT ?`
            const rows = await new Promise((resolve, reject) => {
                this.db.all(sql, params, (err, result) => {
                    if (err) reject(err)
                    else resolve(result || [])
                })
            })
            if (rows.length === 0) {
                exhausted = true
                break
            }
            let brokeEarly = false
            for (const row of rows) {
                scanned++
                cursor = row.id
                const parsed = this._parseUserHistoryRow(row)
                if (source === 'mobile' && parsed.meta.source !== 'mobile_chat') continue
                const matched = customMatcher ? customMatcher(parsed, tokens, createdAtOffset) : defaultMatcher(parsed)
                if (!matched) continue
                matchedDesc.push(parsed)
                if (matchedDesc.length > limit) {
                    brokeEarly = true
                    break
                }
            }
            if (!brokeEarly && rows.length < fetchCount) {
                exhausted = true
                break
            }
        }

        const hasExtraMatch = matchedDesc.length > limit
        const items = hasExtraMatch ? matchedDesc.slice(0, limit) : matchedDesc
        const scannedLimitReached = !hasExtraMatch && !exhausted
        const hasMore = hasExtraMatch || !exhausted
        const nextBeforeId = hasMore
            ? (hasExtraMatch ? (items[items.length - 1]?.id ?? null) : cursor)
            : null
        return { items, hasMore, nextBeforeId, scannedLimitReached, createdAtOffset }
    }

    async getConversationHistoryAround(userId, targetId, options = {}) {
        await this.waitForReady()
        const userIdStr = String(userId || '')
        const createdAtOffset = this.getUserHistoriesCreatedAtOffset()
        const id = Number.isSafeInteger(Number(targetId)) && Number(targetId) > 0 ? Number(targetId) : null
        if (!userIdStr || id === null) {
            return { found: false, targetId: id, items: [], hasOlder: false, hasNewer: false, nextBeforeId: null, nextAfterId: null, createdAtOffset }
        }
        const source = options.source === 'all' ? 'all' : 'mobile'
        const beforeCount = Math.max(0, Math.min(25, Math.floor(Number(options.beforeCount ?? 15))))
        const afterCount = Math.max(0, Math.min(25, Math.floor(Number(options.afterCount ?? 15))))

        const targetRow = await new Promise((resolve, reject) => {
            this.db.get(
                'SELECT id, role, parts, meta, date_str, created_at FROM user_histories WHERE user_id = ? AND id = ? LIMIT 1',
                [userIdStr, id],
                (err, row) => {
                    if (err) reject(err)
                    else resolve(row || null)
                }
            )
        })
        if (!targetRow) {
            return { found: false, targetId: id, items: [], hasOlder: false, hasNewer: false, nextBeforeId: null, nextAfterId: null, createdAtOffset }
        }
        const target = this._parseUserHistoryRow(targetRow)
        if (source === 'mobile' && target.meta.source !== 'mobile_chat') {
            return { found: false, targetId: id, items: [], hasOlder: false, hasNewer: false, nextBeforeId: null, nextAfterId: null, createdAtOffset }
        }

        const olderPage = beforeCount > 0
            ? await this.getConversationHistoryPage(userIdStr, { beforeId: id, limit: beforeCount, source })
            : await this.getConversationHistoryPage(userIdStr, { beforeId: id, limit: 1, source })
        const newerPage = afterCount > 0
            ? await this.getConversationHistoryPage(userIdStr, { afterId: id, limit: afterCount, source })
            : await this.getConversationHistoryPage(userIdStr, { afterId: id, limit: 1, source })

        const olderItems = beforeCount > 0 ? olderPage.items : []
        const newerItems = afterCount > 0 ? newerPage.items : []
        const hasOlder = beforeCount > 0 ? Boolean(olderPage.hasMore) : (olderPage.items.length > 0 || Boolean(olderPage.hasMore))
        const hasNewer = afterCount > 0 ? Boolean(newerPage.hasMore) : (newerPage.items.length > 0 || Boolean(newerPage.hasMore))
        const nextBeforeId = hasOlder ? (beforeCount > 0 ? (olderPage.nextBeforeId ?? olderItems[0]?.id ?? id) : id) : null
        const nextAfterId = hasNewer ? (afterCount > 0 ? (newerPage.nextAfterId ?? newerItems[newerItems.length - 1]?.id ?? id) : id) : null

        return {
            found: true,
            targetId: id,
            items: [...olderItems, target, ...newerItems],
            hasOlder,
            hasNewer,
            nextBeforeId,
            nextAfterId,
            createdAtOffset
        }
    }

    async saveConversation(userId, history) {
        await this.waitForReady()
        const userIdStr = String(userId)
        const list = Array.isArray(history) ? history : []
        const dateStr = list.length > 0 && list[0].date_str
            ? list[0].date_str
            : new Date().toISOString().split('T')[0]
        const historyWithDate = list.map(turn => ({
            ...turn,
            date_str: turn.date_str || dateStr
        }))

        logger.debug(`[AI-Plugin] 保存用户 ${userId} 的 ${list.length} 条对话到 SQLite，日期: ${dateStr}`)

        await this._enqueueTx(async () => {
            let inTx = false
            try {
                await this._run('BEGIN IMMEDIATE')
                inTx = true
                const includesExcluded = historyWithDate.some(turn => isContextExcludedTurn(turn.meta))
                const deleteSql = includesExcluded
                    ? 'DELETE FROM user_histories WHERE user_id = ? AND date_str = ?'
                    : `DELETE FROM user_histories WHERE user_id = ? AND date_str = ? AND ${SQL_EXCLUDE_DRAW_ONLY}`
                await this._run(deleteSql, [userIdStr, dateStr])

                const batchSize = 64
                for (let offset = 0; offset < historyWithDate.length; offset += batchSize) {
                    const batch = historyWithDate.slice(offset, offset + batchSize)
                    const placeholders = batch.map(() => '(?, ?, ?, ?, ?)').join(', ')
                    const args = batch.flatMap(turn => [
                        userIdStr,
                        turn.role,
                        JSON.stringify(turn.parts),
                        JSON.stringify(turn.meta || {}),
                        turn.date_str
                    ])
                    await this._run(
                        `INSERT INTO user_histories (user_id, role, parts, meta, date_str) VALUES ${placeholders}`,
                        args
                    )
                }

                await this._run('COMMIT')
                inTx = false
            } catch (err) {
                if (inTx) {
                    await this._run('ROLLBACK').catch(() => {})
                }
                logger.error(`[AI-Plugin] 保存用户 ${userId} 对话事务失败并已回滚:`, err)
                throw err
            }
        })

        if (historyWithDate.length > 0) {
            this.getVectorHistoryRowsByUserDate(userIdStr, dateStr)
                .then(rows => replaceHistoryRowsVectorIndex(userIdStr, dateStr, rows))
                .catch(err => logger.warn(`[AI-Plugin] 对话向量索引读取 row id 失败: ${err.message}`))
        }
        logger.debug(`[AI-Plugin] 成功保存用户 ${userId} 的 ${list.length} 条对话`)
    }

    // A single INSERT serialized on _txQueue keeps each user/model pair atomic
    // and prevents interleaving with explicit transactions on this shared connection.
    async appendConversationTurns(userId, turns) {
        await this.waitForReady()
        if (!Array.isArray(turns) || turns.length === 0) return
        if (turns.length > 32) throw new RangeError('Too many conversation turns in one append')
        const rows = turns.map(turn => ({
            user_id: String(userId), role: turn.role,
            parts: turn.parts, meta: turn.meta || {},
            date_str: turn.date_str || new Date().toISOString().split('T')[0]
        }))
        const args = rows.flatMap(row => [row.user_id, row.role, JSON.stringify(row.parts), JSON.stringify(row.meta), row.date_str])
        const placeholders = rows.map(() => '(?, ?, ?, ?, ?)').join(', ')
        const { lastID } = await this._enqueueTx(() => this._run(
            `INSERT INTO user_histories (user_id, role, parts, meta, date_str) VALUES ${placeholders}`,
            args
        ))
        const indexableRows = rows
            .map((row, index) => ({ ...row, id: lastID - rows.length + index + 1 }))
            .filter(row => !isContextExcludedTurn(row.meta))
        if (indexableRows.length > 0) queueHistoryRowsVectorIndex(indexableRows)
    }

    async saveConversationEntry(userId, role, parts, dateStr, meta = {}) {
        await this.waitForReady()
        const { lastID } = await this._enqueueTx(() => this._run(`
            INSERT INTO user_histories (user_id, role, parts, meta, date_str)
            VALUES (?, ?, ?, ?, ?)
        `, [String(userId), role, JSON.stringify(parts), JSON.stringify(meta || {}), dateStr]))
        if (!isContextExcludedTurn(meta)) {
            queueHistoryRowsVectorIndex([{
                id: lastID,
                user_id: String(userId),
                role,
                parts,
                meta,
                date_str: dateStr
            }])
        }
    }

    saveGroupMessageLog(log) {
        return new Promise((resolve, reject) => {
            const createdAt = log.createdAt || getDBTimestamp()
            this.db.run(`
                INSERT OR IGNORE INTO group_message_logs
                    (group_id, message_id, seq, user_id, nickname, normalized_text, image_meta, image_summary, is_command, is_bot, created_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            `, [
                String(log.groupId),
                log.messageId ? String(log.messageId) : null,
                log.seq ? String(log.seq) : null,
                String(log.userId),
                log.nickname || '',
                log.normalizedText || '',
                JSON.stringify(log.imageMeta || []),
                log.imageSummary || '',
                log.isCommand ? 1 : 0,
                log.isBot ? 1 : 0,
                createdAt
            ], function(err) {
                if (err) {
                    reject(err)
                    return
                }
                const changes = this.changes || 0
                if (changes > 0) {
                    queueGroupMessageVectorIndex({ ...log, id: this.lastID, createdAt })
                }
                resolve(changes)
            })
        })
    }

    saveDirectMessageLog(log = {}) {
        return new Promise((resolve, reject) => {
            const userId = String(log.userId || '').trim()
            const messageId = String(log.messageId || '').trim()
            const scopeType = String(log.scopeType || 'friend').trim() || 'friend'
            if (!userId || !messageId) {
                resolve(false)
                return
            }
            this.db.run(`
                INSERT OR IGNORE INTO direct_message_logs
                    (user_id, group_id, scope_type, message_id, seq, nickname, normalized_text, image_meta, created_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            `, [
                userId,
                log.groupId ? String(log.groupId) : '',
                scopeType,
                messageId,
                log.seq ? String(log.seq) : '',
                String(log.nickname || ''),
                String(log.normalizedText || ''),
                JSON.stringify(log.imageMeta || []),
                log.createdAt || getDBTimestamp()
            ], function(err) {
                if (err) reject(err)
                else resolve((this.changes || 0) > 0)
            })
        })
    }

    getDirectMessageLogs(options = {}) {
        return new Promise((resolve, reject) => {
            const params = []
            let query = `
                SELECT id, user_id, group_id, scope_type, message_id, seq, nickname, normalized_text, image_meta, created_at
                FROM direct_message_logs
                WHERE 1 = 1
            `
            if (options.userId) {
                query += ' AND user_id = ?'
                params.push(String(options.userId))
            }
            if (options.scopeType) {
                query += ' AND scope_type = ?'
                params.push(String(options.scopeType))
            }
            const q = String(options.query || '').trim()
            if (q) {
                const like = `%${escapeLikePattern(q)}%`
                query += " AND (normalized_text LIKE ? ESCAPE '\\' OR nickname LIKE ? ESCAPE '\\' OR user_id LIKE ? ESCAPE '\\' OR group_id LIKE ? ESCAPE '\\')"
                params.push(like, like, like, like)
            }
            query = appendLimitClause(`${query} ORDER BY id DESC`, params, options.limit, 60, 300)
            this.db.all(query, params, (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.reverse().map(row => ({
                    ...row,
                    userId: row.user_id,
                    groupId: row.group_id || '',
                    scopeType: row.scope_type,
                    messageId: row.message_id,
                    seq: row.seq || '',
                    imageMeta: parseJsonArray(row.image_meta)
                })))
            })
        })
    }

    saveOutboundForwardMessage(record = {}) {
        return new Promise((resolve, reject) => {
            const groupId = String(record.groupId || '').trim()
            const messageId = String(record.messageId || '').trim()
            const nodesJson = typeof record.nodesJson === 'string'
                ? record.nodesJson
                : JSON.stringify(record.nodes || [])
            if (!groupId || !messageId || !nodesJson || nodesJson === '[]') {
                resolve(false)
                return
            }
            this.db.run(`
                INSERT INTO outbound_forward_messages
                    (group_id, message_id, nodes_json, normalized_text, image_meta, created_at)
                VALUES (?, ?, ?, ?, ?, ?)
                ON CONFLICT(group_id, message_id) DO UPDATE SET
                    nodes_json = excluded.nodes_json,
                    normalized_text = excluded.normalized_text,
                    image_meta = excluded.image_meta
            `, [
                groupId,
                messageId,
                nodesJson,
                String(record.normalizedText || ''),
                JSON.stringify(record.imageMeta || []),
                record.createdAt || getDBTimestamp()
            ], err => {
                if (err) reject(err)
                else resolve(true)
            })
        })
    }

    saveOutboundDeliveryState(record = {}) {
        return new Promise((resolve, reject) => {
            const deliveryKey = String(record.deliveryKey || '').trim()
            const status = String(record.status || '').trim()
            if (!deliveryKey || !status) {
                resolve(false)
                return
            }
            let resultJson = ''
            if (record.result !== undefined) {
                try {
                    resultJson = JSON.stringify(record.result)
                    if (resultJson.length > 20000) resultJson = ''
                } catch {
                    resultJson = ''
                }
            }
            const now = Number(record.updatedAt) || Date.now()
            const createdAt = Number(record.createdAt) || now
            const expiresAt = Number(record.expiresAt) || (now + 30 * 60 * 1000)
            this.db.run(`
                INSERT INTO outbound_delivery_states
                    (delivery_key, status, result_json, error, created_at, updated_at, expires_at)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(delivery_key) DO UPDATE SET
                    status = excluded.status,
                    result_json = excluded.result_json,
                    error = excluded.error,
                    updated_at = excluded.updated_at,
                    expires_at = excluded.expires_at
            `, [
                deliveryKey,
                status,
                resultJson,
                String(record.error || '').slice(0, 2000),
                createdAt,
                now,
                expiresAt
            ], err => {
                if (err) reject(err)
                else resolve(true)
            })
        })
    }

    getOutboundDeliveryState(deliveryKey = '') {
        return new Promise((resolve, reject) => {
            const normalizedKey = String(deliveryKey || '').trim()
            if (!normalizedKey) {
                resolve(null)
                return
            }
            this.db.get(`
                SELECT delivery_key, status, result_json, error, created_at, updated_at, expires_at
                FROM outbound_delivery_states
                WHERE delivery_key = ?
            `, [normalizedKey], (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                if (!row) {
                    resolve(null)
                    return
                }
                if (Number(row.expires_at) > 0 && Number(row.expires_at) <= Date.now()) {
                    this.db.run('DELETE FROM outbound_delivery_states WHERE delivery_key = ?', [normalizedKey], () => resolve(null))
                    return
                }
                let result
                if (row.result_json) {
                    try { result = JSON.parse(row.result_json) } catch { result = undefined }
                }
                resolve({
                    deliveryKey: row.delivery_key,
                    status: row.status,
                    result,
                    error: row.error || '',
                    createdAt: Number(row.created_at) || 0,
                    updatedAt: Number(row.updated_at) || 0,
                    expiresAt: Number(row.expires_at) || 0
                })
            })
        })
    }

    purgeExpiredOutboundDeliveryStates(limit = 500) {
        return new Promise((resolve, reject) => {
            const safeLimit = Math.max(1, Math.min(5000, Math.floor(Number(limit) || 500)))
            this.db.run(`
                DELETE FROM outbound_delivery_states
                WHERE rowid IN (
                    SELECT rowid FROM outbound_delivery_states
                    WHERE expires_at <= ?
                    ORDER BY expires_at ASC
                    LIMIT ?
                )
            `, [Date.now(), safeLimit], function(err) {
                if (err) reject(err)
                else resolve(this.changes || 0)
            })
        })
    }

    getOutboundForwardMessage({ groupId = '', messageId = '' } = {}) {
        return new Promise((resolve, reject) => {
            const normalizedMessageId = String(messageId || '').trim()
            if (!normalizedMessageId) {
                resolve(null)
                return
            }
            const params = [normalizedMessageId]
            let query = `
                SELECT group_id, message_id, nodes_json, normalized_text, image_meta, created_at
                FROM outbound_forward_messages
                WHERE message_id = ?
            `
            if (groupId) {
                query += ' AND group_id = ?'
                params.push(String(groupId))
            }
            query += ' ORDER BY id DESC LIMIT 1'
            this.db.get(query, params, (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(row || null)
            })
        })
    }

    getLatestOutboundForwardMessage({ groupId = '', maxAgeSeconds = 900 } = {}) {
        return new Promise((resolve, reject) => {
            const normalizedGroupId = String(groupId || '').trim()
            if (!normalizedGroupId) {
                resolve(null)
                return
            }
            const age = Number(maxAgeSeconds)
            const cutoff = Number.isFinite(age) && age > 0
                ? new Date(Date.now() - age * 1000).toISOString().replace('T', ' ').replace(/\.\d{3}Z$/, '')
                : null
            const params = [normalizedGroupId]
            let query = `
                SELECT group_id, message_id, nodes_json, normalized_text, image_meta, created_at
                FROM outbound_forward_messages
                WHERE group_id = ?
            `
            if (cutoff) {
                query += ' AND created_at >= ?'
                params.push(cutoff)
            }
            query += ' ORDER BY id DESC LIMIT 1'
            this.db.get(query, params, (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(row || null)
            })
        })
    }

    updateGroupMessageImageSummary(groupId, messageId, imageSummary) {
        return new Promise((resolve, reject) => {
            const summary = String(imageSummary || '').trim()
            if (!groupId || !messageId || !summary) {
                resolve(false)
                return
            }
            const group = String(groupId)
            const message = String(messageId)
            this.db.get(`
                SELECT id
                FROM group_message_logs
                WHERE group_id = ?
                  AND (message_id = ? OR message_id LIKE ? ESCAPE '\\')
                  AND image_meta IS NOT NULL
                  AND image_meta != '[]'
                ORDER BY CASE WHEN message_id = ? THEN 0 ELSE 1 END, id ASC
                LIMIT 1
            `, [group, message, `${escapeLikePattern(message)}:part:%`, message], (findErr, row) => {
                if (findErr) {
                    reject(findErr)
                    return
                }
                if (!row?.id) {
                    resolve(false)
                    return
                }
                this.db.run(`UPDATE group_message_logs SET image_summary = ? WHERE id = ?`, [summary, row.id], function(updateErr) {
                    if (updateErr) {
                        reject(updateErr)
                        return
                    }
                    resolve((this.changes || 0) > 0)
                })
            })
        }).then(async updated => {
            if (!updated) return false
            const row = await new Promise((resolve, reject) => {
                this.db.get(`
                    SELECT id, group_id, message_id, seq, user_id, nickname, normalized_text, image_meta, image_summary, is_command, is_bot, created_at
                    FROM group_message_logs
                    WHERE group_id = ? AND (message_id = ? OR message_id LIKE ? ESCAPE '\\')
                    ORDER BY CASE WHEN message_id = ? THEN 0 ELSE 1 END, id ASC
                    LIMIT 1
                `, [String(groupId), String(messageId), `${escapeLikePattern(messageId)}:part:%`, String(messageId)], (err, result) => {
                    if (err) reject(err)
                    else resolve(result ? normalizeGroupMessageRow(result) : null)
                })
            })
            if (row) queueGroupMessageVectorIndex(row)
            return true
        })
    }

    getRecentGroupMessageLogs(groupId, limit = 60, options = {}) {
        return new Promise((resolve, reject) => {
            const params = [String(groupId)]
            let query = `
                SELECT id, group_id, message_id, seq, user_id, nickname, normalized_text, image_meta, image_summary, is_command, is_bot, created_at
                FROM group_message_logs
                WHERE group_id = ?
            `
            if (options.excludeCommands === true) {
                query += ' AND is_command = 0'
            }
            query = appendLimitClause(`${query} ORDER BY id DESC`, params, limit, 60)

            this.db.all(query, params, (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                const normalized = rows.reverse().map(normalizeGroupMessageRow)
                resolve(normalized)
            })
        })
    }

    getGroupMessageLogs(options = {}) {
        return new Promise((resolve, reject) => {
            const params = []
            let query = `
                SELECT id, group_id, message_id, seq, user_id, nickname, normalized_text, image_meta, image_summary, is_command, is_bot, created_at
                FROM group_message_logs
                WHERE 1 = 1
            `

            const groupIds = Array.isArray(options.groupIds)
                ? [...new Set(options.groupIds.map(id => String(id)).filter(Boolean))]
                : []
            if (options.groupId) {
                query += ' AND group_id = ?'
                params.push(String(options.groupId))
            } else if (groupIds.length > 0) {
                query += ` AND group_id IN (${groupIds.map(() => '?').join(',')})`
                params.push(...groupIds)
            }

            if (options.excludeGroupId) {
                query += ' AND group_id != ?'
                params.push(String(options.excludeGroupId))
            }

            if (options.userId) {
                query += ' AND user_id = ?'
                params.push(String(options.userId))
            }

            const sinceHours = Math.min(Math.max(Math.floor(Number(options.sinceHours) || 0), 0), 168)
            if (sinceHours > 0) {
                query += ' AND created_at >= datetime(\'now\', ?)'
                params.push(`-${sinceHours} hours`)
            }

            if (options.excludeCommands === true) {
                query += ' AND is_command = 0'
            }

            const q = String(options.query || '').trim()
            if (q) {
                const like = `%${escapeLikePattern(q)}%`
                query += " AND (normalized_text LIKE ? ESCAPE '\\' OR image_summary LIKE ? ESCAPE '\\' OR nickname LIKE ? ESCAPE '\\' OR user_id LIKE ? ESCAPE '\\' OR group_id LIKE ? ESCAPE '\\')"
                params.push(like, like, like, like, like)
            }

            query = appendLimitClause(`${query} ORDER BY id DESC`, params, options.limit, 60, 300)
            const offset = Math.max(0, Math.floor(Number(options.offset) || 0))
            if (offset > 0) {
                query += ' OFFSET ?'
                params.push(offset)
            }

            this.db.all(query, params, (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.reverse().map(normalizeGroupMessageRow))
            })
        })
    }

    countGroupMessageLogs(options = {}) {
        return new Promise((resolve, reject) => {
            const params = []
            let query = 'SELECT COUNT(*) AS count FROM group_message_logs WHERE 1 = 1'

            const groupIds = Array.isArray(options.groupIds)
                ? [...new Set(options.groupIds.map(id => String(id)).filter(Boolean))]
                : []
            if (options.groupId) {
                query += ' AND group_id = ?'
                params.push(String(options.groupId))
            } else if (groupIds.length > 0) {
                query += ` AND group_id IN (${groupIds.map(() => '?').join(',')})`
                params.push(...groupIds)
            }

            if (options.excludeGroupId) {
                query += ' AND group_id != ?'
                params.push(String(options.excludeGroupId))
            }
            if (options.userId) {
                query += ' AND user_id = ?'
                params.push(String(options.userId))
            }
            if (options.startAt) {
                query += ' AND created_at >= ?'
                params.push(String(options.startAt))
            }
            if (options.endAt) {
                query += ' AND created_at <= ?'
                params.push(String(options.endAt))
            }
            if (options.startAfterId) {
                query += ' AND id > ?'
                params.push(Number(options.startAfterId) || 0)
            }
            if (options.excludeMessageId) {
                query += " AND (message_id IS NULL OR (message_id != ? AND message_id NOT LIKE ? ESCAPE '\\'))"
                const messageId = String(options.excludeMessageId)
                params.push(messageId, `${escapeLikePattern(messageId)}:part:%`)
            }
            if (options.excludeCommands === true) {
                query += ' AND is_command = 0'
            }

            const q = String(options.query || '').trim()
            if (q) {
                const like = `%${escapeLikePattern(q)}%`
                query += " AND (normalized_text LIKE ? ESCAPE '\\' OR image_summary LIKE ? ESCAPE '\\' OR nickname LIKE ? ESCAPE '\\' OR user_id LIKE ? ESCAPE '\\' OR group_id LIKE ? ESCAPE '\\')"
                params.push(like, like, like, like, like)
            }

            this.db.get(query, params, (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(row?.count || 0)
            })
        })
    }

    getGroupMessageLogsByTimeRange(options = {}) {
        return new Promise((resolve, reject) => {
            const params = []
            let query = `
                SELECT id, group_id, message_id, seq, user_id, nickname, normalized_text, image_meta, image_summary, is_command, is_bot, created_at
                FROM group_message_logs
                WHERE 1 = 1
            `

            const groupIds = Array.isArray(options.groupIds)
                ? [...new Set(options.groupIds.map(id => String(id)).filter(Boolean))]
                : []
            if (options.groupId) {
                query += ' AND group_id = ?'
                params.push(String(options.groupId))
            } else if (groupIds.length > 0) {
                query += ` AND group_id IN (${groupIds.map(() => '?').join(',')})`
                params.push(...groupIds)
            }

            if (options.excludeGroupId) {
                query += ' AND group_id != ?'
                params.push(String(options.excludeGroupId))
            }
            if (options.userId) {
                query += ' AND user_id = ?'
                params.push(String(options.userId))
            }
            if (options.startAt) {
                query += ' AND created_at >= ?'
                params.push(String(options.startAt))
            }
            if (options.endAt) {
                query += ' AND created_at <= ?'
                params.push(String(options.endAt))
            }
            if (options.startAfterId) {
                query += ' AND id > ?'
                params.push(Number(options.startAfterId) || 0)
            }
            if (options.excludeMessageId) {
                query += " AND (message_id IS NULL OR (message_id != ? AND message_id NOT LIKE ? ESCAPE '\\'))"
                const messageId = String(options.excludeMessageId)
                params.push(messageId, `${escapeLikePattern(messageId)}:part:%`)
            }
            if (options.excludeCommands === true) {
                query += ' AND is_command = 0'
            }

            const q = String(options.query || '').trim()
            if (q) {
                const like = `%${escapeLikePattern(q)}%`
                query += " AND (normalized_text LIKE ? ESCAPE '\\' OR image_summary LIKE ? ESCAPE '\\' OR nickname LIKE ? ESCAPE '\\' OR user_id LIKE ? ESCAPE '\\' OR group_id LIKE ? ESCAPE '\\')"
                params.push(like, like, like, like, like)
            }

            query += ' ORDER BY created_at ASC, id ASC'
            query = appendLimitClause(query, params, options.limit, 300, 2000)
            const offset = Math.max(0, Math.floor(Number(options.offset) || 0))
            if (offset > 0) {
                query += ' OFFSET ?'
                params.push(offset)
            }

            this.db.all(query, params, (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(normalizeGroupMessageRow))
            })
        })
    }

    getLastGroupMessageByUser(groupId, userId, options = {}) {
        return new Promise((resolve, reject) => {
            const params = [String(groupId), String(userId)]
            let query = `
                SELECT id, group_id, message_id, seq, user_id, nickname, normalized_text, image_meta, image_summary, is_command, is_bot, created_at
                FROM group_message_logs
                WHERE group_id = ?
                  AND user_id = ?
            `
            if (options.excludeMessageId) {
                query += " AND (message_id IS NULL OR (message_id != ? AND message_id NOT LIKE ? ESCAPE '\\'))"
                const messageId = String(options.excludeMessageId)
                params.push(messageId, `${escapeLikePattern(messageId)}:part:%`)
            }
            if (options.beforeId) {
                query += ' AND id < ?'
                params.push(Number(options.beforeId) || 0)
            }
            if (options.beforeCreatedAt) {
                query += ' AND created_at <= ?'
                params.push(String(options.beforeCreatedAt))
            }
            if (options.excludeCommands === true) {
                query += ' AND is_command = 0'
            }
            query += ' ORDER BY id DESC LIMIT 1'

            this.db.get(query, params, (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(row ? normalizeGroupMessageRow(row) : null)
            })
        })
    }

    getGroupMessageLogGroups(options = {}) {
        return new Promise((resolve, reject) => {
            const params = []
            let query = `
                SELECT
                    group_id,
                    COUNT(*) AS message_count,
                    COUNT(DISTINCT user_id) AS user_count,
                    MAX(created_at) AS last_message_at
                FROM group_message_logs
                WHERE 1 = 1
            `

            if (options.excludeCommands === true) {
                query += ' AND is_command = 0'
            }

            const q = String(options.query || '').trim()
            if (q) {
                query += " AND group_id LIKE ? ESCAPE '\\'"
                params.push(`%${escapeLikePattern(q)}%`)
            }

            query = appendLimitClause(`${query} GROUP BY group_id ORDER BY last_message_at DESC`, params, options.limit, 120, 500)

            this.db.all(query, params, (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    groupId: row.group_id,
                    messageCount: row.message_count || 0,
                    userCount: row.user_count || 0,
                    lastMessageAt: row.last_message_at || ''
                })))
            })
        })
    }

    saveGroupMemberAlias(record) {
        return new Promise((resolve, reject) => {
            const updatedAt = getDBTimestamp()
            this.db.run(`
                INSERT INTO group_member_aliases
                    (group_id, target_user_id, alias, source_user_id, source_nickname, note, is_joke, confidence, created_at, updated_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(group_id, target_user_id, alias) DO UPDATE SET
                    source_user_id = excluded.source_user_id,
                    source_nickname = excluded.source_nickname,
                    note = excluded.note,
                    is_joke = excluded.is_joke,
                    confidence = excluded.confidence,
                    updated_at = excluded.updated_at
            `, [
                String(record.groupId),
                String(record.targetUserId),
                String(record.alias || '').trim(),
                record.sourceUserId ? String(record.sourceUserId) : '',
                record.sourceNickname || '',
                record.note || '',
                record.isJoke ? 1 : 0,
                Number(record.confidence) || 0.6,
                updatedAt,
                updatedAt
            ], function(err) {
                if (err) {
                    reject(err)
                    return
                }
                resolve(this.changes || 0)
            })
        })
    }

    getGroupMemberAliases(groupId, targetUserIds = [], options = {}) {
        return new Promise((resolve, reject) => {
            const params = [String(groupId)]
            let query = `
                SELECT group_id, target_user_id, alias, source_user_id, source_nickname, note, is_joke, confidence, created_at, updated_at
                FROM group_member_aliases
                WHERE group_id = ?
            `
            const ids = Array.isArray(targetUserIds)
                ? [...new Set(targetUserIds.map(id => String(id)).filter(Boolean))]
                : (targetUserIds ? [String(targetUserIds)] : [])
            if (ids.length > 0) {
                query += ` AND target_user_id IN (${ids.map(() => '?').join(',')})`
                params.push(...ids)
            }
            query += ' ORDER BY updated_at DESC, id DESC LIMIT ?'
            params.push(Math.min(Math.max(Number(options.limit) || 50, 1), 200))

            this.db.all(query, params, (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    groupId: row.group_id,
                    targetUserId: row.target_user_id,
                    alias: row.alias,
                    sourceUserId: row.source_user_id,
                    sourceNickname: row.source_nickname,
                    note: row.note,
                    isJoke: row.is_joke === 1,
                    confidence: row.confidence,
                    createdAt: row.created_at,
                    updatedAt: row.updated_at
                })))
            })
        })
    }

    findGroupMemberAliases(groupId, query = '', options = {}) {
        return new Promise((resolve, reject) => {
            const params = [String(groupId)]
            let sql = `
                SELECT group_id, target_user_id, alias, source_user_id, source_nickname, note, is_joke, confidence, created_at, updated_at
                FROM group_member_aliases
                WHERE group_id = ?
            `
            const q = String(query || '').trim()
            if (q) {
                const like = `%${escapeLikePattern(q)}%`
                sql += " AND (alias LIKE ? ESCAPE '\\' OR target_user_id LIKE ? ESCAPE '\\' OR source_user_id LIKE ? ESCAPE '\\' OR source_nickname LIKE ? ESCAPE '\\' OR note LIKE ? ESCAPE '\\')"
                params.push(like, like, like, like, like)
            }
            sql += ' ORDER BY updated_at DESC, id DESC LIMIT ?'
            params.push(Math.min(Math.max(Number(options.limit) || 50, 1), 200))

            this.db.all(sql, params, (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    groupId: row.group_id,
                    targetUserId: row.target_user_id,
                    alias: row.alias,
                    sourceUserId: row.source_user_id,
                    sourceNickname: row.source_nickname,
                    note: row.note,
                    isJoke: row.is_joke === 1,
                    confidence: row.confidence,
                    createdAt: row.created_at,
                    updatedAt: row.updated_at
                })))
            })
        })
    }

    clearConversationHistory(userId) {
        return new Promise((resolve, reject) => {
            const normalizedUserId = String(userId)
            this.db.run('DELETE FROM user_histories WHERE user_id = ?', [normalizedUserId], (err) => {
                if (err) {
                    reject(err)
                    return
                }
                queueDeleteVectorWhere({ source: 'user_history', user_id: normalizedUserId })
                resolve()
            })
        })
    }

    getUserMessageCount(userId) {
        return new Promise((resolve, reject) => {
            this.db.get(`SELECT COUNT(*) as count FROM user_histories WHERE user_id = ? AND ${SQL_EXCLUDE_DRAW_ONLY}`, [String(userId)], (err, row) => {
                if (err) reject(err)
                else resolve(row ? row.count : 0)
            })
        })
    }

    getTodayMessageCount(userId, dateStr) {
        return new Promise((resolve, reject) => {
            this.db.get(`SELECT COUNT(*) as count FROM user_histories WHERE user_id = ? AND date_str = ? AND ${SQL_EXCLUDE_DRAW_ONLY}`, [String(userId), dateStr], (err, row) => {
                if (err) reject(err)
                else resolve(row ? row.count : 0)
            })
        })
    }

    getUserProfile(userId) {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT info, last_updated FROM user_profiles WHERE user_id = ?', [String(userId)], (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(row ? { info: row.info, lastUpdated: row.last_updated } : null)
            })
        })
    }

    saveUserProfile(userId, info) {
        return new Promise((resolve, reject) => {
            const lastUpdated = getDBTimestamp()
            this.db.run(`
                INSERT INTO user_profiles (user_id, info, last_updated)
                VALUES (?, ?, ?)
                ON CONFLICT(user_id) DO UPDATE SET info = ?, last_updated = ?
            `, [String(userId), info, lastUpdated, info, lastUpdated], (err) => {
                if (err) reject(err)
                else {
                    queueUserProfileVectorIndex(userId, info, lastUpdated)
                    resolve()
                }
            })
        })
    }

    deleteUserProfile(userId) {
        return new Promise((resolve, reject) => {
            this.db.run('DELETE FROM user_profiles WHERE user_id = ?', [String(userId)], function(err) {
                if (err) {
                    reject(err)
                    return
                }
                if ((this.changes || 0) > 0) {
                    queueDeleteVectorWhere({ doc_key: `user_profile:${String(userId)}:profile` })
                }
                resolve(this.changes > 0)
            })
        })
    }

    createAgentTask(task = {}) {
        return new Promise((resolve, reject) => {
            const taskId = task.taskId || `agent_${Date.now()}_${Math.random().toString(36).slice(2, 10)}`
            const now = getDBTimestamp()
            const plan = normalizeAgentTaskPlan(task.plan || task.planJson || {}, task.objective)
            const row = {
                taskId,
                userId: String(task.userId || ''),
                groupId: task.groupId ? String(task.groupId) : '',
                objective: String(task.objective || '').trim(),
                status: task.status || 'active',
                riskLevel: task.riskLevel || 'low',
                summary: task.summary || '',
                lastObservation: task.lastObservation || '',
                plan,
                currentStepId: String(task.currentStepId || plan.currentStepId || ''),
                version: Math.max(1, Math.floor(Number(task.version) || 1)),
                sceneId: String(task.sceneId || ''),
                createdAt: now,
                updatedAt: now,
                completedAt: task.completedAt || ''
            }
            if (!row.userId || !row.objective) {
                reject(new Error('agent task requires userId and objective'))
                return
            }
            this.db.run(`
                INSERT INTO agent_tasks (task_id, user_id, group_id, objective, status, risk_level, summary, last_observation, plan_json, current_step_id, version, scene_id, created_at, updated_at, completed_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            `, [
                row.taskId,
                row.userId,
                row.groupId,
                row.objective,
                row.status,
                row.riskLevel,
                row.summary,
                row.lastObservation,
                JSON.stringify(row.plan),
                row.currentStepId,
                row.version,
                row.sceneId,
                row.createdAt,
                row.updatedAt,
                row.completedAt || null
            ], (err) => {
                if (err) reject(err)
                else resolve(row)
            })
        })
    }

    updateAgentTask(taskId, updates = {}, options = {}) {
        return new Promise((resolve, reject) => {
            const allowed = {
                objective: 'objective',
                status: 'status',
                riskLevel: 'risk_level',
                summary: 'summary',
                lastObservation: 'last_observation',
                completedAt: 'completed_at',
                currentStepId: 'current_step_id',
                sceneId: 'scene_id'
            }
            const sets = []
            const params = []
            for (const [key, column] of Object.entries(allowed)) {
                if (!(key in updates)) continue
                sets.push(`${column} = ?`)
                params.push(updates[key] === '' ? null : String(updates[key]))
            }
            if ('plan' in updates || 'planJson' in updates) {
                const plan = normalizeAgentTaskPlan(updates.plan ?? updates.planJson, updates.objective)
                sets.push('plan_json = ?')
                params.push(JSON.stringify(plan))
                if (!('currentStepId' in updates)) {
                    sets.push('current_step_id = ?')
                    params.push(plan.currentStepId || null)
                }
            }
            sets.push('updated_at = ?')
            params.push(getDBTimestamp())
            sets.push('version = version + 1')
            params.push(String(taskId))
            let where = 'task_id = ?'
            if (options.expectedVersion !== undefined && options.expectedVersion !== null) {
                where += ' AND version = ?'
                params.push(Math.max(1, Math.floor(Number(options.expectedVersion) || 1)))
            }
            this.db.run(`UPDATE agent_tasks SET ${sets.join(', ')} WHERE ${where}`, params, function(err) {
                if (err) reject(err)
                else resolve(this.changes > 0)
            })
        })
    }

    addAgentStep(taskId, step = {}) {
        return new Promise((resolve, reject) => {
            const stepIndex = Math.max(1, Math.floor(Number(step.stepIndex) || 1))
            this.db.run(`
                INSERT INTO agent_steps (task_id, step_index, step_type, tool_name, tool_args, status, content, created_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            `, [
                String(taskId),
                stepIndex,
                String(step.stepType || 'observation'),
                step.toolName ? String(step.toolName) : '',
                step.toolArgs ? JSON.stringify(step.toolArgs) : '',
                String(step.status || 'ok'),
                String(step.content || ''),
                getDBTimestamp()
            ], function(err) {
                if (err) reject(err)
                else resolve(this.lastID)
            })
        })
    }

    normalizeAgentTaskRow(row, steps = []) {
        if (!row) return null
        const plan = normalizeAgentTaskPlan(row.plan_json || {}, row.objective)
        return {
            taskId: row.task_id,
            userId: row.user_id,
            groupId: row.group_id || '',
            objective: row.objective,
            status: row.status,
            riskLevel: row.risk_level || 'low',
            summary: row.summary || '',
            lastObservation: row.last_observation || '',
            plan,
            currentStepId: row.current_step_id || plan.currentStepId || '',
            version: Math.max(1, Math.floor(Number(row.version) || 1)),
            sceneId: row.scene_id || '',
            createdAt: row.created_at,
            updatedAt: row.updated_at,
            completedAt: row.completed_at || '',
            steps
        }
    }

    normalizeAgentStepRow(row) {
        let toolArgs = {}
        try { toolArgs = row.tool_args ? JSON.parse(row.tool_args) : {} } catch { toolArgs = {} }
        return {
            id: row.id,
            taskId: row.task_id,
            stepIndex: row.step_index,
            stepType: row.step_type,
            toolName: row.tool_name || '',
            toolArgs,
            status: row.status,
            content: row.content || '',
            createdAt: row.created_at
        }
    }

    getAgentTask(taskId, options = {}) {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT * FROM agent_tasks WHERE task_id = ?', [String(taskId)], (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                if (!row) {
                    resolve(null)
                    return
                }
                if (options.withSteps === false) {
                    resolve(this.normalizeAgentTaskRow(row))
                    return
                }
                this.db.all('SELECT * FROM agent_steps WHERE task_id = ? ORDER BY step_index ASC, id ASC', [String(taskId)], (stepErr, stepRows) => {
                    if (stepErr) {
                        reject(stepErr)
                        return
                    }
                    resolve(this.normalizeAgentTaskRow(row, stepRows.map(step => this.normalizeAgentStepRow(step))))
                })
            })
        })
    }

    getActiveAgentTask(userId, groupId = '') {
        return new Promise((resolve, reject) => {
            const userIdStr = String(userId || '')
            const groupIdStr = groupId ? String(groupId) : ''
            const params = [userIdStr]
            let sql = `
                SELECT *
                FROM agent_tasks
                WHERE user_id = ?
                  AND status IN ('active', 'waiting')
            `
            if (groupIdStr) {
                sql += ' AND group_id = ?'
                params.push(groupIdStr)
            }
            sql += ' ORDER BY updated_at DESC, rowid DESC LIMIT 1'
            this.db.get(sql, params, (err, row) => {
                if (err) reject(err)
                else resolve(this.normalizeAgentTaskRow(row))
            })
        })
    }

    getRecentAgentTasks(userId, options = {}) {
        return new Promise((resolve, reject) => {
            const limit = Math.min(Math.max(Number(options.limit) || 5, 1), 20)
            const params = [String(userId || '')]
            const where = ['user_id = ?']
            if (options.groupId !== undefined && options.groupId !== null) {
                where.push('group_id = ?')
                params.push(options.groupId ? String(options.groupId) : '')
            }
            const statuses = Array.isArray(options.statuses)
                ? options.statuses.map(status => String(status || '').trim()).filter(Boolean).slice(0, 8)
                : []
            if (statuses.length > 0) {
                where.push(`status IN (${statuses.map(() => '?').join(', ')})`)
                params.push(...statuses)
            }
            params.push(limit)
            this.db.all(`
                SELECT *
                FROM agent_tasks
                WHERE ${where.join(' AND ')}
                ORDER BY updated_at DESC, rowid DESC
                LIMIT ?
            `, params, (err, rows) => {
                if (err) reject(err)
                else resolve(rows.map(row => this.normalizeAgentTaskRow(row)))
            })
        })
    }

    cancelActiveAgentTask(userId, groupId = '', reason = '用户取消') {
        return new Promise((resolve, reject) => {
            const userIdStr = String(userId || '')
            const groupIdStr = groupId ? String(groupId) : ''
            const now = getDBTimestamp()
            const params = [String(reason || '用户取消'), now, now, userIdStr]
            let sql = `
                UPDATE agent_tasks
                SET status = 'cancelled', summary = ?, completed_at = ?, updated_at = ?
                WHERE task_id = (
                    SELECT task_id
                    FROM agent_tasks
                    WHERE user_id = ?
                      AND status IN ('active', 'waiting')
            `
            if (groupIdStr) {
                sql += ' AND group_id = ?'
                params.push(groupIdStr)
            }
            sql += ' ORDER BY updated_at DESC LIMIT 1)'
            this.db.run(sql, params, function(err) {
                if (err) reject(err)
                else resolve(this.changes > 0)
            })
        })
    }

    cancelAgentTask(taskId, reason = '用户取消') {
        return new Promise((resolve, reject) => {
            const now = getDBTimestamp()
            this.db.run(`
                UPDATE agent_tasks
                SET status = 'cancelled', summary = ?, last_observation = ?, completed_at = ?, updated_at = ?, version = version + 1
                WHERE task_id = ? AND status IN ('active', 'waiting')
            `, [String(reason || '用户取消'), String(reason || '用户取消'), now, now, String(taskId || '')], function(err) {
                if (err) reject(err)
                else resolve(this.changes > 0)
            })
        })
    }

    getAllUserIds() {
        return new Promise((resolve, reject) => {
            this.db.all(`SELECT DISTINCT user_id FROM user_histories WHERE ${SQL_EXCLUDE_DRAW_ONLY}`, [], (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => row.user_id))
            })
        })
    }

    getVectorSourceCounts() {
        const one = (sql, params = []) => new Promise((resolve, reject) => {
            this.db.get(sql, params, (err, row) => {
                if (err) reject(err)
                else resolve(row || {})
            })
        })
        return Promise.all([
            one('SELECT COUNT(*) AS count, COALESCE(MAX(id), 0) AS max_id FROM user_histories'),
            one('SELECT COUNT(*) AS count, COALESCE(MAX(id), 0) AS max_id FROM group_message_logs'),
            one('SELECT COUNT(*) AS count, COALESCE(MAX(id), 0) AS max_id FROM memory_checkpoints'),
            one('SELECT COUNT(*) AS count, COALESCE(MAX(id), 0) AS max_id FROM summary_cache'),
            one('SELECT COUNT(*) AS count FROM user_profiles')
        ]).then(([history, groupLogs, checkpoints, summaries, profiles]) => ({
            user_histories: { count: history.count || 0, maxId: history.max_id || 0 },
            group_message_logs: { count: groupLogs.count || 0, maxId: groupLogs.max_id || 0 },
            memory_checkpoints: { count: checkpoints.count || 0, maxId: checkpoints.max_id || 0 },
            summary_cache: { count: summaries.count || 0, maxId: summaries.max_id || 0 },
            user_profiles: { count: profiles.count || 0, maxId: 0 }
        }))
    }

    getVectorHistoryRowsAfter(lastId = 0, limit = 200) {
        return new Promise((resolve, reject) => {
            this.db.all(`
                SELECT id, user_id, role, parts, meta, date_str, created_at
                FROM user_histories
                WHERE id > ?
                ORDER BY id ASC
                LIMIT ?
            `, [Math.max(0, Number(lastId) || 0), Math.max(1, Number(limit) || 200)], (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    id: row.id,
                    user_id: row.user_id,
                    role: row.role,
                    parts: (() => {
                        try { return JSON.parse(row.parts || '[]') } catch { return [] }
                    })(),
                    meta: parseJsonObject(row.meta),
                    date_str: row.date_str,
                    created_at: row.created_at
                })))
            })
        })
    }

    getVectorHistoryRowsByUserDate(userId, dateStr) {
        return new Promise((resolve, reject) => {
            this.db.all(`
                SELECT id, user_id, role, parts, meta, date_str, created_at
                FROM user_histories
                WHERE user_id = ? AND date_str = ?
                ORDER BY id ASC
            `, [String(userId), dateStr], (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    id: row.id,
                    user_id: row.user_id,
                    role: row.role,
                    parts: (() => {
                        try { return JSON.parse(row.parts || '[]') } catch { return [] }
                    })(),
                    meta: parseJsonObject(row.meta),
                    date_str: row.date_str,
                    created_at: row.created_at
                })))
            })
        })
    }

    getVectorGroupMessageRowsAfter(lastId = 0, limit = 200) {
        return new Promise((resolve, reject) => {
            this.db.all(`
                SELECT id, group_id, message_id, seq, user_id, nickname, normalized_text, image_meta, image_summary, is_command, is_bot, created_at
                FROM group_message_logs
                WHERE id > ?
                ORDER BY id ASC
                LIMIT ?
            `, [Math.max(0, Number(lastId) || 0), Math.max(1, Number(limit) || 200)], (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(normalizeGroupMessageRow))
            })
        })
    }

    getVectorCheckpointRowsAfter(lastId = 0, limit = 100) {
        return new Promise((resolve, reject) => {
            this.db.all(`
                SELECT id, user_id, content, date_str, message_count, checkpoint_type, created_at
                FROM memory_checkpoints
                WHERE id > ?
                ORDER BY id ASC
                LIMIT ?
            `, [Math.max(0, Number(lastId) || 0), Math.max(1, Number(limit) || 100)], (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    id: row.id,
                    user_id: row.user_id,
                    content: row.content,
                    date_str: row.date_str,
                    message_count: row.message_count,
                    checkpoint_type: row.checkpoint_type,
                    created_at: row.created_at
                })))
            })
        })
    }

    getVectorSummaryRowsAfter(lastId = 0, limit = 100) {
        return new Promise((resolve, reject) => {
            this.db.all(`
                SELECT id, user_id, content, date_str, base_checkpoint_date, created_at
                FROM summary_cache
                WHERE id > ?
                ORDER BY id ASC
                LIMIT ?
            `, [Math.max(0, Number(lastId) || 0), Math.max(1, Number(limit) || 100)], (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    id: row.id,
                    user_id: row.user_id,
                    content: row.content,
                    date_str: row.date_str,
                    base_checkpoint_date: row.base_checkpoint_date,
                    created_at: row.created_at
                })))
            })
        })
    }

    getVectorProfileRows() {
        return new Promise((resolve, reject) => {
            this.db.all(`
                SELECT user_id, info, last_updated
                FROM user_profiles
                ORDER BY user_id ASC
            `, [], (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    user_id: row.user_id,
                    info: row.info,
                    last_updated: row.last_updated
                })))
            })
        })
    }

    getConversationHistoryByDateRange(userId, startDate, endDate) {
        return new Promise((resolve, reject) => {
            const userIdStr = String(userId)
            let query = 'SELECT role, parts, meta, date_str FROM user_histories WHERE user_id = ?'
            const params = [userIdStr]

            if (startDate) {
                query += ' AND date_str > ?'
                params.push(startDate)
            }
            if (endDate) {
                query += ' AND date_str <= ?'
                params.push(endDate)
            }

            query += ' ORDER BY id ASC'

            this.db.all(query, params, (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => ({
                    role: row.role,
                    parts: JSON.parse(row.parts),
                    meta: parseJsonObject(row.meta),
                    date_str: row.date_str
                })).filter(row => !isContextExcludedTurn(row.meta)))
            })
        })
    }

    getConversationHistoryByDate(userId, dateStr) {
        return new Promise((resolve, reject) => {
            this.db.all('SELECT role, parts, meta FROM user_histories WHERE user_id = ? AND date_str = ? ORDER BY id ASC',
                [String(userId), dateStr], (err, rows) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    resolve(rows.map(row => ({
                        role: row.role,
                        parts: JSON.parse(row.parts),
                        meta: parseJsonObject(row.meta)
                    })).filter(row => !isContextExcludedTurn(row.meta)))
                })
        })
    }

    getAllUserIdsByDateRange(startDate, endDate) {
        return new Promise((resolve, reject) => {
            let query = `SELECT DISTINCT user_id FROM user_histories WHERE ${SQL_EXCLUDE_DRAW_ONLY}`
            const params = []

            if (startDate) {
                query += ' AND date_str >= ?'
                params.push(startDate)
            }
            if (endDate) {
                query += ' AND date_str <= ?'
                params.push(endDate)
            }

            this.db.all(query, params, (err, rows) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(rows.map(row => row.user_id))
            })
        })
    }

    getDistinctDates(userId) {
        return new Promise((resolve, reject) => {
            this.db.all(`SELECT DISTINCT date_str FROM user_histories WHERE user_id = ? AND ${SQL_EXCLUDE_DRAW_ONLY} ORDER BY date_str ASC`,
                [String(userId)], (err, rows) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    resolve(rows.map(row => row.date_str))
                })
        })
    }

    getMigrationStatus() {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT json_migrated, migration_time FROM migration_status WHERE id = 1', (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(row || { json_migrated: false, migration_time: null })
            })
        })
    }

    setMigrationStatus(migrated) {
        return new Promise((resolve, reject) => {
            this.db.run(`
                UPDATE migration_status 
                SET json_migrated = ?, migration_time = CURRENT_TIMESTAMP 
                WHERE id = 1
            `, [migrated ? 1 : 0], (err) => {
                if (err) reject(err)
                else {
                    // 强制 WAL checkpoint 确保数据持久化到主数据库文件
                    this.db.run('PRAGMA wal_checkpoint(TRUNCATE)', (err) => {
                        if (err) reject(err)
                        else resolve()
                    })
                }
            })
        })
    }

    // ========== 全量锚点方法（对应 memory_checkpoints/用户_日期.txt） ==========

    saveCheckpoint(userId, content, dateStr, messageCount = 0, checkpointType = 'incremental') {
        return new Promise((resolve, reject) => {
            const createdAt = getDBTimestamp()
            this.db.run(`
                INSERT INTO memory_checkpoints (user_id, content, date_str, message_count, checkpoint_type, created_at)
                VALUES (?, ?, ?, ?, ?, ?)
                ON CONFLICT(user_id, date_str) DO UPDATE SET content = ?, message_count = ?, checkpoint_type = ?, created_at = ?
            `, [String(userId), content, dateStr, messageCount, checkpointType, createdAt, content, messageCount, checkpointType, createdAt], (err) => {
                if (err) reject(err)
                else {
                    queueSummaryVectorIndex(userId, content, dateStr, 'memory_checkpoint', { checkpointType })
                    resolve()
                }
            })
        })
    }

    getCheckpoint(userId, dateStr, checkpointType = null) {
        return new Promise((resolve, reject) => {
            let query = 'SELECT content, message_count, checkpoint_type, created_at FROM memory_checkpoints WHERE user_id = ? AND date_str = ?'
            let params = [String(userId), dateStr]
            if (checkpointType) {
                query += ' AND checkpoint_type = ?'
                params.push(checkpointType)
            }
            this.db.get(query, params, (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(row ? { content: row.content, messageCount: row.message_count, checkpointType: row.checkpoint_type, createdAt: row.created_at } : null)
            })
        })
    }

    getLatestCheckpoint(userId) {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT content, date_str, message_count, created_at, checkpoint_type FROM memory_checkpoints WHERE user_id = ? ORDER BY date_str DESC LIMIT 1',
                [String(userId)], (err, row) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    resolve(row ? { content: row.content, dateStr: row.date_str, messageCount: row.message_count, createdAt: row.created_at, checkpointType: row.checkpoint_type } : null)
                })
        })
    }

    getLatestFullCheckpoint(userId) {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT content, date_str, message_count, created_at FROM memory_checkpoints WHERE user_id = ? AND checkpoint_type = ? ORDER BY date_str DESC LIMIT 1',
                [String(userId), 'full'], (err, row) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    resolve(row ? { content: row.content, dateStr: row.date_str, messageCount: row.message_count, createdAt: row.created_at } : null)
                })
        })
    }

    getFullCheckpointByDate(userId, dateStr) {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT content, date_str, message_count, created_at FROM memory_checkpoints WHERE user_id = ? AND date_str = ? AND checkpoint_type = ?',
                [String(userId), dateStr, 'full'], (err, row) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    resolve(row ? { content: row.content, dateStr: row.date_str, messageCount: row.message_count, createdAt: row.created_at } : null)
                })
        })
    }

    getAllCheckpoints(userId) {
        return new Promise((resolve, reject) => {
            this.db.all('SELECT content, date_str, created_at, checkpoint_type FROM memory_checkpoints WHERE user_id = ? ORDER BY date_str ASC',
                [String(userId)], (err, rows) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    resolve(rows.map(row => ({
                        content: row.content,
                        dateStr: row.date_str,
                        createdAt: row.created_at,
                        checkpointType: row.checkpoint_type
                    })))
                })
        })
    }

    deleteCheckpoint(userId, dateStr) {
        return new Promise((resolve, reject) => {
            this.db.run('DELETE FROM memory_checkpoints WHERE user_id = ? AND date_str = ?',
                [String(userId), dateStr], (err) => {
                    if (err) reject(err)
                    else {
                        queueDeleteVectorWhere({ doc_key: `memory_checkpoint:${String(userId)}:${dateStr}:memory_checkpoint:full` })
                        queueDeleteVectorWhere({ doc_key: `memory_checkpoint:${String(userId)}:${dateStr}:memory_checkpoint:incremental` })
                        queueDeleteVectorWhere({ doc_key: `memory_checkpoint:${String(userId)}:${dateStr}:memory_checkpoint:default` })
                        resolve()
                    }
                })
        })
    }

    // ========== 增量锚点方法（对应 summary_cache/日期/用户.txt） ==========

    saveSummaryCache(userId, content, dateStr, baseCheckpointDate = null) {
        return new Promise((resolve, reject) => {
            const createdAt = getDBTimestamp()
            this.db.run(`
                INSERT INTO summary_cache (user_id, content, date_str, base_checkpoint_date, created_at)
                VALUES (?, ?, ?, ?, ?)
                ON CONFLICT(user_id, date_str) DO UPDATE SET content = ?, base_checkpoint_date = ?, created_at = ?
            `, [String(userId), content, dateStr, baseCheckpointDate, createdAt, content, baseCheckpointDate, createdAt], (err) => {
                if (err) reject(err)
                else {
                    queueSummaryVectorIndex(userId, content, dateStr, 'summary_cache', { baseCheckpointDate })
                    resolve()
                }
            })
        })
    }

    getSummaryCache(userId, dateStr) {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT content, created_at, base_checkpoint_date FROM summary_cache WHERE user_id = ? AND date_str = ?',
                [String(userId), dateStr], (err, row) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    resolve(row ? { content: row.content, createdAt: row.created_at, baseCheckpointDate: row.base_checkpoint_date } : null)
                })
        })
    }

    getLatestSummaryCache(userId) {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT content, date_str, created_at, base_checkpoint_date FROM summary_cache WHERE user_id = ? ORDER BY date_str DESC LIMIT 1',
                [String(userId)], (err, row) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    resolve(row ? { content: row.content, dateStr: row.date_str, createdAt: row.created_at, baseCheckpointDate: row.base_checkpoint_date } : null)
                })
        })
    }

    getAllSummaryCaches(userId) {
        return new Promise((resolve, reject) => {
            this.db.all('SELECT content, date_str, created_at, base_checkpoint_date FROM summary_cache WHERE user_id = ? ORDER BY date_str ASC',
                [String(userId)], (err, rows) => {
                    if (err) {
                        reject(err)
                        return
                    }
                    resolve(rows.map(row => ({
                        content: row.content,
                        dateStr: row.date_str,
                        createdAt: row.created_at,
                        baseCheckpointDate: row.base_checkpoint_date
                    })))
                })
        })
    }

    deleteSummaryCache(userId, dateStr) {
        return new Promise((resolve, reject) => {
            this.db.run('DELETE FROM summary_cache WHERE user_id = ? AND date_str = ?',
                [String(userId), dateStr], (err) => {
                    if (err) reject(err)
                    else {
                        queueDeleteVectorWhere({ doc_key: `summary_cache:${String(userId)}:${dateStr}:summary_cache:default` })
                        resolve()
                    }
                })
        })
    }

    // ========== 迁移状态方法 ==========

    getCheckpointsMigrationStatus() {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT checkpoints_migrated FROM migration_status WHERE id = 1', (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(row ? row.checkpoints_migrated : false)
            })
        })
    }

    setCheckpointsMigrationStatus(migrated) {
        return new Promise((resolve, reject) => {
            this.db.run(`
                UPDATE migration_status 
                SET checkpoints_migrated = ?, migration_time = CURRENT_TIMESTAMP 
                WHERE id = 1
            `, [migrated ? 1 : 0], (err) => {
                if (err) reject(err)
                else {
                    // 强制 WAL checkpoint 确保数据持久化到主数据库文件
                    this.db.run('PRAGMA wal_checkpoint(TRUNCATE)', (err) => {
                        if (err) reject(err)
                        else resolve()
                    })
                }
            })
        })
    }

    getSummaryMigrationStatus() {
        return new Promise((resolve, reject) => {
            this.db.get('SELECT summary_migrated FROM migration_status WHERE id = 1', (err, row) => {
                if (err) {
                    reject(err)
                    return
                }
                resolve(row ? row.summary_migrated : false)
            })
        })
    }

    setSummaryMigrationStatus(migrated) {
        return new Promise((resolve, reject) => {
            this.db.run(`
                UPDATE migration_status 
                SET summary_migrated = ?, migration_time = CURRENT_TIMESTAMP 
                WHERE id = 1
            `, [migrated ? 1 : 0], (err) => {
                if (err) reject(err)
                else {
                    // 强制 WAL checkpoint 确保数据持久化
                    this.db.run('PRAGMA wal_checkpoint(TRUNCATE)', (err) => {
                        if (err) reject(err)
                        else resolve()
                    })
                }
            })
        })
    }

    close() {
        this.db.close()
    }
}
