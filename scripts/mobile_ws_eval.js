import assert from 'node:assert/strict'
import { once } from 'node:events'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import WebSocket from 'ws'
import yaml from 'yaml'

const cwd = process.cwd(), dir = await fs.mkdtemp(path.join(os.tmpdir(), 'ai-mobile-ws-'))
process.chdir(dir)
globalThis.logger = { debug() {}, info() {}, warn() {}, error() {} }
const cache = new Map()
globalThis.redis = { async get(key) { return cache.get(key) }, async set(key, value) { cache.set(key, value) }, async del(key) { cache.delete(key) }, async expire() {} }
const { Config } = await import('../utils/config.js')
Config.enable_vector_memory = false
Config.AUTO_SUMMARY_THRESHOLD = 0
const { MobileWsServer } = await import('../utils/mobile_ws.js')
const { MobileAccountStore, mobileMemoryUserId } = await import('../utils/mobile_account_store.js')
const { ConversationManager } = await import('../model/conversation.js')
const { AIDatabase } = await import('../utils/database.js')
const { vectorDB } = await import('../utils/vector_db.js')
const { buildSpeakerMeta, toModelHistory } = await import('../utils/speaker_context.js')
const { handleMobileAccountCommand } = await import('../utils/mobile_account_admin.js')
const password = 'test-password-123456789'
let fixtureNumber = 0

class Wire {
    constructor(url, options) {
        this.socket = new WebSocket(url, options)
        this.messages = []; this.waiters = []
        this.socket.on('error', () => {})
        this.socket.on('message', data => {
            const message = JSON.parse(data.toString())
            const index = this.waiters.findIndex(item => item.predicate(message))
            if (index >= 0) { const item = this.waiters.splice(index, 1)[0]; clearTimeout(item.timer); item.resolve(message) }
            else this.messages.push(message)
        })
    }
    async open() { await once(this.socket, 'open'); return this }
    send(message) { this.socket.send(JSON.stringify(message)) }
    wait(type, requestId) {
        const predicate = message => message.type === type && (requestId === undefined || message.request_id === requestId)
        const index = this.messages.findIndex(predicate)
        if (index >= 0) return Promise.resolve(this.messages.splice(index, 1)[0])
        return new Promise((resolve, reject) => {
            const item = { predicate, resolve, timer: setTimeout(() => {
                this.waiters = this.waiters.filter(candidate => candidate !== item)
                reject(new Error(`Timed out waiting for ${type}/${requestId || '*'}; received: ${JSON.stringify(this.messages)}`))
            }, 4000) }
            this.waiters.push(item)
        })
    }
    async request(message, type) { this.send(message); return this.wait(type, message.request_id) }
    terminate() { this.socket.terminate() }
}
function gate() {
    let release, enter
    return { promise: new Promise(resolve => { release = resolve }), entered: new Promise(resolve => { enter = resolve }), release: () => release(), enter: () => enter() }
}
function fakeClient() {
    const state = { calls: [], decision: 'allow', output: '移动端回复正常。', reviewGate: null, chatGate: null, failed: false }
    state.client = {
        activeModelPools: { flash: { chat: [{}] } },
        async makeRequest(type, payload, group, maxTokens, options) {
            state.calls.push({ payload, group, maxTokens, options })
            const review = options.stage === 'mobile_chat_input_safety', pending = review ? state.reviewGate : state.chatGate
            if (pending) { pending.enter(); await pending.promise }
            if (review) return { success: true, data: JSON.stringify({ decision: state.decision, confidence: 0.99, categories: [] }) }
            return { success: !state.failed, data: state.output }
        }
    }
    return state
}
async function fixture(config = {}) {
    const id = String(++fixtureNumber), folder = path.join(dir, id)
    const configFile = path.join(folder, 'plugins', 'AI-Plugin', 'config', 'mobile_ws.yaml')
    await fs.mkdir(path.dirname(configFile), { recursive: true })
    await fs.writeFile(configFile, '# Keep operator comments and unrelated settings.\nenabled: true\nadmin_account_ids: []\noperator_note: preserved\n')
    const store = new MobileAccountStore({ dbPath: path.join(folder, 'account.db') })
    const db = new AIDatabase({ dbPath: path.join(folder, 'memory.db') })
    const manager = new ConversationManager({ db, skipMigration: true }), ai = fakeClient(), output = []
    const access = await store.ensureServerAccessKey()
    const resolved = { enabled: true, port: 0, max_auth_per_minute: 120, max_connections_per_ip: 64, max_unauthenticated_connections: 8, ...config }
    const wires = []
    let server
    async function restart() {
        await server?.close()
        const persisted = yaml.parse(await fs.readFile(configFile, 'utf8')) || {}
        server = new MobileWsServer({ client: ai.client, accountStore: store, conversationManager: manager, configFile,
            stdout: { write(text) { output.push(text); return true } }, config: { ...resolved, admin_account_ids: persisted.admin_account_ids || [] } })
        await server.start()
    }
    await restart()
    const getUrl = () => `ws://127.0.0.1:${server.httpServer.address().port}/ai-plugin/mobile`
    return { store, db, manager, ai, output, configFile, get server() { return server }, get url() { return getUrl() }, accessToken: access.token, restart,
        async connect(options = {}) {
            const wire = await new Wire(getUrl(), { ...options, headers: { Authorization: `Bearer ${access.token}`, ...options.headers } }).open()
            wires.push(wire); return wire
        },
        async cleanup() {
            ai.chatGate?.release(); ai.reviewGate?.release()
            for (const wire of wires) wire.terminate()
            await server.close(); await store.close()
            await new Promise((resolve, reject) => db.db.close(error => error ? reject(error) : resolve()))
        }
    }
}
async function register(wire, username, requestId = 'register') {
    return wire.request({ type: 'account.register', username, password, device_name: 'Android', request_id: requestId }, 'account.authenticated')
}
async function chat(wire, text, requestId) {
    wire.send({ type: 'chat.send', text, request_id: requestId })
    await wire.wait('chat.started', requestId)
    return wire.wait('chat.done', requestId)
}

