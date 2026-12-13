import { pluginLogger as logger } from '../utils/plugin_logger.js'
import { randomBytes } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { HISTORY_DIR, CHECKPOINT_DIR, SUMMARY_CACHE_DIR, Config } from '../utils/config.js'
import { AIDatabase } from '../utils/database.js'
import { getTodayDateStr, ensureDir } from '../utils/common.js'

const historySaveQueues = new Map()
const dirtyHistoryCaches = new Set()
const historyCacheVersions = new Map()
const PLUGIN_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const MEMORY_EXPORT_DIR = path.join(PLUGIN_DIR, 'data', 'exports')

export class ConversationManager {
    constructor({ db, skipMigration = false } = {}) {
        this.db = db || new AIDatabase()
        this._initPromise = skipMigration ? this.db.waitForReady() : this._initialize()
    }

    async _initialize() {
        await this.db.waitForReady()
        await this.migrateAllData()
    }

    async waitForMigration() {
        if (this._initPromise) {
            await this._initPromise
        }
    }

    async migrateAllData() {
        const migrationStatus = await this.db.getMigrationStatus()
        const checkpointsStatus = await this.db.getCheckpointsMigrationStatus()
        const summaryStatus = await this.db.getSummaryMigrationStatus()

        // 只有在需要迁移时才执行
        if (!migrationStatus.json_migrated || !checkpointsStatus || !summaryStatus) {
            // 迁移 JSON 数据
            if (!migrationStatus.json_migrated) {
                await this.migrateOldData()
            }
            
            // 迁移全量锚点
            if (!checkpointsStatus) {
                await this.migrateCheckpoints()
            }
            
            // 迁移增量锚点
            if (!summaryStatus) {
                await this.migrateSummaryCache()
            }
        }
    }

    async migrateOldData() {
        const status = await this.db.getMigrationStatus()
        if (status.json_migrated) {
            logger.debug('[AI-Plugin] JSON 数据已迁移，跳过。')
            return
        }

        if (!fs.existsSync(HISTORY_DIR)) {
            logger.info('[AI-Plugin] 未找到旧的历史记录目录，无需迁移。')
            await this.db.setMigrationStatus(true)
            return
        }

        logger.info('[AI-Plugin] 开始迁移旧 JSON 数据到 SQLite...')
        const migratedUserIds = new Set()
        let migratedTurns = 0

        try {
            const entries = fs.readdirSync(HISTORY_DIR)

            const dateDirs = entries.filter(name => {
                const fullPath = path.join(HISTORY_DIR, name)
                return /^\d{4}-\d{2}-\d{2}$/.test(name) && fs.statSync(fullPath).isDirectory()
            })

            for (const dateDir of dateDirs) {
                const dirPath = path.join(HISTORY_DIR, dateDir)
                const files = fs.readdirSync(dirPath).filter(f => f.endsWith('.json'))

                for (const file of files) {
                    const userId = file.replace('.json', '')
                    const filePath = path.join(dirPath, file)

                    try {
                        const content = fs.readFileSync(filePath, 'utf8')
                        if (!content.trim()) continue

                        const history = JSON.parse(content)
                        if (!Array.isArray(history)) continue

                        // 为每条对话添加目录中的日期
                        const historyWithDate = history.map(turn => ({
                            ...turn,
                            date_str: turn.date_str || dateDir
                        }))

                        await this.db.saveConversation(userId, historyWithDate)
                        migratedUserIds.add(userId)
                        migratedTurns += history.length
                    } catch (err) {
                        logger.warn(`[AI-Plugin] 迁移用户 ${userId} 的数据失败: ${err.message}`)
                    }
                }
            }

            await this.db.setMigrationStatus(true)
            logger.info(`[AI-Plugin] 迁移完成！共迁移 ${migratedUserIds.size} 个用户，${migratedTurns} 条对话。`)
            logger.info('[AI-Plugin] 旧 JSON 文件已保留，不会被删除。')
        } catch (error) {
            logger.error('[AI-Plugin] 迁移过程中出错:', error)
        }
    }

