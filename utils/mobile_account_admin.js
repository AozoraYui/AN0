import { getMobileAccountStore, MobileAccountError } from './mobile_account_store.js'
import { writeMobileConsoleSecret } from './mobile_ws_security.js'
import { isQQOfficialBot } from './platform_compat.js'
import { formatShortId, pluginLogger as logger } from './plugin_logger.js'

const MOBILE_SELF_BIND_PREFIX_PATTERN = /^#(?:an0绑定|ai移动端绑定)(?:\s|$)/i
const MOBILE_SELF_BIND_COMMAND_PATTERN = /^#(?:an0绑定|ai移动端绑定)\s+([a-z0-9_.-]{3,32})\s+([A-Za-z0-9]{4}-?[A-Za-z0-9]{4})\s*$/i
const SELF_BIND_RATE_WINDOW_MS = 5 * 60 * 1000
const SELF_BIND_RATE_LIMIT = 5
const selfBindAttempts = new Map()

function allowSelfBindAttempt(key, now = Date.now()) {
    if (selfBindAttempts.size > 1024) {
        for (const [k, record] of selfBindAttempts) {
            if (record.expiresAt <= now) selfBindAttempts.delete(k)
        }
    }
    const existing = selfBindAttempts.get(key)
    if (!existing || existing.expiresAt <= now) {
        selfBindAttempts.set(key, { count: 1, expiresAt: now + SELF_BIND_RATE_WINDOW_MS })
        return true
    }
    if (existing.count >= SELF_BIND_RATE_LIMIT) return false
    existing.count += 1
    return true
}

export function isMobileQqBindControlMessage(value = '') {
    return MOBILE_SELF_BIND_PREFIX_PATTERN.test(String(value || '').trim())
}

export async function handleMobileQqSelfBindCommand(event, { store, server, clock = () => Date.now() } = {}) {
    const raw = String(event?.msg || '').trim()
    if (!isMobileQqBindControlMessage(raw)) return false
    event._aiPluginSensitiveIdentityMessage = true

    if (isQQOfficialBot(event)) {
        await event.reply('请使用普通 QQ（私聊或机器人所在群聊）发送该验证指令；官方机器人通道无法核验真实 QQ 号。')
        return true
    }

    const senderQq = String(event?.user_id ?? '').trim()
    if (!/^\d{5,12}$/.test(senderQq)) {
        await event.reply('当前渠道未能获取有效数字 QQ 号，请通过普通 QQ 会话发送验证指令。')
        return true
    }

    const match = raw.match(MOBILE_SELF_BIND_COMMAND_PATTERN)
    if (!match) {
        await event.reply('格式：#an0绑定 <移动端用户名> <验证码>\n请先在 AN0 客户端「设置 → 绑定 QQ 记忆」中填写本人 QQ 号并生成验证指令，再复制发送。')
        return true
    }

    if (!allowSelfBindAttempt(senderQq, clock())) {
        await event.reply('绑定验证尝试过于频繁，请 5 分钟后再试。')
        return true
    }

    const [, username, code] = match
    try {
        server ||= globalThis[Symbol.for('ai-plugin.mobile-ws-server')]
        store ||= server?.accountStore || getMobileAccountStore()
        const account = await store.confirmQqBindChallenge({ senderQq, username, code })
        server?.notifyAccountBound?.(account)
        logger.info(`[AN0] • QQ绑定 | ${account.username}(${formatShortId(account.id)}) ⇄ QQ ${senderQq} (QQ自助验证)`)
        await event.reply(`✅ 验证通过！已将 QQ ${senderQq} 的个人记忆与 AN0 账号 ${account.username} 绑定同步。`)
    } catch (error) {
        await event.reply(error instanceof MobileAccountError
            ? `❌ ${error.message}`
            : '❌ 绑定验证处理失败，请稍后重试。')
    }
    return true
}