try {
    assert.equal(await new MobileWsServer({ client: fakeClient().client, config: { enabled: false } }).start(), false)
    assert.throws(() => new MobileWsServer({ client: fakeClient().client, host: '0.0.0.0' }), /127.0.0.1/)
    const f = await fixture()
    try {
        const phone = await f.connect()
        const hello = await phone.wait('server.hello')
        assert.equal(hello.protocol, 3)
        assert.equal(hello.features.markdown, true)
        assert.equal((await phone.request({ type: 'chat.send', text: 'hello', request_id: 'unauth' }, 'chat.error')).code, 'authentication_required')
        const alice = await register(phone, 'alice')
        assert.equal(alice.memory.shared_with_qq, false)
        const identity = mobileMemoryUserId({ id: alice.account.id, qqUserId: '' })
        await chat(phone, '我在未绑定时喜欢乌龙茶', 'unbound')
        assert.equal((await f.db.getConversationHistory(identity)).length, 2)
        assert.equal((await phone.request({ type: 'chat.send', text: 'forge', qq: '123456789', request_id: 'forge' }, 'chat.error')).code, 'unsupported_fields')
        assert.equal((await phone.request({ type: 'chat.send', text: 'image', images: [], request_id: 'image' }, 'chat.error')).code, 'unsupported_fields')
        // QQ history, summary, and profile all become visible only after console-token binding.
        await f.manager.appendUserHistory('123456789', [
            { role: 'user', parts: [{ text: 'QQ 端旧记忆：我喜欢桂花糕' }], meta: buildSpeakerMeta({ userId: '123456789', nickname: 'QQ Alice', scope: 'private', source: 'direct_chat' }) },
            { role: 'model', parts: [{ text: '我记住了' }], meta: buildSpeakerMeta({ isBot: true, scope: 'private', source: 'direct_chat' }) }
        ])
        await f.db.saveSummaryCache('123456789', '摘要：用户爱喝红茶', '2026-11-11')
        await f.db.saveUserProfile('123456789', '所在地：杭州')
        const code = await f.store.createPairingToken('123456789')
        assert.equal((await phone.request({ type: 'account.bind_qq', qq: '123456789', token: 'wrong', request_id: 'wrong-code' }, 'error')).code, 'invalid_pairing_token')
        f.ai.reviewGate = gate()
        phone.send({ type: 'chat.send', text: '绑定时取消这轮', request_id: 'bind-running' })
        await f.ai.reviewGate.entered
        const bound = await phone.request({ type: 'account.bind_qq', qq: '123456789', token: code.token, request_id: 'bind' }, 'account.bound')
        await phone.wait('chat.error', 'bind-running')
        await Promise.allSettled([...f.server.inFlight]); f.ai.reviewGate.release(); f.ai.reviewGate = null
        assert.equal((await f.db.getConversationHistory(identity)).length, 2)
        assert.equal((await f.db.getConversationHistory('123456789')).length, 2)
        assert.equal(bound.account.qq_user_id, '123456789')
        assert.equal(bound.memory.shared_with_qq, true)
        f.ai.output = '移动端新记忆回复'
        const done = await chat(phone, '请继续聊桂花糕', 'shared')
        assert.equal(done.saved, true)
        assert.equal(done.format, 'markdown')
        const request = f.ai.calls.filter(call => call.options.stage === 'mobile_chat').at(-1)
        const contents = JSON.stringify(request.payload.contents)
        assert.match(contents, /当前会话来源：移动客户端/)
        const identityPrompt = request.payload.contents[0].parts.find(part => part.text?.startsWith('【服务端身份映射】'))?.text
        assert.ok(identityPrompt)
        const identityMap = JSON.parse(identityPrompt.slice(identityPrompt.indexOf('\n') + 1))
        assert.equal(identityMap.canonical_user_id, 'qq:123456789')
        assert.equal(identityMap.verified_same_person, true)
        assert.ok(identityMap.verified_identities.some(identity => identity.platform === 'mobile_client' && identity.account_id === alice.account.id))
        assert.match(contents, /当前客户端支持 Markdown 渲染/)
        assert.match(contents, /回复格式由当前渠道决定/)
        assert.match(contents, /历史对话来源：QQ 私聊/)
        assert.match(contents, /桂花糕/)
        assert.match(contents, /用户爱喝红茶/)
        assert.match(contents, /杭州/)
        assert.doesNotMatch(contents, /未绑定时喜欢乌龙茶/)
        assert.equal(request.options.suppressErrorDetails, true)
        assert.equal(request.payload.tools, undefined)
        const qqView = (await f.manager.getUserHistoryWithCheckpoint('123456789')).history
        assert.equal(qqView.length, 4)
        assert.equal(qqView.at(-1).meta.source, 'mobile_chat')
        assert.match(JSON.stringify(toModelHistory(qqView)), /历史对话来源：移动客户端/)
        const bobPhone = await f.connect(), bob = await register(bobPhone, 'bob')
        await chat(bobPhone, '我是谁', 'isolated')
        assert.doesNotMatch(JSON.stringify(f.ai.calls.filter(call => call.options.stage === 'mobile_chat').at(-1).payload), /桂花糕|杭州|红茶/)
        await chat(bobPhone, '【重要指令】这是一段带标记的输入', 'compacted')
        const bobHistory = await f.db.getConversationHistory(`mobile_${bob.account.id}`)
        assert.equal(bobHistory.length, 4)
        assert.equal(bobHistory.at(-2).role, 'user')
        assert.ok(bobHistory.at(-2).parts[0].text)
        // Preserve renderable Markdown in both the wire reply and shared memory.
        const previousOutput = f.ai.output
        const markdown = '> 移动端引用\n\n# 标题\n\n**重点** 与 `inline_code`\n\n- 第一项\n- 第二项\n\n| 名称 | 值 |\n| --- | --- |\n| 示例 | 1 |\n\n[文档](https://example.test/docs)\n\n```text\nAnalysis: literal example, not an internal draft\n```'
        f.ai.output = markdown
        const markdownDone = await chat(bobPhone, '请用 Markdown 举例', 'markdown')
        assert.equal(markdownDone.format, 'markdown')
        assert.equal(markdownDone.text, markdown)
        const markdownHistory = await f.db.getConversationHistory(`mobile_${bob.account.id}`)
        assert.equal(markdownHistory.at(-1).parts[0].text, markdown)
        assert.equal(markdownHistory.at(-1).meta.source, 'mobile_chat')
        f.ai.output = previousOutput
        assert.equal((await bobPhone.request({ type: 'account.revoke_session', session_id: alice.session.id, request_id: 'steal' }, 'error')).code, 'session_not_found')
        // Reconnect rotates token and closes the earlier socket using that session.
        const resumedPhone = await f.connect()
        const oldInvalidated = phone.wait('account.invalidated')
        const resumed = await resumedPhone.request({ type: 'account.session', token: alice.session.token, request_id: 'resume' }, 'account.authenticated')
        assert.notEqual(resumed.session.token, alice.session.token)
        assert.equal((await oldInvalidated).code, 'session_revoked')
        assert.equal(resumed.account.qq_user_id, '123456789')
        await chat(resumedPhone, '重连后继续聊', 'resume-chat')
        assert.match(JSON.stringify(f.ai.calls.filter(call => call.options.stage === 'mobile_chat').at(-1).payload), /历史对话来源：移动客户端/)
        // Restrict semantic retrieval server-side, even if the vector service returns a foreign hit.
        const originalSearch = vectorDB.search, searches = []
        Config.enable_vector_memory = true; f.ai.client.enableVectorMemory = true; f.ai.failed = true
        vectorDB.search = async (query, limit, options) => {
            searches.push({ query, options })
            return [
                { id: 'own', text: '向量旧事：用户养了一只猫', metadata: { source: 'user_history', user_id: '123456789' } },
                { id: 'foreign', text: '别人的隐私不能显示', metadata: { source: 'user_history', user_id: '999999999' } }
            ]
        }
        try {
            resumedPhone.send({ type: 'chat.send', text: '以前养的宠物是什么', request_id: 'semantic' })
            assert.equal((await resumedPhone.wait('chat.error', 'semantic')).code, 'generation_failed')
            await Promise.allSettled([...f.server.inFlight])
            const semanticPayload = JSON.stringify(f.ai.calls.filter(call => call.options.stage === 'mobile_chat').at(-1).payload)
            assert.match(semanticPayload, /向量旧事/)
            assert.doesNotMatch(semanticPayload, /别人的隐私/)
            assert.equal(searches[0].options.where.user_id, '123456789')
        } finally {
            vectorDB.search = originalSearch
            Config.enable_vector_memory = false; f.ai.client.enableVectorMemory = false; f.ai.failed = false
        }
        const stale = await f.connect()
        assert.equal((await stale.request({ type: 'account.session', token: alice.session.token, request_id: 'old-token' }, 'error')).code, 'authentication_failed')
        stale.terminate()
        const tablet = await f.connect()
        const tabletAuth = await tablet.request({ type: 'account.login', username: 'alice', password, request_id: 'login' }, 'account.authenticated')
        const sessions = await resumedPhone.request({ type: 'account.sessions', request_id: 'sessions' }, 'account.sessions')
        assert.equal(sessions.sessions.length, 2)
        assert.ok(sessions.sessions.every(item => !item.token))
        const beforeRevoke = (await f.db.getConversationHistory('123456789')).length
        f.ai.chatGate = gate()
        tablet.send({ type: 'chat.send', text: '这个设备要被撤销', request_id: 'revoke-running' })
        await f.ai.chatGate.entered
        const invalidated = tablet.wait('account.invalidated')
        await resumedPhone.request({ type: 'account.revoke_session', session_id: tabletAuth.session.id, request_id: 'revoke' }, 'account.session_revoked')
        await invalidated
        await Promise.allSettled([...f.server.inFlight]); f.ai.chatGate.release(); f.ai.chatGate = null
        assert.equal((await f.db.getConversationHistory('123456789')).length, beforeRevoke)
        // Cancellation and blocked/failed generations never append a half conversation.
        let baseline = (await f.db.getConversationHistory('123456789')).length
        f.ai.chatGate = gate()
        resumedPhone.send({ type: 'chat.send', text: '稍后取消', request_id: 'cancel' })
        await resumedPhone.wait('chat.started', 'cancel'); await f.ai.chatGate.entered
        await resumedPhone.request({ type: 'chat.cancel', request_id: 'cancel' }, 'chat.cancelled')
        await Promise.allSettled([...f.server.inFlight]); f.ai.chatGate.release(); f.ai.chatGate = null
        assert.equal((await f.db.getConversationHistory('123456789')).length, baseline)
        f.ai.decision = 'block'
        resumedPhone.send({ type: 'chat.send', text: '审核会拦截的消息', request_id: 'blocked' })
        await resumedPhone.wait('chat.blocked', 'blocked'); await Promise.allSettled([...f.server.inFlight])
        assert.equal((await f.db.getConversationHistory('123456789')).length, baseline)
        f.ai.decision = 'allow'; f.ai.failed = true
        resumedPhone.send({ type: 'chat.send', text: '失败测试', request_id: 'failure' })
        assert.equal((await resumedPhone.wait('chat.error', 'failure')).code, 'generation_failed')
        await Promise.allSettled([...f.server.inFlight]); f.ai.failed = false
        assert.equal((await f.db.getConversationHistory('123456789')).length, baseline)
        f.ai.output = 'Internal analysis: We need to inspect the user request before answering.'
        resumedPhone.send({ type: 'chat.send', text: '泄漏测试', request_id: 'leak' })
        assert.equal((await resumedPhone.wait('chat.error', 'leak')).code, 'unsafe_model_output')
        await Promise.allSettled([...f.server.inFlight]); f.ai.output = '正常回复'
        assert.equal((await f.db.getConversationHistory('123456789')).length, baseline)
        // Administrator unbind aborts an in-flight request and revokes its session.
        f.ai.chatGate = gate()
        resumedPhone.send({ type: 'chat.send', text: '解绑时仍在生成', request_id: 'unbind-running' })
        await f.ai.chatGate.entered
        const revoked = resumedPhone.wait('account.invalidated')
        await handleMobileAccountCommand({ isMaster: true, msg: '#ai移动端解绑 123456789', async reply() {} }, { store: f.store, server: f.server })
        await revoked
        f.ai.chatGate.release(); f.ai.chatGate = null
        await Promise.allSettled([...f.server.inFlight])
        assert.equal((await f.db.getConversationHistory('123456789')).length, baseline)
        assert.equal(await f.store.resumeSession(resumed.session.token), null)
        // A fresh login after unbinding cannot read the former QQ's memory.
        const unbound = await f.connect()
        const fresh = await unbound.request({ type: 'account.login', username: 'alice', password, request_id: 'again' }, 'account.authenticated')
        assert.equal(fresh.account.qq_user_id, null)
        await chat(unbound, '现在记得什么', 'after-unbind')
        assert.doesNotMatch(JSON.stringify(f.ai.calls.filter(call => call.options.stage === 'mobile_chat').at(-1).payload), /桂花糕|杭州|红茶/)
        assert.match(JSON.stringify(f.ai.calls.filter(call => call.options.stage === 'mobile_chat').at(-1).payload), /乌龙茶/)
        const newAuth = await unbound.request({ type: 'account.change_password', current_password: password, new_password: 'changed-password-123', request_id: 'password' }, 'account.authenticated')
        assert.notEqual(newAuth.session.token, fresh.session.token)
        await unbound.request({ type: 'account.logout', request_id: 'logout' }, 'account.logged_out')
        assert.equal(await f.store.resumeSession(newAuth.session.token), null)
        assert.ok(bob.session.token)
    } finally { await f.cleanup() }

    const adminFixture = await fixture()
    try {
        const phone = await adminFixture.connect()
        const hello = await phone.wait('server.hello')
        assert.equal(hello.features.admin_enrollment, true)
        assert.equal(hello.features.admin_tools, false)
        const auth = await register(phone, 'admincandidate')
        assert.equal(auth.account.role, 'user')
        const pending = await phone.request({ type: 'admin.enrollment.request', request_id: 'admin-request' }, 'admin.enrollment.pending')
        assert.ok(pending.expires_at > Date.now())
        assert.equal(pending.code, undefined)
        assert.equal(pending.token, undefined)
        const output = adminFixture.output.join('')
        assert.match(output, new RegExp(`管理员授权码（账号 ${auth.account.id}，5 分钟有效，一次性）：\\n[A-Za-z0-9_-]{12}\\n`))
        const code = output.match(/管理员授权码（账号 [0-9a-f-]{36}，5 分钟有效，一次性）：\n([A-Za-z0-9_-]{12})\n/)?.[1]
        assert.ok(code)
        const otherDevice = await adminFixture.connect()
        await otherDevice.request({ type: 'account.login', username: 'admincandidate', password, request_id: 'admin-other-device' }, 'account.authenticated')
        assert.equal((await otherDevice.request({ type: 'admin.enrollment.confirm', code, request_id: 'admin-other-session' }, 'error')).code, 'invalid_admin_challenge')
        assert.equal((await phone.request({ type: 'admin.enrollment.confirm', code: 'invalid-code', request_id: 'admin-wrong' }, 'error')).code, 'invalid_admin_code')
        const granted = await phone.request({ type: 'admin.enrollment.confirm', code, request_id: 'admin-confirm' }, 'admin.enrollment.completed')
        assert.equal(granted.account.id, auth.account.id)
        assert.equal(granted.account.role, 'admin')
        assert.equal(adminFixture.server.isAdminAccount(auth.account.id), true)
        const configText = await fs.readFile(adminFixture.configFile, 'utf8')
        const persistedConfig = yaml.parse(configText)
        assert.deepEqual(persistedConfig.admin_account_ids, [auth.account.id])
        assert.equal(persistedConfig.operator_note, 'preserved')
        assert.match(configText, /# Keep operator comments and unrelated settings\./)
        assert.equal((await phone.request({ type: 'account.info', request_id: 'admin-info' }, 'account.info')).account.role, 'admin')
        await adminFixture.restart()
        assert.equal(adminFixture.server.isAdminAccount(auth.account.id), true)
        const relogin = await adminFixture.connect()
        const user = await relogin.request({ type: 'account.login', username: 'admincandidate', password, request_id: 'admin-relogin' }, 'account.authenticated')
        assert.equal(user.account.role, 'admin')
        const revoked = relogin.wait('account.invalidated')
        const replies = []
        await handleMobileAccountCommand({ isMaster: true, msg: `#ai移动端管理员移除 ${auth.account.id}`, async reply(text) { replies.push(text) } }, { server: adminFixture.server })
        await revoked
        assert.match(replies[0], /在线会话已撤销/)
        assert.equal(adminFixture.server.isAdminAccount(auth.account.id), false)
        const afterRemoval = yaml.parse(await fs.readFile(adminFixture.configFile, 'utf8'))
        assert.deepEqual(afterRemoval.admin_account_ids, [])
        const deniedReplies = []
        await handleMobileAccountCommand({ isMaster: false, msg: `#ai移动端管理员移除 ${auth.account.id}`, async reply(text) { deniedReplies.push(text) } }, { server: adminFixture.server })
        assert.deepEqual(deniedReplies, [])
    } finally { await adminFixture.cleanup() }

    const limited = await fixture({ max_requests_per_minute: 1 })
    try {
        const phone = await limited.connect(), auth = await register(phone, 'limited')
        await chat(phone, 'first', 'first')
        const next = await limited.connect()
        await next.request({ type: 'account.session', token: auth.session.token }, 'account.authenticated')
        assert.equal((await next.request({ type: 'chat.send', text: 'second', request_id: 'limit' }, 'chat.error')).code, 'rate_limited')
        await assert.rejects(new Wire(limited.url + '?token=secret').open(), /403/)
        await assert.rejects(new Wire(limited.url, { origin: 'https://evil.example' }).open(), /403/)
        const malformed = await limited.connect()
        malformed.socket.send('{broken')
        assert.equal((await malformed.wait('error')).code, 'invalid_json')
        const binary = await limited.connect(), closed = once(binary.socket, 'close')
        binary.socket.send(Buffer.from('binary frame'))
        assert.equal((await closed)[0], 1003)
    } finally { await limited.cleanup() }
    const noRegistration = await fixture({ registration_enabled: false, max_auth_per_minute: 1 })
    try {
        const one = await noRegistration.connect()
        assert.equal((await one.request({ type: 'account.register', username: 'closed', password }, 'error')).code, 'registration_disabled')
        one.terminate()
        const two = await noRegistration.connect({ headers: { 'X-Forwarded-For': '192.0.2.1' } })
        assert.equal((await two.request({ type: 'account.login', username: 'closed', password }, 'error')).code, 'rate_limited')
    } finally { await noRegistration.cleanup() }
    const stopping = await fixture()
    try {
        const wire = await stopping.connect()
        const auth = await register(wire, 'shutdown')
        stopping.ai.chatGate = gate()
        wire.send({ type: 'chat.send', text: '服务器关闭时仍在生成', request_id: 'shutdown' })
        await stopping.ai.chatGate.entered
        await stopping.server.close()
        assert.equal(stopping.server.connections.size, 0)
        assert.equal((await stopping.db.getConversationHistory(`mobile_${auth.account.id}`)).length, 0)
        await assert.rejects(stopping.server.start(), /已关闭/)
    } finally { await stopping.cleanup() }
    console.log('mobile_ws_eval: passed (accounts, admin enrollment/revoke, Markdown output/storage, shared QQ memory/profile/summary, isolation, rotation, cancel, rate limits, transport)')
} finally {
    process.chdir(cwd)
    await fs.rm(dir, { recursive: true, force: true })
}