    async migrateCheckpoints() {
        const status = await this.db.getCheckpointsMigrationStatus()
        if (status) {
            logger.debug('[AI-Plugin] 全量锚点数据已迁移，跳过。')
            return
        }

        logger.info(`[AI-Plugin] 检查全量锚点目录: ${CHECKPOINT_DIR}`)
        logger.info(`[AI-Plugin] 目录存在: ${fs.existsSync(CHECKPOINT_DIR)}`)

        if (!fs.existsSync(CHECKPOINT_DIR)) {
            logger.info('[AI-Plugin] 未找到全量锚点目录，无需迁移。')
            await this.db.setCheckpointsMigrationStatus(true)
            return
        }

        logger.info('[AI-Plugin] 开始迁移全量锚点数据到 SQLite...')
        let migratedCount = 0

        try {
            const files = fs.readdirSync(CHECKPOINT_DIR).filter(f => f.endsWith('.txt'))

            for (const file of files) {
                // 文件名格式：用户ID_日期.txt
                const match = file.match(/^(\d+)_(\d{4}-\d{2}-\d{2})\.txt$/)
                if (!match) continue

                const userId = match[1]
                const dateStr = match[2]
                const filePath = path.join(CHECKPOINT_DIR, file)

                try {
                    const content = fs.readFileSync(filePath, 'utf8')
                    if (!content.trim()) continue

                    await this.db.saveCheckpoint(userId, content.trim(), dateStr)
                    migratedCount++
                } catch (err) {
                    logger.warn(`[AI-Plugin] 迁移全量锚点 ${file} 失败: ${err.message}`)
                }
            }

            await this.db.setCheckpointsMigrationStatus(true)
            logger.info(`[AI-Plugin] 全量锚点迁移完成！共迁移 ${migratedCount} 个锚点。`)
            logger.info('[AI-Plugin] 旧全量锚点文件已保留，不会被删除。')
        } catch (error) {
            logger.error('[AI-Plugin] 迁移全量锚点过程中出错:', error)
        }
    }

    async migrateSummaryCache() {
        const status = await this.db.getSummaryMigrationStatus()
        if (status) {
            logger.debug('[AI-Plugin] 增量锚点数据已迁移，跳过。')
            return
        }

        if (!fs.existsSync(SUMMARY_CACHE_DIR)) {
            logger.info('[AI-Plugin] 未找到增量锚点目录，无需迁移。')
            await this.db.setSummaryMigrationStatus(true)
            return
        }

        logger.info('[AI-Plugin] 开始迁移增量锚点数据到 SQLite...')
        let migratedCount = 0

        try {
            const dateDirs = fs.readdirSync(SUMMARY_CACHE_DIR).filter(name => {
                const fullPath = path.join(SUMMARY_CACHE_DIR, name)
                return /^\d{4}-\d{2}-\d{2}$/.test(name) && fs.statSync(fullPath).isDirectory()
            })

            for (const dateDir of dateDirs) {
                const dirPath = path.join(SUMMARY_CACHE_DIR, dateDir)
                const files = fs.readdirSync(dirPath).filter(f => f.endsWith('.txt'))

                for (const file of files) {
                    const userId = file.replace('.txt', '')
                    const filePath = path.join(dirPath, file)

                    try {
                        const content = fs.readFileSync(filePath, 'utf8')
                        if (!content.trim()) continue

                        await this.db.saveSummaryCache(userId, content.trim(), dateDir)
                        migratedCount++
                    } catch (err) {
                        logger.warn(`[AI-Plugin] 迁移增量锚点 ${dateDir}/${file} 失败: ${err.message}`)
                    }
                }
            }

            await this.db.setSummaryMigrationStatus(true)
            logger.info(`[AI-Plugin] 增量锚点迁移完成！共迁移 ${migratedCount} 个缓存。`)
            logger.info('[AI-Plugin] 旧增量锚点文件已保留，不会被删除。')
        } catch (error) {
            logger.error('[AI-Plugin] 迁移增量锚点过程中出错:', error)
        }
    }

    async fixMigrationDates() {
        logger.info('[AI-Plugin] 开始修复迁移日期...')
        
        // 重置迁移状态
        await this.db.setMigrationStatus(false)
        
        // 清空现有数据（因为日期都是错误的）
        await this.db.db.run('DELETE FROM user_histories')
        
        // 重新迁移
        await this.migrateOldData()
        
        logger.info('[AI-Plugin] 修复迁移日期完成！')
    }

    cloneHistoryForSaving(history) {
        const historyCopy = JSON.parse(JSON.stringify(history))
        for (const turn of historyCopy) {
            if (turn.parts) {
                turn.parts = turn.parts.filter(part => !part.inline_data)
            }
        }
        return historyCopy
    }

