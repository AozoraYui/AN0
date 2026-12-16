/**
 * Platform compatibility helpers shared by protocol-specific integrations.
 * Keep platform IDs as opaque strings: QQ OpenIDs are not QQ numbers.
 */
export function normalizePlatformId(value) {
    return String(value ?? '').trim()
}

const RAW_OPENID_PATTERN = /^[a-f\d]{32}$/i
const PREFIXED_OPENID_PATTERN = /^(\d{5,20})([:_\uF03A-])([a-f\d]{32})$/i

export function isSupportedPlatformId(value) {
    const id = normalizePlatformId(value)
    if (/^\d{5,20}$/.test(id)) return true
    if (RAW_OPENID_PATTERN.test(id)) return true
    if (PREFIXED_OPENID_PATTERN.test(id)) return true
    if (/^qg_[a-z\d_:\uF03A-]{1,120}$/i.test(id)) return true
    return false
}

export function normalizePlatformIdForStorage(value) {
    const id = normalizePlatformId(value)
    if (!id) return ''
    if (RAW_OPENID_PATTERN.test(id)) return id.toUpperCase()
    const prefixed = id.match(PREFIXED_OPENID_PATTERN)
    if (prefixed) return `${prefixed[1]}${prefixed[2]}${prefixed[3].toUpperCase()}`
    return id
}

export function stripOfficialBotSelfPrefix(value, event = null) {
    const normalized = normalizePlatformIdForStorage(value)
    if (!normalized || !event || !isQQOfficialBot(event)) return ''
    if (RAW_OPENID_PATTERN.test(normalized)) return normalized

    const selfId = normalizePlatformId(event.self_id ?? event.bot?.self_id ?? event.bot?.uin)
    const adapter = event.bot?.adapter
    if (typeof adapter?.stripSelfId === 'function' && selfId) {
        try {
            const stripped = normalizePlatformIdForStorage(adapter.stripSelfId(normalized, selfId))
            if (RAW_OPENID_PATTERN.test(stripped)) return stripped
        } catch {
            // Fall through to explicit prefix matching below.
        }
    }

    const prefixed = normalized.match(PREFIXED_OPENID_PATTERN)
    if (!prefixed) return ''
    const knownPrefixes = new Set(
        [selfId, normalizePlatformId(event.bot?.info?.appid)].filter(Boolean)
    )
    return knownPrefixes.has(prefixed[1]) ? prefixed[3].toUpperCase() : ''
}

export function buildPlatformIdMatchKeys(value, event = null) {
    const keys = new Set()
    const normalized = normalizePlatformIdForStorage(value)
    if (!normalized) return keys
    keys.add(normalized)
    if (event && isQQOfficialBot(event)) {
        const bare = stripOfficialBotSelfPrefix(normalized, event)
        if (bare) keys.add(bare)
    }
    return keys
}

export function findPlatformIdIndex(list, value, event = null) {
    if (!Array.isArray(list) || list.length === 0) return -1
    const targetKeys = buildPlatformIdMatchKeys(value, event)
    if (targetKeys.size === 0) return -1
    for (let i = 0; i < list.length; i++) {
        const entryKeys = buildPlatformIdMatchKeys(list[i], event)
        for (const key of entryKeys) {
            if (targetKeys.has(key)) return i
        }
    }
    return -1
}

export function matchesPlatformIdList(list, value, event = null) {
    return findPlatformIdIndex(list, value, event) !== -1
}

export function removePlatformIdEntries(list, value, event = null) {
    if (!Array.isArray(list) || list.length === 0) return { next: [], removed: [] }
    const targetKeys = buildPlatformIdMatchKeys(value, event)
    if (targetKeys.size === 0) return { next: [...list], removed: [] }
    const next = []
    const removed = []
    for (const item of list) {
        const entryKeys = buildPlatformIdMatchKeys(item, event)
        let matched = false
        for (const key of entryKeys) {
            if (targetKeys.has(key)) {
                matched = true
                break
            }
        }
        if (matched) removed.push(normalizePlatformId(item))
        else next.push(item)
    }
    return { next, removed }
}

export function isQQOfficialBot(botOrEvent) {
    const bot = botOrEvent?.bot || botOrEvent
    const adapter = bot?.adapter
    return String(adapter?.id || adapter?.name || '').toLowerCase() === 'qqbot'
        && Boolean(bot?.sdk || botOrEvent?.bot?.sdk)
}

