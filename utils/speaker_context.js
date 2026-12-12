const LEGACY_GROUP_CONTEXT_START = '当时最近群聊上下文：'
const LEGACY_GROUP_CONTEXT_END = '注意：这是一段群聊公开上下文记录'

export const SPEAKER_ATTRIBUTION_RULE = '【说话人归属规则】输入中的每条事实必须保留原始说话人；说话人由昵称、平台用户 ID 或明确标注的 user_id 确定。禁止把 A 的发言、行为或偏好归到 B；无法确定说话人时必须标注“不确定”，不得猜测。'

function asText(value = '') {
    return String(value ?? '').trim()
}

export function buildSpeakerMeta({
    userId = '',
    nickname = '',
    isBot = false,
    scope = '',
    source = '',
    groupId = ''
} = {}) {
    const normalizedUserId = asText(userId)
    const normalizedNickname = asText(nickname)
    return {
        speaker_user_id: normalizedUserId,
        speaker_name: normalizedNickname || (isBot ? 'AI' : (normalizedUserId ? `用户${normalizedUserId}` : '未知用户')),
        speaker_is_bot: isBot === true,
        scope: asText(scope),
        source: asText(source),
        group_id: asText(groupId)
    }
}

export function buildEventSpeakerMeta(event = {}, options = {}) {
    const nickname = event?.sender?.card
        || event?.sender?.nickname
        || event?.member?.card
        || event?.member?.nickname
        || options.nickname
        || ''
    return buildSpeakerMeta({
        userId: options.userId || event?.user_id || '',
        nickname,
        isBot: options.isBot === true,
        scope: options.scope || (event?.group_id ? 'group' : 'private'),
        source: options.source || 'direct',
        groupId: event?.group_id || options.groupId || ''
    })
}

export function normalizeTurnMeta(turn = {}) {
    const raw = turn?.meta && typeof turn.meta === 'object' ? turn.meta : {}
    if (!raw.speaker_user_id && !raw.speaker_name && !raw.speaker_is_bot) return null
    return buildSpeakerMeta({
        userId: raw.speaker_user_id,
        nickname: raw.speaker_name,
        isBot: raw.speaker_is_bot === true,
        scope: raw.scope,
        source: raw.source,
        groupId: raw.group_id
    })
}

export function stripLegacyGroupContextMemory(text = '') {
    let value = String(text || '')
    value = value.replace(/\n=== 引用[^\n]*的消息 ===\n[\s\S]*?\n={10,}\n?/g, '\n').trim()
    if (!value.includes('【畅聊模式记录】')) return value
    const start = value.indexOf(LEGACY_GROUP_CONTEXT_START)
    if (start < 0) return value
    const tail = value.slice(start)
    const endOffset = tail.indexOf(LEGACY_GROUP_CONTEXT_END)
    const end = endOffset >= 0 ? start + endOffset : value.length
    return `${value.slice(0, start)}${value.slice(end)}`.trim()
}

export function getTurnText(turn = {}, options = {}) {
    const text = (Array.isArray(turn?.parts) ? turn.parts : [])
        .filter(part => part?.text !== undefined)
        .map(part => String(part.text || ''))
        .join(' ')
        .trim()
    return options.stripLegacyGroupContext === false ? text : stripLegacyGroupContextMemory(text)
}

export function getTurnSpeakerLabel(turn = {}, options = {}) {
    const meta = normalizeTurnMeta(turn)
    if (meta) {
        return meta.speaker_is_bot
            ? (options.aiName || meta.speaker_name || 'AI')
            : `${meta.speaker_name}${/^\d{5,12}$/.test(meta.speaker_user_id) ? `(QQ ${meta.speaker_user_id})` : (/^[a-f\d]{32}$/i.test(meta.speaker_user_id) ? `(OpenID ${meta.speaker_user_id})` : '')}`
    }
    if (turn?.role === 'model') return options.aiName || 'AI'
    const fallbackUserId = asText(options.defaultUserId)
    return fallbackUserId ? `用户(${/^\d{5,12}$/.test(fallbackUserId) ? `QQ ${fallbackUserId}` : (/^[a-f\d]{32}$/i.test(fallbackUserId) ? `OpenID ${fallbackUserId}` : fallbackUserId)})` : '用户(说话人未知)'
}

export function formatSpeakerAwareHistoryTurn(turn = {}, options = {}) {
    const text = getTurnText(turn)
    if (!text) return ''
    const source = getTurnChannelLabel(turn)
    return `${getTurnSpeakerLabel(turn, options)}: ${text}${source ? ` [来源：${source}]` : ''}`
}