    async getUserHistory(userId) {
        const redisKey = `ai-plugin:history:${userId}`
        const cacheExpire = Config.REDIS_CACHE_EXPIRE_SECONDS
        const key = String(userId)
        const version = historyCacheVersions.get(key) || 0
        const cacheIsCurrent = () => !dirtyHistoryCaches.has(key) && (historyCacheVersions.get(key) || 0) === version

        try {
            const historyJson = cacheIsCurrent() ? await redis.get(redisKey) : null
            if (historyJson) {
                await redis.expire(redisKey, cacheExpire)
                const data = JSON.parse(historyJson)
                if (Array.isArray(data) && cacheIsCurrent()) return data
            }
        } catch (error) {
            logger.error(`[AI-Plugin] 从Redis读取用户 ${userId} 的历史失败:`, error)
        }

        try {
            const history = await this.db.getConversationHistory(userId)
            if (history.length > 0) {
                const historyToCache = this.cloneHistoryForSaving(history)
                if (cacheIsCurrent()) await redis.set(redisKey, JSON.stringify(historyToCache), { EX: cacheExpire })
                logger.debug(`[AI-Plugin] 已从 SQLite 恢复并缓存用户 ${userId} 的记忆`)
                return history
            }
        } catch (dbError) {
            logger.error(`[AI-Plugin] 从 SQLite 读取用户 ${userId} 的历史失败:`, dbError)
        }

        return []
    }

    async getUserHistoryWithCheckpoint(userId) {
        const userIdStr = String(userId)

        const latestSummary = await this.db.getLatestSummaryCache(userIdStr)
        let incrementalContent = ""
        if (latestSummary) {
            if (latestSummary.baseCheckpointDate) {
                const baseCheckpoint = await this.db.getCheckpoint(userIdStr, latestSummary.baseCheckpointDate, 'full')
                if (baseCheckpoint) {
                    incrementalContent = `=== 【核心记忆存档 (截止于 ${latestSummary.baseCheckpointDate})】 ===\n${baseCheckpoint.content}\n\n=== 【增量记忆 (${latestSummary.dateStr})】 ===\n${latestSummary.content}`
                } else {
                    incrementalContent = latestSummary.content
                }
            } else {
                incrementalContent = latestSummary.content
            }
        }

        let history = []

        try {
            history = await this.db.getConversationHistory(userIdStr)
        } catch (err) {
            logger.error(`[AI-Plugin] 从 SQLite 读取用户 ${userId} 的历史失败:`, err)
        }

        return {
            incrementalCheckpoint: incrementalContent,
            history
        }
    }

    async getUserHistoryPage(userId, options = {}) {
        const userIdStr = String(userId || '')
        if (!userIdStr || typeof this.db?.getConversationHistoryPage !== 'function') {
            return { items: [], hasMore: false, nextBeforeId: null, nextAfterId: null }
        }
        return this.db.getConversationHistoryPage(userIdStr, options)
    }

    async searchUserHistory(userId, options = {}) {
        const userIdStr = String(userId || '')
        if (!userIdStr || typeof this.db?.searchConversationHistory !== 'function') {
            return { items: [], hasMore: false, nextBeforeId: null, scannedLimitReached: false }
        }
        return this.db.searchConversationHistory(userIdStr, options)
    }

    async getUserHistoryAround(userId, targetId, options = {}) {
        const userIdStr = String(userId || '')
        if (!userIdStr || typeof this.db?.getConversationHistoryAround !== 'function') {
            return { found: false, targetId: Number(targetId) || null, items: [], hasOlder: false, hasNewer: false, nextBeforeId: null, nextAfterId: null }
        }
        return this.db.getConversationHistoryAround(userIdStr, targetId, options)
    }

    async getUserHistoryRange(userId, options = {}) {
        const userIdStr = String(userId || '')
        if (!userIdStr || typeof this.db?.getConversationHistoryRange !== 'function') {
            return { items: [], hasMore: false, nextAfterId: null }
        }
        return this.db.getConversationHistoryRange(userIdStr, options)
    }

    async forEachUserHistoryBatch(userId, options = {}, onBatch) {
        const userIdStr = String(userId || '')
        if (!userIdStr || typeof this.db?.forEachConversationHistoryBatch !== 'function') {
            return { createdAtOffset: 'Z' }
        }
        return this.db.forEachConversationHistoryBatch(userIdStr, options, onBatch)
    }