export function normalizeReplyQuote(event, quote = false) {
    // QQ 官方群 Bot 的被动回复由适配器消息池管理，通用 reply segment 会被转换成
    // 不可用于群消息 API 的 msg_id；关闭自动引用仍可正常被动回复。私聊引用行为不变。
    return isQQOfficialBot(event) && Boolean(event?.group_id) ? false : quote
}

export function getAdapterId(event = {}, value) {
    const id = normalizePlatformId(value)
    if (!id) return id
    if (!isQQOfficialBot(event) && /^\d+$/.test(id)) {
        const numeric = Number(id)
        if (Number.isSafeInteger(numeric)) return numeric
    }
    return id
}

export function pickEventGroup(event = {}) {
    if (event.group) return event.group
    const groupId = normalizePlatformId(event.group_id)
    if (!groupId || typeof event.bot?.pickGroup !== 'function') return null
    try {
        // Official bot IDs are opaque strings; OneBot keeps its historical numeric behavior.
        return event.bot.pickGroup(getAdapterId(event, groupId))
    } catch {
        return null
    }
}

export function pickGroupMember(group, event = {}, userId) {
    const id = normalizePlatformId(userId)
    if (!id) return null
    try {
        if (typeof group?.pickMember === 'function') return group.pickMember(getAdapterId(event, id))
        const groupId = normalizePlatformId(event.group_id)
        if (groupId && typeof event.bot?.pickMember === 'function') return event.bot.pickMember(getAdapterId(event, groupId), getAdapterId(event, id))
    } catch {
        // The caller can fall back to an adapter API if one exists.
    }
    return null
}

export function getBotEntries(botRegistry = globalThis.Bot) {
    if (!botRegistry || typeof botRegistry !== 'object') return []
    const ids = Array.isArray(botRegistry.uin)
        ? botRegistry.uin
        : Object.keys(botRegistry).filter(key => botRegistry[key]?.adapter)
    return [...new Set(ids.map(String))]
        .map(id => [id, botRegistry[id]])
        .filter(([, bot]) => bot && typeof bot === 'object')
}

export function findCachedBotAvatar(userId, botRegistry = globalThis.Bot) {
    const id = normalizePlatformId(userId)
    if (!id) return ''
    for (const [botId, bot] of getBotEntries(botRegistry)) {
        const candidates = new Set([id])
        const adapter = bot.adapter
        try {
            const rawId = typeof adapter?.rawId === 'function' ? adapter.rawId(id) : id
            if (rawId) candidates.add(String(rawId))
            if (typeof adapter?.makeId === 'function' && rawId) candidates.add(String(adapter.makeId(botId, rawId)))
        } catch {
            // Continue with exact IDs already available.
        }

        for (const key of candidates) {
            const avatar = bot.fl?.get?.(key)?.avatar
            if (isHttpUrl(avatar)) return avatar
        }
        for (const memberMap of bot.gml?.values?.() || []) {
            if (!memberMap?.get) continue
            for (const key of candidates) {
                const avatar = memberMap.get(key)?.avatar
                if (isHttpUrl(avatar)) return avatar
            }
        }
    }
    return ''
}

function isHttpUrl(value) {
    try {
        const url = new URL(String(value || ''))
        return url.protocol === 'https:' || url.protocol === 'http:'
    } catch {
        return false
    }
}

export function getEventPlatformSource(event = {}) {
    const adapter = event?.bot?.adapter
    const rawName = String(adapter?.id || adapter?.name || '').trim().toLowerCase()
    if (isQQOfficialBot(event) || rawName === 'qqbot') return 'qq_official_bot'
    if (/onebot|icqq|oicq|napcat|lagrange|shamrock/.test(rawName) || /^(qq|qqnt)$/.test(rawName)) return 'qq'
    return rawName.replace(/[^a-z0-9_-]/g, '').slice(0, 32) || 'unknown_platform'
}

export function getEventPlatformName(event = {}) {
    const source = getEventPlatformSource(event)
    if (source === 'qq') return 'QQ'
    if (source === 'qq_official_bot') return 'QQ官方Bot'
    const adapter = event?.bot?.adapter
    return String(adapter?.name || adapter?.id || '未知平台').replace(/[\x00-\x1f\x7f]/g, '').slice(0, 48)
}

