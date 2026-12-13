import { pluginLogger as logger } from './plugin_logger.js'
import fs from 'node:fs'
import path from 'node:path'
import yaml from 'yaml'
import { ACCESS_CONTROL_FILE, TEMPLATE_DIR_EXPORT } from './config.js'
import { Config } from './config.js'
import { isBotMuted } from './bot_mute.js'
import {
    isQQOfficialBot,
    isSupportedPlatformId,
    matchesPlatformIdList,
    normalizePlatformId,
    normalizePlatformIdForStorage,
    normalizeReplyQuote,
    removePlatformIdEntries
} from './platform_compat.js'

export const ACCESS_MODIFY_REG = /^#ai权限(添加|删除)\s*(白名单|黑名单)\s*(群聊?|用户)(?:\s+([\s\S]+?))?\s*$/i
export const TRUSTED_GROUP_MODIFY_REG = /^#ai信任群(添加|删除)(?:\s+([\s\S]+?))?\s*$/i

const defaultAccessConfig = {
    mode: 'whitelist',
    whitelist_groups: [],
    whitelist_users: [],
    blacklist_groups: [],
    blacklist_users: []
}

// 权限配置缓存，避免频繁读取文件
let accessConfigCache = null
let accessConfigCacheTime = 0
const ACCESS_CONFIG_CACHE_TTL = 5000 // 缓存有效期 5 秒

function normalizeIdArray(list) {
    if (!Array.isArray(list)) return []
    const out = []
    for (const item of list) {
        const id = normalizePlatformId(item)
        if (id) out.push(id)
    }
    return out
}

export function getAccessConfig() {
    const now = Date.now()
    // 如果缓存有效，直接返回
    if (accessConfigCache && (now - accessConfigCacheTime) < ACCESS_CONFIG_CACHE_TTL) {
        return accessConfigCache
    }

    if (!fs.existsSync(ACCESS_CONTROL_FILE)) {
        const templatePath = path.join(TEMPLATE_DIR_EXPORT, 'access_control.yaml')
        if (fs.existsSync(templatePath)) {
            fs.copyFileSync(templatePath, ACCESS_CONTROL_FILE)
        } else {
            fs.writeFileSync(ACCESS_CONTROL_FILE, yaml.stringify({ mode: 'whitelist' }), 'utf8')
        }
    }

    try {
        const userConfig = yaml.parse(fs.readFileSync(ACCESS_CONTROL_FILE, 'utf8')) || {}
        const finalConfig = {
            ...defaultAccessConfig,
            ...userConfig,
            mode: String(userConfig.mode || defaultAccessConfig.mode).toLowerCase() === 'blacklist' ? 'blacklist' : 'whitelist',
            whitelist_groups: normalizeIdArray(userConfig.whitelist_groups),
            whitelist_users: normalizeIdArray(userConfig.whitelist_users),
            blacklist_groups: normalizeIdArray(userConfig.blacklist_groups),
            blacklist_users: normalizeIdArray(userConfig.blacklist_users)
        }

        // 更新缓存
        accessConfigCache = finalConfig
        accessConfigCacheTime = now

        return finalConfig
    } catch (error) {
        logger.error(`[AI-Plugin] 解析 access_control.yaml 失败: ${error.message}`)
        return {
            ...defaultAccessConfig,
            whitelist_groups: [],
            whitelist_users: [],
            blacklist_groups: [],
            blacklist_users: []
        }
    }
}

// 清除权限配置缓存（配置变更时调用）
export function clearAccessConfigCache() {
    accessConfigCache = null
    accessConfigCacheTime = 0
}