export function getTurnChannelLabel(turn = {}) {
    const source = turn?.meta?.source
    if (source === 'mobile_chat') return '移动客户端'
    if (source === 'qq_official_bot') return turn?.meta?.scope === 'group' ? 'QQ 官方机器人群聊' : 'QQ 官方机器人私聊'
    if (['direct', 'direct_chat', 'fast_chat'].includes(source)) {
        return turn?.meta?.scope === 'group' ? 'QQ 群聊' : 'QQ 私聊'
    }
    return ''
}

const HISTORY_WEEKDAYS = Object.freeze(['星期日', '星期一', '星期二', '星期三', '星期四', '星期五', '星期六'])

function formatEpochMsToBeijingMinute(epochMs) {
    const date = new Date(epochMs)
    if (Number.isNaN(date.getTime())) return ''
    const parts = new Intl.DateTimeFormat('en-CA', {
        timeZone: 'Asia/Shanghai',
        year: 'numeric',
        month: '2-digit',
        day: '2-digit',
        hour: '2-digit',
        minute: '2-digit',
        hourCycle: 'h23'
    }).formatToParts(date)
    const values = Object.fromEntries(parts.filter(part => part.type !== 'literal').map(part => [part.type, part.value]))
    const weekday = HISTORY_WEEKDAYS[new Date(Date.UTC(Number(values.year), Number(values.month) - 1, Number(values.day))).getUTCDay()] || ''
    return `${values.year}-${values.month}-${values.day} ${values.hour}:${values.minute}${weekday ? ` ${weekday}` : ''}`
}

export function formatTurnTimestampForModel(turn = {}, defaultZone = 'Z') {
    const rawMetaMs = turn?.meta?.created_at_ms
    if (rawMetaMs !== null && rawMetaMs !== undefined && rawMetaMs !== '' && typeof rawMetaMs !== 'boolean') {
        const num = Number(rawMetaMs)
        if (Number.isFinite(num) && num >= 946684800000 && num <= Number.MAX_SAFE_INTEGER) {
            const formatted = formatEpochMsToBeijingMinute(Math.trunc(num))
            if (formatted) return formatted
        }
    }
    if (typeof turn?.created_at === 'string') {
        const raw = turn.created_at.trim()
        if (raw) {
            const normalized = raw.includes('T') ? raw : raw.replace(' ', 'T')
            const hasZone = /(?:Z|[+-]\d{2}:?\d{2})$/i.test(normalized)
            const zone = defaultZone === '+08:00' ? '+08:00' : 'Z'
            const parsed = Date.parse(hasZone ? normalized : `${normalized}${zone}`)
            if (Number.isFinite(parsed) && parsed >= 946684800000) {
                const formatted = formatEpochMsToBeijingMinute(Math.trunc(parsed))
                if (formatted) return formatted
            }
        }
    }
    const dateStr = typeof turn?.date_str === 'string' ? turn.date_str.trim() : ''
    const match = dateStr.match(/^(\d{4})-(\d{2})-(\d{2})$/)
    if (match) {
        const weekday = HISTORY_WEEKDAYS[new Date(Date.UTC(Number(match[1]), Number(match[2]) - 1, Number(match[3]))).getUTCDay()] || ''
        return weekday ? `${dateStr} ${weekday}` : dateStr
    }
    return ''
}

export function toModelHistoryTurn(turn = {}, options = {}) {
    const opts = options && typeof options === 'object' ? options : {}
    const source = getTurnChannelLabel(turn)
    const parts = Array.isArray(turn?.parts) ? turn.parts.map(part => ({ ...part })) : []
    if (opts.includeTimestamp === true) {
        const timeLabel = formatTurnTimestampForModel(turn, opts.createdAtOffset || 'Z')
        if (source && timeLabel) {
            parts.unshift({ text: `【历史对话来源：${source} · 时间：${timeLabel}】` })
        } else if (source) {
            parts.unshift({ text: `【历史对话来源：${source}】` })
        } else if (timeLabel) {
            parts.unshift({ text: `【历史对话时间：${timeLabel}】` })
        }
    } else if (source) {
        parts.unshift({ text: `【历史对话来源：${source}】` })
    }
    return { role: turn?.role === 'model' ? 'model' : 'user', parts }
}

export function stripLeadingHistorySourceMarker(text = '') {
    return String(text ?? '').replace(/^\s*【历史对话(?:来源|时间)：[^\r\n】]+】[ \t]*/u, '').trimStart()
}

export function toModelHistory(history = [], options = {}) {
    const opts = options && typeof options === 'object' ? options : {}
    return (Array.isArray(history) ? history : []).map(turn => toModelHistoryTurn(turn, opts))
}
