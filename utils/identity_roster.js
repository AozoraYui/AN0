import { getMobileAccountStore } from './mobile_account_store.js'
import { isQQOfficialBot } from './platform_compat.js'
import { pluginLogger as logger } from './plugin_logger.js'

let lastLookupWarningAt = 0

function cleanId(value) {
    return String(value ?? '').replace(/[\x00-\x1f\x7f]/g, '').trim().slice(0, 128)
}

function officialBotId(event = {}) {
    return cleanId(event.self_id ?? event.bot?.self_id ?? event.bot?.uin)
}

function isQQNumberAdapter(event = {}) {
    if (isQQOfficialBot(event)) return false
    const adapter = event.bot?.adapter
    const name = String(adapter?.id || adapter?.name || '').toLowerCase()
    return /onebot|icqq|oicq|napcat|lagrange|shamrock/.test(name) || /^(qq|qqnt)$/.test(name)
}

function formatIdentityContext(currentSession, identityMap = null) {
    const currentId = cleanId(currentSession?.platform_user_id)
    if (!currentSession?.platform || !currentId) return ''
    const currentIdentity = {
        platform: currentSession.platform,
        ...(currentSession.platform === 'mobile_client'
            ? { account_id: currentId }
            : currentSession.platform === 'qq_official_bot'
                ? { open_id: currentId }
                : { user_id: currentId }),
        ...(currentSession.bot_id ? { bot_id: cleanId(currentSession.bot_id) } : {})
    }
    const verifiedIdentities = identityMap?.verified_identities || []
    const allIdentities = [...verifiedIdentities, currentIdentity]
    const uniqueIdentities = [...new Map(allIdentities.map(identity => [
        `${identity.platform}:${identity.bot_id || ''}:${identity.user_id || identity.open_id || identity.account_id || ''}`,
        identity
    ])).values()]
    const data = {
        current_session: {
            platform: currentSession.platform,
            platform_user_id: currentId,
            ...(currentSession.bot_id ? { bot_id: cleanId(currentSession.bot_id) } : {}),
            ...(currentSession.username ? { username: cleanId(currentSession.username) } : {})
        },
        ...(identityMap?.canonical_user_id ? { canonical_user_id: identityMap.canonical_user_id } : {}),
        verified_same_person: Boolean(identityMap && uniqueIdentities.length > 1),
        verified_identities: uniqueIdentities
    }
    return `【服务端身份映射】以下为私聊当前发言者的身份元数据。跨平台关联仅来自服务端已验证的绑定记录；只有明确列出的身份属于同一用户，未列出的账号不得依据昵称或聊天内容推断。可用 canonical_user_id 连续理解同一人的历史，但不要主动向其他人披露账号关联，也不要在用户未询问时复述原始平台 ID。\n${JSON.stringify(data)}`
}

async function warnLookupFailure(error) {
    if (Date.now() - lastLookupWarningAt < 60_000) return
    lastLookupWarningAt = Date.now()
    logger.warn(`[AI-Plugin] 查询服务端身份映射失败，本轮仅提供当前平台身份: ${String(error?.message || error).slice(0, 200)}`)
}

export async function buildEventIdentityContext(event = {}, { store } = {}) {
    const userId = cleanId(event.user_id)
    const messageType = String(event.message_type || '').toLowerCase()
    const isPrivate = event.isPrivate === true || messageType === 'private'
    if (!userId || event.group_id || messageType === 'group' || !isPrivate) return ''

    let currentSession
    let identityMap = null
    if (isQQOfficialBot(event)) {
        currentSession = { platform: 'qq_official_bot', platform_user_id: userId, bot_id: officialBotId(event) }
        try {
            store ||= getMobileAccountStore()
            identityMap = await store.getVerifiedIdentityMapForOfficialOpenId(currentSession.bot_id, userId)
        } catch (error) { await warnLookupFailure(error) }
    } else if (isQQNumberAdapter(event) && /^\d{5,12}$/.test(userId)) {
        currentSession = { platform: 'qq', platform_user_id: userId }
        try {
            store ||= getMobileAccountStore()
            identityMap = await store.getVerifiedIdentityMapForQQ(userId)
        } catch (error) { await warnLookupFailure(error) }
    } else {
        const adapter = event.bot?.adapter
        currentSession = {
            platform: cleanId(adapter?.id || adapter?.name || 'unknown_platform').toLowerCase() || 'unknown_platform',
            platform_user_id: userId
        }
    }
    return formatIdentityContext(currentSession, identityMap)
}

export async function buildMobileIdentityContext(account = {}, { store } = {}) {
    const accountId = cleanId(account.id).toLowerCase()
    if (!accountId) return ''
    const currentSession = {
        platform: 'mobile_client',
        platform_user_id: accountId,
        username: account.username
    }
    let identityMap = null
    try {
        store ||= getMobileAccountStore()
        identityMap = await store.getVerifiedIdentityMapForMobileAccount(accountId)
    } catch (error) { await warnLookupFailure(error) }
    return formatIdentityContext(currentSession, identityMap)
}