export function saveAccessConfig(config) {
    const tempFile = ACCESS_CONTROL_FILE + '.tmp'
    const normalized = {
        mode: String(config?.mode || 'whitelist').toLowerCase() === 'blacklist' ? 'blacklist' : 'whitelist',
        whitelist_groups: normalizeIdArray(config?.whitelist_groups),
        whitelist_users: normalizeIdArray(config?.whitelist_users),
        blacklist_groups: normalizeIdArray(config?.blacklist_groups),
        blacklist_users: normalizeIdArray(config?.blacklist_users)
    }
    try {
        fs.writeFileSync(tempFile, yaml.stringify(normalized), 'utf8')
        fs.renameSync(tempFile, ACCESS_CONTROL_FILE)
        // 配置变更后清除缓存
        clearAccessConfigCache()
    } catch (error) {
        logger.error(`[AI-Plugin] 保存权限配置失败: ${error.message}`)
        try {
            fs.unlinkSync(tempFile)
        } catch (e) {
            // 忽略清理错误
        }
        throw error
    }
}

function sanitizeDisplayLabel(rawLabel, targetId) {
    const cleaned = String(rawLabel ?? '')
        .replace(/[\r\n\t\x00-\x1f\x7f]+/g, ' ')
        .trim()
        .replace(/^[@＠]+/, '')
        .trim()
        .slice(0, 32)
    if (!cleaned) return ''
    if (normalizePlatformIdForStorage(cleaned) === normalizePlatformIdForStorage(targetId)) return ''
    return cleaned
}

function formatOfficialIdIfNeeded(rawId, event = {}) {
    const trimmed = normalizePlatformId(rawId)
    if (!trimmed) return ''
    const adapter = event?.bot?.adapter
    const selfId = normalizePlatformId(event?.self_id ?? event?.bot?.self_id ?? event?.bot?.uin)
    if (isQQOfficialBot(event) && /^[a-f\d]{32}$/i.test(trimmed) && selfId && typeof adapter?.makeId === 'function') {
        try {
            const made = normalizePlatformId(adapter.makeId(selfId, trimmed))
            if (made) return normalizePlatformIdForStorage(made)
        } catch {
            // Fall back to normalized raw OpenID.
        }
    }
    return normalizePlatformIdForStorage(trimmed)
}

function collectSelfBotIds(event = {}) {
    const ids = new Set()
    const adapter = event?.bot?.adapter
    const addCandidate = (value) => {
        const norm = normalizePlatformIdForStorage(value)
        if (!norm) return
        ids.add(norm)
        if (typeof adapter?.rawId === 'function') {
            try {
                const raw = normalizePlatformIdForStorage(adapter.rawId(norm))
                if (raw) ids.add(raw)
            } catch {
                // Ignore adapter helper errors.
            }
        }
    }

    for (const candidate of [
        event?.self_id,
        event?.bot?.self_id,
        event?.bot?.uin,
        event?.bot?.info?.appid,
        event?.bot?.info?.id,
        event?.bot?.info?.union_openid,
        event?.raw?.self_id
    ]) {
        addCandidate(candidate)
    }

    const messageList = Array.isArray(event?.message) ? event.message : []
    for (const seg of messageList) {
        if (seg?.type !== 'at') continue
        const segQq = normalizePlatformIdForStorage(seg.qq ?? seg.data?.qq)
        const segUid = normalizePlatformIdForStorage(seg.user_id ?? seg.data?.user_id)
        const isSelfMarked = seg.is_you === true
            || String(seg.is_you).toLowerCase() === 'true'
            || seg.data?.is_you === true
            || String(seg.data?.is_you).toLowerCase() === 'true'
            || (segQq && ids.has(segQq))
        if (isSelfMarked) {
            if (segQq) addCandidate(segQq)
            if (segUid) addCandidate(segUid)
        }
    }

    const mentions = Array.isArray(event?.raw?.mentions) ? event.raw.mentions : []
    const contentStartsWithAt = String(event?.raw?.content || '').trimStart().startsWith('<@')
    mentions.forEach((mention, index) => {
        if (!mention || typeof mention !== 'object') return
        const isYou = mention.is_you === true || String(mention.is_you).toLowerCase() === 'true'
        const isLeadingBotMention = index === 0 && contentStartsWithAt && (mention.bot === true || String(mention.bot).toLowerCase() === 'true')
        if (isYou || isLeadingBotMention) {
            for (const key of [mention.id, mention.user_id, mention.member_openid, mention.user_openid]) {
                addCandidate(key)
            }
        }
    })

    return ids
}