    async saveUserHistory(userId, history) {
        const key = String(userId || '')
        const previous = historySaveQueues.get(key) || Promise.resolve()
        const current = previous
            .catch(() => {})
            .then(() => this._saveUserHistoryNow(key, history))
        const tracked = current.finally(() => {
            if (historySaveQueues.get(key) === tracked) historySaveQueues.delete(key)
        })
        historySaveQueues.set(key, tracked)
        tracked.catch(() => {})
        return current
    }

    async appendUserHistory(userId, turns) {
        const key = String(userId || '')
        if (!key) throw new TypeError('A memory owner is required')
        const previous = historySaveQueues.get(key) || Promise.resolve()
        const current = previous.catch(() => {}).then(async () => {
            const today = getTodayDateStr()
            const rows = this.cloneHistoryForSaving(turns).map(turn => ({ ...turn, date_str: turn.date_str || today }))
            await this.db.appendConversationTurns(key, rows)
            historyCacheVersions.set(key, (historyCacheVersions.get(key) || 0) + 1)
            // A Redis outage must not hold the mobile authorization lease indefinitely.
            // Bypass an obsolete cache until a later invalidation succeeds.
            dirtyHistoryCaches.add(key)
            let timer
            try {
                await Promise.race([
                    Promise.resolve().then(() => redis.del(`ai-plugin:history:${key}`)),
                    new Promise((_, reject) => { timer = setTimeout(() => reject(new Error('Redis invalidation timeout')), 1000) })
                ])
                dirtyHistoryCaches.delete(key)
            } catch (error) { logger.warn(`[AI-Plugin] 追加记忆后清理缓存失败: ${error.message}`) }
            finally { clearTimeout(timer) }
        })
        const tracked = current.finally(() => {
            if (historySaveQueues.get(key) === tracked) historySaveQueues.delete(key)
        })
        historySaveQueues.set(key, tracked)
        // The caller receives the rejection; the queue's cleanup promise must also be handled.
        tracked.catch(() => {})
        return current
    }

    async _saveUserHistoryNow(userId, history) {
        const redisKey = `ai-plugin:history:${userId}`
        const cacheExpire = Config.REDIS_CACHE_EXPIRE_SECONDS

        // Redis 和 SQLite 写入互不依赖，并行执行以减少延迟
        const historyToSave = this.cloneHistoryForSaving(history)

        const redisPromise = (async () => {
            try {
                await redis.set(redisKey, JSON.stringify(historyToSave), { EX: cacheExpire })
            } catch (error) {
                logger.error(`[AI-Plugin] 保存用户 ${userId} 的历史到Redis失败:`, error)
            }
        })()

        const dbPromise = (async () => {
            try {
                const dateStr = getTodayDateStr()

                // 按日期分组保存完整历史到 SQLite
                // 对于从 Redis 加载的历史（没有 date_str），统一标记为今天
                // 对于从迁移加载的历史（有 date_str），保留原有日期
                const historyWithDate = history.map(turn => ({
                    ...turn,
                    date_str: turn.date_str || dateStr
                }))

                // 按日期分组
                const groupedByDate = {}
                for (const turn of historyWithDate) {
                    const date = turn.date_str
                    if (!groupedByDate[date]) {
                        groupedByDate[date] = []
                    }
                    groupedByDate[date].push(turn)
                }

                // 保存每个日期的对话到 SQLite
                for (const [date, dayHistory] of Object.entries(groupedByDate)) {
                    await this.db.saveConversation(userId, dayHistory)
                }
            } catch (dbError) {
                logger.error(`[AI-Plugin] 持久化保存用户 ${userId} 的历史到SQLite失败:`, dbError)
            }
        })()

        await Promise.all([redisPromise, dbPromise])
    }

    async advanceAutoSummaryCounter(userId, increment = 1) {
        const threshold = Number(Config.AUTO_SUMMARY_THRESHOLD)
        if (!Number.isFinite(threshold) || threshold <= 0) {
            return { disabled: true, count: 0, threshold: 0, shouldTrigger: false }
        }

        const redisKey = `ai-plugin:auto-summary-count:${userId}`
        const cacheExpire = Config.REDIS_CACHE_EXPIRE_SECONDS

        try {
            let count
            if (typeof redis.incrBy === 'function') {
                count = await redis.incrBy(redisKey, increment)
            } else if (typeof redis.incrby === 'function') {
                count = await redis.incrby(redisKey, increment)
            } else {
                const current = Number(await redis.get(redisKey)) || 0
                count = current + increment
                await redis.set(redisKey, String(count), { EX: cacheExpire })
            }

            count = Number(count) || 0
            await redis.expire(redisKey, cacheExpire)
            return {
                disabled: false,
                count,
                threshold,
                shouldTrigger: count >= threshold
            }
        } catch (error) {
            logger.error(`[AI-Plugin] 更新用户 ${userId} 自动增量总结计数失败:`, error)
            return { disabled: false, count: 0, threshold, shouldTrigger: false, error }
        }
    }

