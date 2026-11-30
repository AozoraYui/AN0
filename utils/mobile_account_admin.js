import { getMobileAccountStore, MobileAccountError } from './mobile_account_store.js'
import { writeMobileConsoleSecret } from './mobile_ws_security.js'

// Kept separate from Yunzai's plugin class so the authorization/secret boundary is testable.
export async function handleMobileAccountCommand(event, { store, server, stdout = process.stdout } = {}) {
    if (event?.isMaster !== true) return false
    const message = String(event.msg || '')
    const resetMatch = message.match(/^#ai移动端找回码\s+([a-z0-9_.-]{3,32})$/i)
    const match = message.match(/^#ai移动端(?:(绑定码|绑定状态|解绑)\s+(\d{5,12})|(重置接入码|状态|管理员列表)|(管理员移除)\s+([0-9a-f-]{36}))$/i)
    if (!match && !resetMatch) return false
    const action = resetMatch ? '找回码' : match[1] || match[3] || match[4]
    const qq = match?.[2], username = resetMatch?.[1], accountId = match?.[5]
    try {
        store ||= getMobileAccountStore()
        server ||= globalThis[Symbol.for('ai-plugin.mobile-ws-server')]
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
            const key = await store.rotateServerAccessKey()
            writeMobileConsoleSecret(stdout, '移动端服务器接入码已重置（旧接入码失效，请在客户端更新）：', key.token)
            await event.reply('新的服务器接入码已输出到控制台，旧接入码已失效，旧连接已关闭。客户端更新接入码后，可继续使用各自的账号登录。')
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