const QQ_OFFICIAL_ATTACHMENT_TAG_RE = /<attachmentType\s*=\s*(?:"[^"]*"|'[^']*'|[^\s,>]+)(?:(?:\s*,\s*|\s+)[a-zA-Z0-9_-]+\s*=\s*(?:"[^"]*"|'[^']*'|[^\s,>]+))*\s*\/?>/gi

export function stripQQOfficialAttachmentTags(text = '') {
    const raw = String(text ?? '')
    if (!raw || !raw.toLowerCase().includes('<attachmenttype')) return raw
    return raw
        .replace(QQ_OFFICIAL_ATTACHMENT_TAG_RE, '')
        .replace(/[ \t]+\n/g, '\n')
        .replace(/\n{3,}/g, '\n\n')
        .trim()
}

export const QQ_OFFICIAL_NO_URL_PROMPT = 'QQ 官方机器人平台禁止在消息中发送网址链接；引用网页来源时只写网站/媒体名称和文章标题，绝对不要输出 http://、https:// 或任何裸域名链接。'

const QQ_OFFICIAL_WEB_TLD_RE = /(?<![@\w/.-])((?:www\.)?[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)*\.(?:com|cn|org|net|gov|edu|io|ai|dev|app|run|top|xyz|tv|me|co|info|biz|cc|hk|tw|jp|uk|de|fr|ru|gg|vip|club|site|online|tech|store|shop|wiki|news)(?:\.(?:cn|hk|tw|uk|jp))?)(?=\/|\?|#|\s|$|[，。；！？、,;:!?)）\]】"'`>])/gi

function defangDomain(domain = '') {
    return String(domain || '').replace(/\./g, '·')
}

function defangUrl(rawUrl = '') {
    const cleaned = String(rawUrl || '').trim()
    if (!cleaned) return ''
    try {
        const parsed = new URL(cleaned)
        const host = defangDomain(parsed.hostname)
        return host || cleaned.replace(/^(?:https?|wss?):\/\//i, '').replace(/\./g, '·')
    } catch {
        return cleaned.replace(/^(?:https?|wss?):\/\//i, '').replace(/\./g, '·')
    }
}

export function sanitizeQQOfficialUrls(text = '') {
    let value = String(text ?? '')
    if (!value) return value

    // 1. Markdown 链接 [标题](https://...) -> 保留标题；若标题本身也是链接则脱链
    value = value.replace(/\[([^\]]+)\]\(\s*(https?:\/\/[^)\s]+)\s*\)/gi, (_, label, url) => {
        const trimmedLabel = String(label || '').trim()
        if (!trimmedLabel || /^https?:\/\//i.test(trimmedLabel) || /^[a-z0-9-]+(?:\.[a-z0-9-]+)+(?:\/.*)?$/i.test(trimmedLabel)) {
            return defangUrl(url)
        }
        return trimmedLabel
    })

    // 2. 括号内仅包裹纯链接（如“网易新闻（https://...）”）-> 直接移除整组括号
    value = value.replace(/[（(]\s*(?:https?|wss?):\/\/[^\s<>()（）\[\]"'，。；！？、]+\s*[）)]/gi, '')

    // 3. 其余显式 http(s):// 或 ws(s):// 链接 -> 去掉协议头并把域名中的点替换为中点，保留末尾标点
    value = value.replace(/(?:https?|wss?):\/\/[^\s<>()（）\[\]"'，。；！？、]+/gi, match => {
        const trail = match.match(/[.,;:!?]+$/)?.[0] || ''
        const core = trail ? match.slice(0, -trail.length) : match
        return defangUrl(core) + trail
    })

    // 4. 裸域名（限定常见 Web 顶级域，不误伤 Node.js / app.js / 24.22.1 / 邮箱）
    value = value.replace(QQ_OFFICIAL_WEB_TLD_RE, domain => defangDomain(domain))

    // 5. 清理移除链接后可能遗留的空括号与行尾空格
    value = value
        .replace(/[（(]\s*[）)]/g, '')
        .replace(/[ \t]+\n/g, '\n')
        .replace(/\n{3,}/g, '\n\n')
    return value.trim()
}