function isSelfOrEveryone(candidateId, selfIds, meta = null, event = {}) {
    const norm = normalizePlatformIdForStorage(candidateId)
    if (!norm) return true
    const lower = norm.toLowerCase()
    if (lower === 'all' || lower === 'everyone') return true
    if (meta?.is_you === true || String(meta?.is_you).toLowerCase() === 'true') return true
    if (meta?.data?.is_you === true || String(meta?.data?.is_you).toLowerCase() === 'true') return true
    if (selfIds.has(norm)) return true
    const adapter = event?.bot?.adapter
    if (typeof adapter?.rawId === 'function') {
        try {
            const raw = normalizePlatformIdForStorage(adapter.rawId(norm))
            if (raw && selfIds.has(raw)) return true
        } catch {
            // Ignore adapter helper errors.
        }
    }
    return false
}

export function extractMentionedTargetUsers(event = {}) {
    const selfIds = collectSelfBotIds(event)
    const results = []
    const seen = new Set()

    const pushTarget = (rawId, label = '') => {
        const formatted = formatOfficialIdIfNeeded(rawId, event)
        if (!formatted || isSelfOrEveryone(formatted, selfIds, null, event)) return
        if (!isSupportedPlatformId(formatted)) return
        if (seen.has(formatted)) return
        seen.add(formatted)
        results.push({
            id: formatted,
            label: sanitizeDisplayLabel(label, formatted),
            source: 'at'
        })
    }

    // 1. 优先从 e.message 的非自身 at 段提取（兼容 OneBot 与 QQ 官方 Bot）
    const messageList = Array.isArray(event?.message) ? event.message : []
    for (const seg of messageList) {
        if (seg?.type !== 'at') continue
        const candidate = seg.qq ?? seg.data?.qq ?? seg.user_id ?? seg.data?.user_id
        if (isSelfOrEveryone(candidate, selfIds, seg, event)) continue
        const label = seg.username ?? seg.nickname ?? seg.name ?? seg.text ?? seg.data?.username ?? seg.data?.name ?? seg.data?.text ?? ''
        pushTarget(candidate, label)
    }

    // 2. 兜底从 QQ 官方 Bot 原始 mentions 提取（兼容 removeAt=true 或文本未生成 at 段）
    if (results.length === 0 && Array.isArray(event?.raw?.mentions)) {
        for (const mention of event.raw.mentions) {
            if (!mention || typeof mention !== 'object') continue
            const candidate = mention.member_openid ?? mention.user_openid ?? mention.user_id ?? mention.id
            if (isSelfOrEveryone(candidate, selfIds, mention, event)) continue
            pushTarget(candidate, mention.username ?? mention.nickname ?? '')
        }
    }

    // 3. 最后兜底 TRSS/Yunzai 预解析的 e.at
    if (results.length === 0 && event?.at != null) {
        if (!isSelfOrEveryone(event.at, selfIds, null, event)) {
            pushTarget(event.at, '')
        }
    }

    return results
}

export async function extractRepliedUser(event = {}) {
    const hasReplyRef = Boolean(
        event?.reply_id
        || event?.source
        || (Array.isArray(event?.message) && event.message.some(seg => seg?.type === 'reply'))
    )
    if (!hasReplyRef) return { target: null, isSelfReply: false }

    const selfIds = collectSelfBotIds(event)
    let replied = null
    if (typeof event?.getReply === 'function') {
        try {
            replied = await event.getReply()
        } catch {
            replied = null
        }
    }
    if (!replied && event?.source && typeof event.source === 'object') {
        replied = event.source
    }
    if (!replied || typeof replied !== 'object') {
        return { target: null, isSelfReply: false }
    }

    const candidate = replied.user_id
        ?? replied.sender?.user_id
        ?? replied.sender?.member_openid
        ?? replied.sender?.user_openid
        ?? replied.author?.member_openid
        ?? replied.author?.user_openid
        ?? replied.author?.id

    if (!normalizePlatformId(candidate)) {
        return { target: null, isSelfReply: false }
    }
    if (isSelfOrEveryone(candidate, selfIds, null, event)) {
        return { target: null, isSelfReply: true }
    }

    const formatted = formatOfficialIdIfNeeded(candidate, event)
    if (!isSupportedPlatformId(formatted)) {
        return { target: null, isSelfReply: false }
    }
    const label = sanitizeDisplayLabel(
        replied.sender?.card ?? replied.sender?.nickname ?? replied.sender?.username ?? replied.nickname ?? '',
        formatted
    )
    return {
        target: { id: formatted, label, source: 'reply' },
        isSelfReply: false
    }
}

