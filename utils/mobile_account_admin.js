import { getMobileAccountStore, MobileAccountError } from './mobile_account_store.js'
import { writeMobileConsoleSecret } from './mobile_ws_security.js'

// Kept separate from Yunzai's plugin class so the authorization/secret boundary is testable.
export async function handleMobileAccountCommand(event, { store, server, stdout = process.stdout } = {}) {
    if (event?.isMaster !== true) return false
    const match = String(event.msg || '').match(/^#ai移动端(?:(绑定码|绑定状态|解绑)\s+(\d{5,12})|(重置接入码|状态))$/i)
    if (!match) return false
    const action = match[1] || match[3], qq = match[2]
    try {
        store ||= getMobileAccountStore()
        server ||= globalThis[Symbol.for('ai-plugin.mobile-ws-server')]
        if (action === '状态') {
            const status = server?.getStatus()
            if (!status?.started) await event.reply('移动端 WebSocket 当前未启动。')
            else await event.reply(`移动端协议 v${status.protocol}；接入码版本 ${status.accessKeyVersion}；注册${status.registrationEnabled ? '开启' : '关闭'}。\n连接 ${status.connections}（已登录 ${status.authenticated}）；对话任务 ${status.requests}，待完成模型调用 ${status.pendingModelCalls}。\n安全拦截累计：${JSON.stringify(status.security)}`)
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
