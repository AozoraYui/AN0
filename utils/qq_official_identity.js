import { getMobileAccountStore, MobileAccountError } from './mobile_account_store.js'
import { pluginLogger as logger } from './plugin_logger.js'
import { isQQOfficialBot } from './platform_compat.js'

const CONTROL_MESSAGE_PATTERN = /^#ai官方(?:申请绑定|绑定申请|批准绑定|拒绝绑定|绑定码|绑定|解绑)/i
const TOKEN_TTL_MS = 5 * 60 * 1000
const issueAttempts = new Map()
const bindAttempts = new Map()
const requestAttempts = new Map()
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
    const apply = text.match(/^#ai官方申请绑定\s*(\d{5,12})$/i)
    const requestList = text.match(/^#ai官方绑定申请列表(?:\s+([1-9]\d{0,2}))?$/i)
    const approve = text.match(/^#ai官方批准绑定\s+([a-f0-9]{12})\s+(\d{5,12})$/i)
    const reject = text.match(/^#ai官方拒绝绑定\s+([a-f0-9]{12})$/i)
    const bind = text.match(/^#ai官方绑定\s+([A-Za-z0-9_-]{32})$/i)
    const unbind = /^#ai官方解绑$/i.test(text)
    const adminUnbind = text.match(/^#ai官方解绑QQ\s+(\d{5,12})$/i)
    if (!issue && !apply && !requestList && !approve && !reject && !bind && !unbind && !adminUnbind) return false

    // Never persist identity-control messages in memory or outbound message history, including
    // malformed/denied administrative attempts.
    event._aiPluginSensitiveIdentityMessage = true

    if (requestList || approve || reject || adminUnbind) {
        if (event?.isMaster !== true) {
            await event.reply('只有 Yunzai 主人可以查看或处理官方机器人绑定申请。')
            return true
        }
        if (!isPrivateMessage(event)) {
            await event.reply('为保护账号关联信息，请在私聊中执行此管理员命令。')
            return true
        }
        try {
            store ||= getMobileAccountStore()
            if (requestList) {
                const page = Number(requestList[1] || 1)
                const { requests, hasMore } = await store.listPendingQQOfficialIdentityRequests(10, (page - 1) * 10)
                if (!requests.length) {
                    await event.reply(page === 1 ? '当前没有待审核的 QQ 官方机器人绑定申请。' : `第 ${page} 页没有待审核申请。`)
                    return true
                }
                const lines = requests.map(request => {
                    const openIdSuffix = String(request.open_id).slice(-6)
                    const createdAt = new Date(request.created_at).toLocaleString('zh-CN', { timeZone: 'Asia/Shanghai', hour12: false })
                    return `申请 ${request.request_id} | 自报 QQ ${request.qq_user_id} | 机器人 ${request.bot_id} | OpenID 尾号 ${openIdSuffix} | ${createdAt}`
                })
                await event.reply(`待审核申请（第 ${page} 页；QQ 号为用户自报，非平台验证）：\n${lines.join('\n')}\n批准需发送：#ai官方批准绑定 <申请编号> <QQ号>\n拒绝需发送：#ai官方拒绝绑定 <申请编号>${hasMore ? `\n下一页：#ai官方绑定申请列表 ${page + 1}` : ''}`)
                return true
            }
            if (approve) {
                const result = await store.approveQQOfficialIdentityRequest(approve[1], approve[2])
                if (result.expired) {
                    await event.reply('该申请已过期，请让用户重新提交。')
                    return true
                }
                await event.reply(`已批准申请 ${result.requestId}，关联至 QQ ${result.qqUserId}。个人记忆现可互通，但不会获得 Yunzai 主人或其他额外权限。提醒：这是管理员接受用户自报信息，不代表 QQ 平台核验了账号归属。请申请人在官方机器人私聊重新发起对话。`)
                return true
            }
            if (reject) {
                const result = await store.rejectQQOfficialIdentityRequest(reject[1])
                await event.reply(result.expired ? `申请 ${reject[1]} 已过期。` : `已拒绝申请 ${reject[1]}。`)
                return true
            }
            const removed = await store.unbindQQOfficialIdentityByQq(adminUnbind[1])
            await event.reply(removed ? `已解除 QQ ${adminUnbind[1]} 的 QQ 官方机器人身份关联。既有记忆不会删除。` : `QQ ${adminUnbind[1]} 当前没有 QQ 官方机器人身份关联。`)
        } catch (error) {
            await event.reply(error instanceof MobileAccountError ? error.message : '管理员操作失败，请稍后重试。')
        }
        return true
    }

    // All identity linking actions are private-only. The old two-channel pairing flow remains
    // available, while the approval flow works when the user's regular QQ/OneBot is offline.
    if (!isPrivateMessage(event)) {
        await event.reply('为保护账号安全，请在与机器人私聊时使用此绑定命令。')
        return true
    }

    const official = isQQOfficialBot(event)
    try {
        store ||= getMobileAccountStore()
        if (apply) {
            if (!official) {
                await event.reply('请在 QQ 官方机器人私聊中发送：#ai官方申请绑定 <你的QQ号>')
                return true
            }
            const openId = String(event.user_id || '').trim()
            const botId = officialBotId(event)
            if (!botId || !openId || !allowAttempt(requestAttempts, `${botId}:${openId}`, 3, 60 * 60 * 1000)) {
                await event.reply('申请过于频繁或身份无效，请稍后再试。')
                return true
            }
            const request = await store.createQQOfficialIdentityRequest(botId, openId, apply[1])
            if (!request.existing) {
                try { logger.info(`[AI-Plugin] 收到 QQ 官方机器人身份绑定申请（编号 ${request.requestId}），请 Yunzai 主人私聊执行 #ai官方绑定申请列表 审核。`) } catch {}
            }
            await event.reply(`绑定申请${request.existing ? '已在审核中' : '已提交'}，编号：${request.requestId}。你填写的 QQ ${request.qqUserId} 将由 Yunzai 主人审核，申请 2 小时后过期。审核通过前不会共享记忆。注意：官方机器人无法验证你填写的 QQ 号是否属于你。`)
            return true
        }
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
            await event.reply(`QQ ${qq} 的官方机器人绑定码（5 分钟内有效、仅可使用一次）：\n${pairing.token}\n请在你本人控制的 QQ 官方机器人私聊中发送：#ai官方绑定 ${pairing.token}`)
            return true
        }
        if (!official) {
            await event.reply('请在 QQ 官方机器人私聊中完成此操作。')
            return true
        }
        const openId = String(event.user_id || '').trim()
        const botId = officialBotId(event)
        if (!botId || !openId || !allowAttempt(bindAttempts, `${botId}:${openId}`, 10, TOKEN_TTL_MS)) {
            await event.reply('绑定请求过于频繁或用户身份无效，请稍后再试。')
            return true
        }
        if (bind) {
            const result = await store.bindQQOfficialOpenId(botId, openId, bind[1])
            await event.reply(`绑定成功：QQ ${result.qqUserId} 与当前官方机器人身份已关联。之后个人记忆将互通；会话仍会标记为官方机器人来源。`)
            return true
        }
        const removed = await store.unbindQQOfficialOpenId(botId, openId)
        await event.reply(removed ? '已解除当前官方机器人身份与 QQ 的关联；此前记忆数据不会删除。' : '当前官方机器人身份尚未绑定 QQ。')
    } catch (error) {
        await event.reply(error instanceof MobileAccountError ? error.message : '绑定操作失败，请稍后重试。')
    }
    return true
}