function splitIdTokens(rawArg) {
    return String(rawArg ?? '')
        .trim()
        .split(/[\s,，]+/)
        .map(s => s.trim())
        .filter(Boolean)
}

export function resolveGroupAccessTargets(event = {}, rawArg = '', { commandHint = '#ai权限添加白名单群' } = {}) {
    const trimmedArg = String(rawArg ?? '').trim()
    if (trimmedArg) {
        const tokens = splitIdTokens(trimmedArg)
        const targets = []
        const seen = new Set()
        for (const token of tokens) {
            if (!isSupportedPlatformId(token)) {
                return {
                    ok: false,
                    targets: [],
                    error: `❌ 群号格式不正确（${token}），请输入有效的群号或官方机器人群 OpenID`
                }
            }
            const formatted = normalizePlatformIdForStorage(token)
            if (!seen.has(formatted)) {
                seen.add(formatted)
                targets.push({ id: formatted, label: '', source: 'arg' })
            }
        }
        return { ok: true, targets }
    }

    const currentGroupId = normalizePlatformIdForStorage(event?.group_id)
    if (!currentGroupId) {
        return {
            ok: false,
            targets: [],
            error: `❌ 请在目标群聊中直接发送「${commandHint}」，或手动指定群号 / 群 OpenID`
        }
    }
    if (!isSupportedPlatformId(currentGroupId)) {
        return {
            ok: false,
            targets: [],
            error: `❌ 当前群 ID 格式不受支持（${currentGroupId}），请手动指定有效的群号或群 OpenID`
        }
    }
    return {
        ok: true,
        targets: [{ id: currentGroupId, label: '', source: 'current_group' }]
    }
}

export async function resolveUserAccessTargets(event = {}, rawArg = '', { action = '添加', typeKeyword = '白名单用户' } = {}) {
    const mentioned = extractMentionedTargetUsers(event)
    const trimmedArg = String(rawArg ?? '').trim()
    const official = isQQOfficialBot(event)

    if (!trimmedArg) {
        if (mentioned.length > 0) {
            return { ok: true, targets: mentioned }
        }
        const { target: repliedTarget, isSelfReply } = await extractRepliedUser(event)
        if (repliedTarget) {
            return { ok: true, targets: [repliedTarget] }
        }
        if (isSelfReply) {
            return {
                ok: false,
                targets: [],
                error: '❌ 不能将机器人自身作为权限目标，请 @目标用户、引用对方消息，或直接指定用户 ID'
            }
        }
        const hint = official
            ? `❌ 未获取到目标用户 OpenID。请 @目标用户（需平台下发 mentions / 群全量消息）、引用回复对方消息，或直接指定用户 OpenID（如：#ai权限${action}${typeKeyword} <OpenID>）`
            : `❌ 请 @目标用户、引用回复对方消息，或指定用户 ID（如：#ai权限${action}${typeKeyword} 123456789）`
        return { ok: false, targets: [], error: hint }
    }

    const tokens = splitIdTokens(trimmedArg)
    const allTokensAreValidIds = tokens.length > 0 && tokens.every(token => isSupportedPlatformId(token))
    if (allTokensAreValidIds) {
        const targets = []
        const seen = new Set()
        for (const token of tokens) {
            const formatted = normalizePlatformIdForStorage(token)
            if (!seen.has(formatted)) {
                seen.add(formatted)
                targets.push({ id: formatted, label: '', source: 'arg' })
            }
        }
        for (const m of mentioned) {
            if (!seen.has(m.id)) {
                seen.add(m.id)
                targets.push(m)
            }
        }
        return { ok: true, targets }
    }

    const looksLikePlainTextAt = /^[@＠]/.test(trimmedArg)
    if (looksLikePlainTextAt) {
        if (mentioned.length > 0) {
            return { ok: true, targets: mentioned }
        }
        const msg = official
            ? `❌ 当前消息中的「${trimmedArg}」仅包含纯文本，未携带对方 OpenID（QQ 官方机器人在未开启群全量消息或平台未下发 mentions 时无法通过 @ 获取其他群成员的 OpenID）。请直接传入对方 OpenID（#ai权限${action}${typeKeyword} <OpenID>），或在有消息缓存时引用回复对方消息后再执行。`
            : `❌ 未能从「${trimmedArg}」解析出有效的 @ 用户信息，请重新 @目标用户或直接输入用户 QQ 号 / OpenID`
        return { ok: false, targets: [], error: msg }
    }

    return {
        ok: false,
        targets: [],
        error: `❌ 用户ID格式不正确（${trimmedArg}），请输入有效的 QQ 号或官方机器人 OpenID，或在群聊中 @目标用户`
    }
}