// Kept separate from Yunzai's plugin class so the authorization/secret boundary is testable.
export async function handleMobileAccountCommand(event, { store, server, stdout = process.stdout } = {}) {
    if (event?.isMaster !== true) return false
    const message = String(event.msg || '')
    const resetMatch = message.match(/^#ai移动端找回码\s+([a-z0-9_.-]{3,32})$/i)
    const rotateAllMatch = message.match(/^#ai移动端重置接入码\s+(全部|all)$/i)
    const match = message.match(/^#ai移动端(?:(绑定码|绑定状态|解绑)\s+(\d{5,12})|(重置接入码|状态|管理员列表)|(管理员移除)\s+([0-9a-f-]{36}))$/i)
    if (!match && !resetMatch && !rotateAllMatch) return false
    const action = resetMatch ? '找回码' : rotateAllMatch ? '重置接入码全部' : match[1] || match[3] || match[4]
    const qq = match?.[2], username = resetMatch?.[1], accountId = match?.[5]
    try {
        server ||= globalThis[Symbol.for('ai-plugin.mobile-ws-server')]
        store ||= server?.accountStore || getMobileAccountStore()
        if (action === '管理员列表') {
            const ids = server?.getAdminAccountIds?.()
            if (!ids) await event.reply('移动端 WebSocket 服务未运行，无法读取当前管理员列表。')
            else await event.reply(ids.length ? `移动端管理员账户 ID：\n${ids.join('\n')}` : '当前没有移动端管理员。普通账号保持最小权限。')
        } else if (action === '管理员移除') {
            if (!server?.removeAdminAccount) await event.reply('移动端 WebSocket 服务未运行，无法修改管理员列表。')
            else {
                const removed = await server.removeAdminAccount(accountId)
                await event.reply(removed ? `已移除移动端管理员 ${accountId}，其在线会话已撤销。` : `账户 ${accountId} 当前不在移动端管理员列表中。`)
            }
        } else if (action === '状态') {
            const status = server?.getStatus()
            if (!status?.started) await event.reply('移动端 WebSocket 当前未启动。')
            else await event.reply(`移动端协议 v${status.protocol}；接入码版本 ${status.accessKeyVersion}；注册${status.registrationEnabled ? '开启' : '关闭'}；管理员 ${status.adminAccounts ?? 0} 个。\n连接 ${status.connections}（已登录 ${status.authenticated}）；对话任务 ${status.requests}，待完成模型调用 ${status.pendingModelCalls}。\n安全拦截累计：${JSON.stringify(status.security)}`)
        } else if (action === '重置接入码') {
            const key = await store.rotateServerAccessKey({ revokeClientKeys: false, revokeInvites: false })
            writeMobileConsoleSecret(stdout, '移动端服务器主接入码已重置（仅旧主接入码失效，已换发个人专属接入凭据的用户不受影响）：', key.token)
            await event.reply('新的服务器主接入码已输出到控制台，旧主接入码及其在线连接已失效。已通过邀请换发个人专属接入凭据的用户不受影响；如需全员清场，请发送「#ai移动端重置接入码 全部」。')
        } else if (action === '重置接入码全部') {
            const key = await store.rotateServerAccessKey({ revokeClientKeys: true, revokeInvites: true })
            writeMobileConsoleSecret(stdout, '移动端服务器接入码已全员重置（旧主接入码、全部个人专属凭据与未用邀请码均已失效）：', key.token)
            await event.reply('新的服务器主接入码已输出到控制台，已全员吊销旧主接入码、所有用户个人专属接入凭据及未使用邀请码，全部连接已关闭。')
        } else if (action === '绑定码') {
            const pairing = await store.createPairingToken(qq)
            // Intentional console-only secret output, never passed to the persistent plugin logger
            // or to a QQ reply. The server operator copies it into their mobile client.
            writeMobileConsoleSecret(stdout, `移动端 QQ ${qq} 绑定码（5 分钟内有效，仅限一次）：`, pairing.token)
            await event.reply(`QQ ${qq} 的一次性绑定码已输出到服务器控制台，5 分钟内有效。请在移动客户端提交 QQ 号和绑定码；请勿把绑定码发到 QQ 聊天中。`)
        } else if (action === '找回码') {
            const recovery = await store.createPasswordResetToken(username)
            writeMobileConsoleSecret(stdout, `移动端账号 ${recovery.username} 密码恢复码（10 分钟有效，仅限一次）：`, recovery.token)
            await event.reply(`账号 ${recovery.username} 的一次性恢复码已输出到服务器控制台，10 分钟内有效。请通过私密渠道交给账号持有人，不要发到群聊或日志中。`)
        } else if (action === '绑定状态') {
            const account = await store.getAccountForQq(qq)
            await event.reply(account ? `QQ ${qq} 已绑定移动账号：${account.username}` : `QQ ${qq} 尚未绑定移动账号。`)
        } else {
            const account = await store.getAccountForQq(qq)
            const removed = await store.unbindQqByAdmin(qq)
            if (account) server?.invalidateSessions({ accountId: account.id })
            await event.reply(removed ? `已解除 QQ ${qq} 的移动端绑定，并撤销该账号的全部登录会话。QQ 记忆保留。` : `QQ ${qq} 当前没有移动端绑定，未使用的绑定码已作废。`)
        }
    } catch (error) {
        await event.reply(error instanceof MobileAccountError ? error.message : '移动端账户操作失败，请检查账户数据库和服务状态。')
    }
    return true
}