    async resetAutoSummaryCounter(userId) {
        const redisKey = `ai-plugin:auto-summary-count:${userId}`
        const cacheExpire = Config.REDIS_CACHE_EXPIRE_SECONDS

        try {
            await redis.set(redisKey, '0', { EX: cacheExpire })
        } catch (error) {
            logger.error(`[AI-Plugin] 重置用户 ${userId} 自动增量总结计数失败:`, error)
        }
    }

    _ensureSummaryCacheDir() {
        ensureDir(SUMMARY_CACHE_DIR)
    }

    _ensureCheckpointDir() {
        ensureDir(CHECKPOINT_DIR)
    }

    async exportMemory(e, userId, scope = 'single', dateStr = null, options = {}) {
        if (dateStr !== null && dateStr !== undefined && !/^\d{4}-\d{2}-\d{2}$/.test(String(dateStr))) {
            return { success: false, message: '日期格式无效，应为 YYYY-MM-DD' }
        }
        const exportedData = {}

        if (scope === 'single') {
            const history = dateStr
                ? await this.db.getConversationHistoryByDate(userId, dateStr)
                : await this.db.getConversationHistory(userId)
            if (history.length > 0) {
                exportedData[userId] = history
            }
        } else {
            const userIds = dateStr
                ? await this.db.getAllUserIdsByDateRange(dateStr, dateStr)
                : await this.db.getAllUserIds()
            for (const uid of userIds) {
                const history = dateStr
                    ? await this.db.getConversationHistoryByDate(uid, dateStr)
                    : await this.db.getConversationHistory(uid)
                if (history.length > 0) {
                    exportedData[uid] = history
                }
            }
        }

        if (Object.keys(exportedData).length === 0) {
            const dateMsg = dateStr ? ` ${dateStr} 的` : ''
            return { success: false, message: `没有找到${dateMsg}记忆数据` }
        }

        const exportDir = options.exportDir ? path.resolve(String(options.exportDir)) : MEMORY_EXPORT_DIR
        fs.mkdirSync(exportDir, { recursive: true, mode: 0o700 })
        try { fs.chmodSync(exportDir, 0o700) } catch { /* ignore unsupported platform chmod */ }

        const timestamp = new Date().toISOString().replace(/:/g, '-').slice(0, 19)
        const safeId = String(userId || 'unknown').replace(/[^A-Za-z0-9_-]/g, '_').slice(0, 64) || 'unknown'
        const identifier = scope === 'single' ? safeId : 'all'
        const dateSuffix = dateStr ? `_${dateStr}` : ''
        const nonce = randomBytes(6).toString('hex')
        const fileName = `noa_memory_export_${identifier}${dateSuffix}_${timestamp}_${nonce}.json`
        const filePath = path.resolve(exportDir, fileName)
        if (path.dirname(filePath) !== path.resolve(exportDir)) {
            return { success: false, message: '导出文件路径校验失败' }
        }

        try {
            fs.writeFileSync(filePath, JSON.stringify(exportedData, null, 2), { encoding: 'utf8', mode: 0o600, flag: 'wx' })
            try { fs.chmodSync(filePath, 0o600) } catch { /* ignore unsupported platform chmod */ }
            return { success: true, filePath, fileName }
        } catch (err) {
            logger.error(`[AI-Plugin] 保存记忆文件失败:`, err)
            return { success: false, message: '保存记忆文件失败' }
        }
    }

    async createIncrementalCheckpoint(userId, today, messageCount = 0, modelGroupKey = 'flash') {
        if (!global.AIPluginScheduler) {
            logger.error('[AI-Plugin] 定时任务未初始化，无法创建增量总结')
            return
        }
        await global.AIPluginScheduler._createIncrementalCheckpoint(userId, today, messageCount, modelGroupKey)
    }
}