export function applyAccessListChange(list, action, targets, event = null) {
    let next = normalizeIdArray(list)
    const changed = []
    const unchanged = []

    for (const target of targets) {
        const targetId = normalizePlatformIdForStorage(typeof target === 'string' ? target : target?.id)
        if (!targetId) continue
        if (action === '添加') {
            if (!matchesPlatformIdList(next, targetId, event)) {
                next.push(targetId)
                changed.push(target)
            } else {
                unchanged.push(target)
            }
        } else {
            const { next: filtered, removed } = removePlatformIdEntries(next, targetId, event)
            if (removed.length > 0) {
                next = filtered
                changed.push(target)
            } else {
                unchanged.push(target)
            }
        }
    }

    return { next, changed, unchanged }
}

export async function checkAccess(e) {
    if (e?.group_id && await isBotMuted(e)) {
        logger.debug(`[AI-Plugin] 机器人在群 ${e.group_id} 当前被禁言，跳过 AI 插件处理`)
        return false
    }

    if (e.isMaster) {
        return true
    }

    const config = getAccessConfig()
    const unauthorizedMsg = "抱歉哦，" + Config.AI_NAME + "暂时还不能在这里或为你提供这项服务呢~ (´-ω-`)"
    const userId = normalizePlatformId(e.user_id)
    const isGroup = e.isGroup === true || Boolean(e.group_id)

    // 用户黑名单全局拦截（无论群聊还是私聊）
    if (matchesPlatformIdList(config.blacklist_users, userId, e)) {
        logger.debug(`[AI-Plugin] 用户 ${userId} 在黑名单中，已忽略消息`)
        return false
    }

    if (isGroup) {
        const groupId = normalizePlatformId(e.group_id)
        // 白名单用户可以豁免群黑名单
        if (matchesPlatformIdList(config.whitelist_users, userId, e)) {
            return true
        }
        // 群黑名单拦截
        if (matchesPlatformIdList(config.blacklist_groups, groupId, e)) {
            logger.debug(`[AI-Plugin] 群 ${groupId} 在黑名单中，已忽略消息`)
            return false
        }
        // 白名单模式下，还需在白名单中才允许访问
        if (config.mode === 'whitelist') {
            if (!matchesPlatformIdList(config.whitelist_groups, groupId, e)) {
                logger.debug(`[AI-Plugin] 群 ${groupId} 不在白名单中，已忽略消息`)
                return false
            }
        }
    } else {
        // 私聊：白名单模式下还需在白名单中
        if (config.mode === 'whitelist') {
            if (!matchesPlatformIdList(config.whitelist_users, userId, e)) {
                if (typeof e.reply === 'function') await e.reply(unauthorizedMsg, normalizeReplyQuote(e, true))
                return false
            }
        }
    }

    return true
}
