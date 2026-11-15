import { getMobileAccountStore, MobileAccountError } from './mobile_account_store.js'
import { pluginLogger as logger } from './plugin_logger.js'
import { isQQOfficialBot } from './platform_compat.js'

const CONTROL_MESSAGE_PATTERN = /^#ai官方(?:绑定码|绑定(?:\s|$)|解绑)/i
const TOKEN_TTL_MS = 5 * 60 * 1000
const issueAttempts = new Map()
const bindAttempts = new Map()
let lastStoreWarningAt = 0

function isPrivateMessage(event = {}) {
    if (event.group_id) return false
    return event.isPrivate === true
        || String(event.message_type || '').toLowerCase() === 'private'
        || Boolean(event.user_id)
}

function allowAttempt(map, key, limit, windowMs, now = Date.now()) {
    const current = map.get(key)
    if (!current || current.until <= now) {
        if (map.size >= 4096) {
            for (const [id, entry] of map) if (entry.until <= now) map.delete(id)
            if (map.size >= 4096) map.delete(map.keys().next().value)
        }
        map.set(key, { count: 1, until: now + windowMs })
        return true
    }
    if (current.count >= limit) return false
    current.count++
    return true
}

export function isQQOfficialIdentityControlMessage(value = '') {
    return CONTROL_MESSAGE_PATTERN.test(String(value || '').trim())
}

function officialBotId(event = {}) {
    const candidate = event.self_id ?? event.bot?.self_id ?? event.bot?.uin
    if (typeof candidate === 'number' && !Number.isSafeInteger(candidate)) return ''
    return String(candidate ?? '').trim()
}

function isQQNumberAdapter(event = {}) {
    if (isQQOfficialBot(event)) return false
    const adapter = event.bot?.adapter
    const name = String(adapter?.id || adapter?.name || '').toLowerCase()
    return /onebot|icqq|oicq|napcat|lagrange|shamrock/.test(name)
        || /^(qq|qqnt)$/.test(name)
}

export async function resolveMemoryUserId(event = {}, { store } = {}) {
    const openId = String(event.user_id ?? '').trim()
    if (!openId || !isQQOfficialBot(event)) return openId
    try {
        store ||= getMobileAccountStore()
        return await store.getQQForOfficialOpenId(officialBotId(event), openId) || openId
    } catch (error) {
        if (Date.now() - lastStoreWarningAt >= 60_000) {
            lastStoreWarningAt = Date.now()
            logger.warn(`[AI-Plugin] 查询官方机器人身份绑定失败，暂按 OpenID 使用记忆: ${error.message}`)
        }
        return openId
    }
}

export async function handleQQOfficialIdentityCommand(event, { store } = {}) {
    const text = String(event?.msg || '').trim()
    const issue = /^#ai官方绑定码$/i.test(text)
    const bind = text.match(/^#ai官方绑定\s+([A-Za-z0-9_-]{32})$/i)
    const unbind = /^#ai官方解绑$/i.test(text)
    const adminUnbind = text.match(/^#ai官方解绑QQ\s+(\d{5,12})$/i)
    if (!issue && !bind && !unbind && !adminUnbind) return false

    if (adminUnbind) {
        if (event?.isMaster !== true) {
            await event.reply('只有 Yunzai 主人可以解除指定 QQ 的官方机器人身份关联。')
            return true
        }
        if (!isPrivateMessage(event)) {
            await event.reply('为避免泄露账号关联信息，请在私聊中执行管理员解绑。')
            return true
        }
        try {
            store ||= getMobileAccountStore()
            const removed = await store.unbindQQOfficialIdentityByQq(adminUnbind[1])
            event._aiPluginSensitiveIdentityMessage = true
            await event.reply(removed ? `已解除 QQ ${adminUnbind[1]} 的 QQ 官方机器人身份关联。既有记忆不会删除。` : `QQ ${adminUnbind[1]} 当前没有 QQ 官方机器人身份关联。`)
        } catch (error) {
            await event.reply(error instanceof MobileAccountError ? error.message : '管理员解绑失败，请稍后重试。')
        }
        return true
    }

    // The pairing secret must cross two authenticated private conversations; never issue or
    // accept it in a group where it could be disclosed to bystanders.
    if (!isPrivateMessage(event)) {
        await event.reply('为保护账号安全，请在与机器人私聊时使用此绑定命令。')
        return true
    }

    const official = isQQOfficialBot(event)
    try {
        store ||= getMobileAccountStore()
        if (issue) {
            if (!isQQNumberAdapter(event) || !/^\d{5,12}$/.test(String(event.user_id || ''))) {
                await event.reply('请从已有普通 QQ/OneBot 私聊发送 #ai官方绑定码，再将返回的绑定码提交给官方机器人。')
                return true
            }
            const qq = String(event.user_id)
            if (!allowAttempt(issueAttempts, qq, 5, 60 * 60 * 1000)) {
                await event.reply('绑定码申请过于频繁，请稍后再试。')
                return true
            }
            const pairing = await store.createQQOfficialIdentityToken(qq)
            event._aiPluginSensitiveIdentityMessage = true
            await event.reply(`QQ ${qq} 的官方机器人绑定码（5 分钟内有效、仅可使用一次）：\n${pairing.token}\n请在你本人控制的 QQ 官方机器人私聊中发送：#ai官方绑定 ${pairing.token}`)
            return true
        }
        if (!official) {
            await event.reply('请在 QQ 官方机器人私聊中完成此操作。')
            return true
        }
        const openId = String(event.user_id || '').trim()
        const botId = officialBotId(event)
        if (!botId || !openId || !allowAttempt(bindAttempts, openId, 10, TOKEN_TTL_MS)) {
            await event.reply('绑定请求过于频繁或用户身份无效，请稍后再试。')
            return true
        }
        if (bind) {
            const result = await store.bindQQOfficialOpenId(botId, openId, bind[1])
            event._aiPluginSensitiveIdentityMessage = true
            await event.reply(`绑定成功：QQ ${result.qqUserId} 与当前官方机器人身份已关联。之后个人记忆将互通；会话仍会标记为官方机器人来源。`)
            return true
        }
        const removed = await store.unbindQQOfficialOpenId(botId, openId)
        event._aiPluginSensitiveIdentityMessage = true
        await event.reply(removed ? '已解除当前官方机器人身份与 QQ 的关联；此前记忆数据不会删除。' : '当前官方机器人身份尚未绑定 QQ。')
    } catch (error) {
        event._aiPluginSensitiveIdentityMessage = true
        await event.reply(error instanceof MobileAccountError ? error.message : '绑定操作失败，请稍后重试。')
    }
    return true
}
