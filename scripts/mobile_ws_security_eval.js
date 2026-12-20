import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { once } from 'node:events'
import { createConnection } from 'node:net'
import { randomBytes, scryptSync } from 'node:crypto'
import sqlite3 from 'sqlite3'
import WebSocket from 'ws'

const cwd = process.cwd(), dir = await fs.mkdtemp(path.join(os.tmpdir(), 'ai-mobile-security-'))
process.chdir(dir)
process.env.AN0_CONFIG_DIR = path.join(dir, 'config')
const logs = []
globalThis.logger = Object.fromEntries(['debug', 'info', 'warn', 'error'].map(level => [level, (...args) => logs.push(args.join(' '))]))
const { Config } = await import('../utils/config.js')
Config.enable_vector_memory = false
Config.AUTO_SUMMARY_THRESHOLD = 0
const { MobileAccountStore } = await import('../utils/mobile_account_store.js')
const { MobileWsServer } = await import('../utils/mobile_ws.js')
const { handleMobileAccountCommand } = await import('../utils/mobile_account_admin.js')
const { mobilePeer, digestMobileSecret, matchesMobileAccessKey } = await import('../utils/mobile_ws_security.js')
const password = 'security-password-123456789'
const code = expected => error => error.code === expected
const stores = new Set(), fixtures = new Set()
let fixtureId = 0
function gate() {
    let release, enter
    return { promise: new Promise(resolve => { release = resolve }), entered: new Promise(resolve => { enter = resolve }), release, enter }
}
async function until(predicate) {
    const deadline = Date.now() + 4000
    while (!predicate()) {
        assert.ok(Date.now() < deadline, 'Timed out waiting for security invariant')
        await new Promise(resolve => setTimeout(resolve, 5))
    }
}
class Wire {
    constructor(url, options) {
        this.socket = new WebSocket(url, options)
        this.messages = []; this.waiters = []
        this.closed = new Promise(resolve => this.socket.once('close', (...args) => resolve(args)))
        this.socket.on('error', () => {})
        this.socket.on('message', data => {
            const value = JSON.parse(data.toString()), index = this.waiters.findIndex(item => item.match(value))
            if (index < 0) this.messages.push(value)
            else { const item = this.waiters.splice(index, 1)[0]; clearTimeout(item.timer); item.resolve(value) }
        })
    }
    async open() { await once(this.socket, 'open'); return this }
    send(message) { this.socket.send(JSON.stringify(message)) }
    wait(type, requestId, timeout = 4000) {
        const match = message => message.type === type && (requestId === undefined || message.request_id === requestId)
        const index = this.messages.findIndex(match)
        if (index >= 0) return Promise.resolve(this.messages.splice(index, 1)[0])
        return new Promise((resolve, reject) => {
            const item = { match, resolve, timer: setTimeout(() => {
                this.waiters = this.waiters.filter(value => value !== item)
                reject(new Error(`Missing ${type}/${requestId || '*'}; received ${JSON.stringify(this.messages)}`))
            }, timeout) }
            this.waiters.push(item)
        })
    }
    async request(message, type) { this.send(message); return this.wait(type, message.request_id) }
}
async function rejectUpgrade(url, options = {}) {
    return new Promise((resolve, reject) => {
        const socket = new WebSocket(url, options)
        socket.on('error', () => {})
        socket.once('unexpected-response', (request, response) => {
            const result = { status: response.statusCode, headers: response.headers }
            response.destroy(); socket.terminate(); resolve(result)
        })
        socket.once('open', () => { socket.terminate(); reject(new Error('Unexpected successful upgrade')) })
    })
}
async function fixture(config = {}) {
    const store = new MobileAccountStore({ dbPath: path.join(dir, `fixture-${++fixtureId}`, 'account.db') })
    stores.add(store)
    const history = new Map(), output = [], model = { calls: [], gate: null }
    const manager = {
        db: { async getUserProfile() { return null } },
        async getUserHistoryWithCheckpoint(owner) { return { history: history.get(owner) || [], incrementalCheckpoint: '' } },
        async appendUserHistory(owner, turns) { history.set(owner, [...(history.get(owner) || []), ...turns]) }
    }
    const client = {
        activeModelPools: { flash: { chat: [{}] } },
        async makeRequest(type, payload, group, maxTokens, options) {
            model.calls.push(options.stage)
            if (options.stage === 'mobile_chat_input_safety') return { success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' }
            if (model.gate && options.stage === 'mobile_chat') { model.gate.enter(); await model.gate.promise }
            return { success: true, data: '安全测试回复。' }
        }
    }
    const resolved = { enabled: true, port: 0, max_connections_per_ip: 64, max_unauthenticated_connections: 8,
        max_auth_per_minute: 120, max_handshakes_per_minute: 120, max_message_bytes: 100 * 1024 * 1024, ...config }
    let server, accessToken
    const wires = []
    const f = { store, history, output, model,
        get server() { return server }, get accessToken() { return accessToken },
        get url() { return `ws://127.0.0.1:${server.httpServer.address().port}/ai-plugin/mobile` },
        async restart() {
            await server?.close()
            server = new MobileWsServer({ client, accountStore: store, conversationManager: manager,
                configFile: path.join(dir, 'config', 'mobile_ws.yaml'), picturesDir: path.join(dir, 'pictures'),
                config: resolved, stdout: { write: text => output.push(text) } })
            await server.start()
            accessToken ||= output.join('\n').split('\n').find(line => /^[A-Za-z0-9_-]{43}$/.test(line))
        },
        async connect(headers = {}, token = accessToken) {
            const wire = new Wire(f.url, { headers: { Authorization: `Bearer ${token}`, ...headers } })
            wires.push(wire); await wire.open(); await wire.wait('server.hello'); return wire
        },
        async cleanup() {
            model.gate?.release()
            for (const wire of wires) wire.socket.terminate()
            await server?.close(); await store.close()
            stores.delete(store); fixtures.delete(f)
        }
    }
    fixtures.add(f); await f.restart(); return f
}
async function authenticate(wire, username = 'alice') {
    return wire.request({ type: 'account.register', username, password, request_id: `register-${username}` }, 'account.authenticated')
}
async function chat(wire, requestId) {
    wire.send({ type: 'chat.send', text: '你好', request_id: requestId })
    await wire.wait('chat.started', requestId)
    return wire.wait('chat.done', requestId)
}

try {
    // Header matching and proxy IP canonicalization do not trust client-supplied identities.
    const secret = randomBytes(32).toString('base64url'), key = { tokenHash: digestMobileSecret(secret) }
    assert.equal(matchesMobileAccessKey(`Bearer ${secret}`, key), true)
    for (const value of [undefined, secret, `bearer ${secret}`, `Bearer ${secret} `, [`Bearer ${secret}`], `Bearer ${'A'.repeat(43)}`]) {
        assert.equal(matchesMobileAccessKey(value, key), false)
    }
    const peer = (ip, headers, trusted) => mobilePeer({ socket: { remoteAddress: ip }, headers }, trusted)
    assert.equal(peer('::ffff:127.0.0.1', { 'x-forwarded-for': '203.0.113.8' }, false), '127.0.0.1')
    assert.equal(peer('127.0.0.1', { 'x-forwarded-for': '203.0.113.8', 'x-forwarded-proto': 'https' }, true), '203.0.113.8')
    assert.equal(peer('::1', { 'x-forwarded-for': '2001:0db8::1', 'x-forwarded-proto': 'https' }, true), '2001:db8::1')
    for (const headers of [{}, { 'x-forwarded-for': '203.0.113.8', 'x-forwarded-proto': 'http' },
        { 'x-forwarded-for': '203.0.113.8, 127.0.0.1', 'x-forwarded-proto': 'https' }]) assert.equal(peer('127.0.0.1', headers, true), null)
    assert.equal(peer('203.0.113.8', { 'x-forwarded-for': '127.0.0.1', 'x-forwarded-proto': 'https' }, true), null)

    // Persistent, transactional quotas cannot be bypassed by reconnect or a failed reservation.
    let now = Date.UTC(2026, 10, 12, 23, 59), store = new MobileAccountStore({ dbPath: path.join(dir, 'quotas', 'account.db'), clock: () => now })
    stores.add(store)
    const initialKey = await store.ensureServerAccessKey()
    assert.ok(initialKey.token)
    assert.equal((await store.ensureServerAccessKey()).token, undefined)
    const alice = await store.register('alice', password), bob = await store.register('bob', password)
    const reserve = who => store.reserveChatQuota(who.sessionId, who.tokenVersion, '', { accountLimit: 2, serverLimit: 3 })
    await assert.rejects(store.reserveChatQuota(alice.sessionId, 99, '', { accountLimit: 2, serverLimit: 3 }), code('session_expired'))
    await assert.rejects(store.reserveChatQuota(alice.sessionId, 1, '123456789', { accountLimit: 2, serverLimit: 3 }), code('account_changed'))
    await reserve(alice); await reserve(alice)
    await assert.rejects(reserve(alice), code('account_daily_limit'))
    await reserve(bob); await assert.rejects(reserve(bob), code('server_daily_limit'))
    const counts = await store._all('SELECT owner, attempts FROM mobile_chat_usage')
    assert.equal(counts.find(row => row.owner === 'server').attempts, 3)
    assert.equal(counts.find(row => row.owner === `account:${bob.account.id}`).attempts, 1)
    const dbPath = store.dbPath
    await store.close(); stores.delete(store)
    store = new MobileAccountStore({ dbPath, clock: () => now }); stores.add(store)
    assert.equal((await store.ensureServerAccessKey()).tokenHash, initialKey.tokenHash)
    assert.equal((await store.ensureServerAccessKey()).token, undefined)
    await assert.rejects(reserve(alice), code('account_daily_limit'))
    now += 2 * 60000
    await reserve(alice)
    now += 8 * 86400000
    await reserve(bob)
    assert.equal((await store._all('SELECT DISTINCT day FROM mobile_chat_usage')).length, 1)
    const blocker = gate()
    const lease = store.withSession(alice.sessionId, 1, '', async () => { blocker.enter(); await blocker.promise })
    await blocker.entered
    const queued = Array.from({ length: 31 }, () => store.getSession(alice.sessionId))
    await assert.rejects(store.getSession(alice.sessionId), code('server_busy'))
    blocker.release(); await lease; await Promise.all(queued)
    await store.close(); stores.delete(store)

    // A pre-v2 password database upgrades on login; registration in a migrated DB explicitly uses v2.
    const legacyPath = path.join(dir, 'legacy', 'account.db')
    await fs.mkdir(path.dirname(legacyPath))
    const legacy = await new Promise((resolve, reject) => {
        const db = new sqlite3.Database(legacyPath, error => error ? reject(error) : resolve(db))
    })
    const salt = randomBytes(16), digest = scryptSync(password, salt, 64).toString('hex')
    await new Promise((resolve, reject) => legacy.exec(`CREATE TABLE mobile_accounts (
        account_id TEXT PRIMARY KEY, username TEXT NOT NULL UNIQUE COLLATE NOCASE,
        password_salt TEXT NOT NULL, password_hash TEXT NOT NULL, created_at INTEGER NOT NULL, disabled_at INTEGER
    )`, error => error ? reject(error) : resolve()))
    await new Promise((resolve, reject) => legacy.run('INSERT INTO mobile_accounts VALUES (?, ?, ?, ?, ?, NULL)',
        ['legacy-id', 'legacy', salt.toString('hex'), digest, Date.now()], error => error ? reject(error) : resolve()))
    await new Promise((resolve, reject) => legacy.close(error => error ? reject(error) : resolve()))
    const migrated = new MobileAccountStore({ dbPath: legacyPath }); stores.add(migrated)
    await migrated.waitForReady()
    assert.equal((await migrated._get("SELECT password_kdf FROM mobile_accounts WHERE username = 'legacy'")).password_kdf, 'scrypt-v1')
    await migrated.login('legacy', password)
    const upgraded = await migrated._get("SELECT password_kdf, password_hash FROM mobile_accounts WHERE username = 'legacy'")
    assert.equal(upgraded.password_kdf, 'scrypt-v2'); assert.notEqual(upgraded.password_hash, digest)
    const newAccount = await migrated.register('new-user', password)
    assert.equal((await migrated._get("SELECT password_kdf FROM mobile_accounts WHERE username = 'new-user'")).password_kdf, 'scrypt-v2')
    await migrated.changePassword(newAccount.sessionId, password, 'different-password-123456789')
    assert.ok(await migrated.login('new-user', 'different-password-123456789'))
    await migrated.close(); stores.delete(migrated)

    const entrance = await fixture()
    try {
        for (const Authorization of [undefined, `Bearer ${'A'.repeat(43)}`, entrance.accessToken]) {
            const headers = Authorization === undefined ? {} : { Authorization }
            assert.equal((await rejectUpgrade(entrance.url, { headers })).status, 401)
        }
        assert.equal((await rejectUpgrade(`${entrance.url}?token=${entrance.accessToken}`)).status, 403)
        assert.equal(entrance.server.connections.size, 0)
        assert.equal((await entrance.store._get('SELECT COUNT(*) AS n FROM mobile_accounts')).n, 0)
        assert.equal(entrance.output.length, 1)
        await entrance.restart()
        assert.equal(entrance.output.length, 1, 'Restart must not disclose the key again')
        const phone = await entrance.connect(), auth = await authenticate(phone)
        const raw = await entrance.store._get('SELECT token_hash FROM mobile_server_access WHERE id = 1')
        assert.equal(raw.token_hash, digestMobileSecret(entrance.accessToken))
        assert.ok(!JSON.stringify(entrance.server.getStatus()).includes(entrance.accessToken))
        entrance.model.gate = gate()
        phone.send({ type: 'chat.send', text: '生成中轮换接入码', request_id: 'rotate-pending' })
        await entrance.model.gate.entered
        const eventPayloads = [], replies = [], consoleOutput = []
        entrance.store.on('server-access-changed', value => eventPayloads.push(value))
        await handleMobileAccountCommand({ isMaster: false, msg: '#ai移动端重置接入码' }, { store: entrance.store })
        assert.equal(eventPayloads.length, 0)
        await handleMobileAccountCommand({ isMaster: true, msg: '#ai移动端重置接入码', async reply(text) { replies.push(text) } },
            { store: entrance.store, server: entrance.server, stdout: { write: text => consoleOutput.push(text) } })
        const nextKey = consoleOutput.join('\n').split('\n').find(line => /^[A-Za-z0-9_-]{43}$/.test(line))
        assert.ok(nextKey); assert.notEqual(nextKey, entrance.accessToken)
        assert.ok(!JSON.stringify(eventPayloads).includes(nextKey)); assert.ok(!replies.join('').includes(nextKey))
        assert.equal((await phone.wait('account.invalidated')).code, 'server_access_rotated')
        await phone.closed; await Promise.allSettled([...entrance.server.inFlight])
        assert.equal(entrance.history.size, 0)
        assert.equal(entrance.server.pendingSubmissions.size, 1, 'Cancelled underlying call remains charged to concurrency')
        assert.equal((await rejectUpgrade(entrance.url, { headers: { Authorization: `Bearer ${entrance.accessToken}` } })).status, 401)
        const resumed = await entrance.connect({}, nextKey)
        assert.equal((await resumed.request({ type: 'account.session', token: auth.session.token, request_id: 'resume' }, 'account.authenticated')).account.id, auth.account.id)
        entrance.model.gate.release()
        assert.ok(logs.every(line => !line.includes(nextKey) && !line.includes(entrance.accessToken)))
    } finally { await entrance.cleanup() }

    const handshakes = await fixture({ max_handshakes_per_minute: 2 })
    try {
        assert.equal((await rejectUpgrade(handshakes.url)).status, 401)
        assert.equal((await rejectUpgrade(handshakes.url)).status, 401)
        const denied = await rejectUpgrade(handshakes.url, { headers: { Authorization: `Bearer ${handshakes.accessToken}` } })
        assert.equal(denied.status, 429); assert.equal(denied.headers['retry-after'], '60')
    } finally { await handshakes.cleanup() }

    const limits = await fixture({ max_connections: 3, max_connections_per_ip: 2, max_unauthenticated_connections: 1, max_connections_per_account: 1 })
    try {
        const first = await limits.connect()
        const refused = () => rejectUpgrade(limits.url, { headers: { Authorization: `Bearer ${limits.accessToken}` } })
        assert.equal((await refused()).status, 503, 'Unlogged connections have a separate cap')
        const auth = await authenticate(first)
        const second = await limits.connect()
        assert.equal((await refused()).status, 503, 'Per-IP cap applies to logged and unlogged sockets')
        assert.equal((await second.request({ type: 'account.login', username: 'alice', password, request_id: 'cap' }, 'error')).code, 'account_connection_limit')
        await second.closed
        assert.equal((await limits.store.listSessions(auth.session.id)).length, 1, 'Rejected login must revoke its new session')
        const oversized = await limits.connect()
        oversized.socket.send('x'.repeat(8 * 1024 * 1024 + 1))
        assert.equal((await oversized.closed)[0], 1009)
    } finally { await limits.cleanup() }

    const proxy = await fixture({ trust_proxy: true, max_connections_per_ip: 1 })
    try {
        const headers = { Authorization: `Bearer ${proxy.accessToken}` }
        assert.equal((await rejectUpgrade(proxy.url, { headers })).status, 403)
        assert.equal((await rejectUpgrade(proxy.url, { headers: { ...headers, 'X-Forwarded-For': '203.0.113.8', 'X-Forwarded-Proto': 'http' } })).status, 403)
        assert.equal((await rejectUpgrade(proxy.url, { headers: { ...headers, 'X-Forwarded-For': '203.0.113.8, 127.0.0.1', 'X-Forwarded-Proto': 'https' } })).status, 403)
        const proxyStart = logs.length
        const realIpPhone = await proxy.connect({ 'X-Forwarded-For': '203.0.113.8', 'X-Forwarded-Proto': 'https', 'User-Agent': 'AN0/0.8.7 (Build 64; Android)' })
        await proxy.connect({ 'X-Forwarded-For': '203.0.113.9', 'X-Forwarded-Proto': 'https' })
        const proxyAuth = await authenticate(realIpPhone, 'proxy_alice')
        await chat(realIpPhone, 'proxy-ip-chat')
        realIpPhone.socket.close(1000, 'client_switch')
        await realIpPhone.closed
        const resumedPhone = await proxy.connect({ 'X-Forwarded-For': '203.0.113.8', 'X-Forwarded-Proto': 'https', 'User-Agent': 'AN0/0.8.7 (Build 64; Android)' })
        await resumedPhone.request({ type: 'account.session', token: proxyAuth.session.token, device_name: 'Xiaomi 17 Ultra', request_id: 'proxy-resume-1' }, 'account.authenticated')
        await resumedPhone.request({ type: 'account.logout', request_id: 'proxy-logout-1' }, 'account.logged_out')
        await resumedPhone.closed
        const proxyLogs = logs.slice(proxyStart).join('\n')
        assert.match(proxyLogs, /\[mobile 203\.0\.113\.8\] • 账号注册 \| proxy_alice\([0-9a-f]{8}\) · ip=203\.0\.113\.8 · via=127\.0\.0\.1 · proto=https · AN0 0\.8\.7 \(Build 64\) · 方式=全局接入码 · 协议=v3 · conn=#[0-9a-f]{8} · 会话=#[0-9a-f]{8}/)
        assert.match(proxyLogs, /\[mobile 203\.0\.113\.8 #proxy-ip-chat\] ▶ 收到消息/)
        assert.match(proxyLogs, /\[mobile 203\.0\.113\.8 #proxy-ip-chat\] ✔ 回复完成/)
        assert.match(proxyLogs, /\[mobile 203\.0\.113\.8\] • 连接断开 \| proxy_alice\([0-9a-f]{8}\) · AN0 0\.8\.7 \(Build 64\) · conn=#[0-9a-f]{8} · 会话=#[0-9a-f]{8} · 在线=\d+s · 对话=1次 · code=1000\(client_switch\)/)
        assert.match(proxyLogs, /\[mobile 203\.0\.113\.8\] • 连接上线 \| proxy_alice\([0-9a-f]{8}\) · ip=203\.0\.113\.8 · via=127\.0\.0\.1 · proto=https · AN0 0\.8\.7 \(Build 64\) · 设备=Xiaomi 17 Ultra · 方式=会话恢复/)
        assert.match(proxyLogs, /\[mobile 203\.0\.113\.8\] • 主动登出 \| proxy_alice\([0-9a-f]{8}\)/)
        assert.ok(!proxyLogs.includes(proxyAuth.session.token), 'Session token must never appear in connection logs')
    } finally { await proxy.cleanup() }

    const attempts = await fixture()
    try {
        let calls = 0
        const original = attempts.store.login.bind(attempts.store)
        attempts.store.login = (...args) => { calls++; return original(...args) }
        for (let batch = 0; batch < 3; batch++) {
            const wire = await attempts.connect()
            for (let n = 0; n < 3; n++) assert.equal((await wire.request({ type: 'account.login', username: n % 2 ? ' victim ' : 'VICTIM', password }, 'error')).code, 'authentication_failed')
            assert.equal((await wire.closed)[0], 1008)
        }
        const wire = await attempts.connect()
        assert.equal((await wire.request({ type: 'account.login', username: 'victim', password }, 'error')).code, 'authentication_failed')
        assert.equal((await wire.request({ type: 'account.login', username: ' VICTIM ', password }, 'error')).code, 'rate_limited')
        assert.equal(calls, 10, 'Whitespace and case must share the same brute-force bucket')
    } finally { await attempts.cleanup() }

    const concurrent = await fixture({ max_auth_queue: 1 })
    const authGate = gate()
    try {
        let entered = 0, active = 0, maxActive = 0
        const original = concurrent.store.login.bind(concurrent.store)
        concurrent.store.login = async (...args) => {
            entered++; active++; maxActive = Math.max(maxActive, active)
            try { await authGate.promise; return await original(...args) }
            finally { active-- }
        }
        const a = await concurrent.connect(), b = await concurrent.connect(), c = await concurrent.connect(), d = await concurrent.connect()
        a.send({ type: 'account.login', username: 'a-user', password })
        b.send({ type: 'account.login', username: 'b-user', password })
        await until(() => entered === 2)
        // c queues smoothly (max_auth_queue = 1) without violating concurrency <= 2
        c.send({ type: 'account.login', username: 'c-user', password })
        await until(() => concurrent.server.authWaiters.length === 1)
        assert.equal(entered, 2)
        // d exceeds max_auth_queue and is immediately rejected with server_busy
        assert.equal((await d.request({ type: 'account.login', username: 'd-user', password }, 'error')).code, 'server_busy')
        assert.equal(entered, 2)
        authGate.release()
        await a.wait('error'); await b.wait('error'); await c.wait('error')
        assert.equal(maxActive, 2)
        assert.equal(entered, 3)
    } finally { authGate.release(); await concurrent.cleanup() }

    const flood = await fixture()
    try {
        const wire = await flood.connect()
        for (let n = 0; n < 181; n++) wire.socket.ping('p')
        await wire.closed
        assert.ok(flood.server.getStatus().security.frame_rate_limited >= 1)
        const raw = createConnection(flood.server.httpServer.address().port, '127.0.0.1')
        raw.on('error', () => {})
        await once(raw, 'connect')
        raw.write('GET /ai-plugin/mobile HTTP/1.1\r\n')
        const closed = new Promise(resolve => raw.once('close', resolve))
        await flood.server.close(); await closed
        assert.equal(flood.server.rawConnections.size, 0)
    } finally { await flood.cleanup() }

    const dedupe = await fixture({ max_requests_per_day: 1 })
    try {
        const wire = await dedupe.connect(), auth = await authenticate(wire)
        assert.equal((await wire.request({ type: 'chat.send', text: 'missing id' }, 'chat.error')).code, 'request_id_required')
        await chat(wire, 'one-request')
        const calls = dedupe.model.calls.length
        assert.equal((await wire.request({ type: 'chat.send', text: 'repeat', request_id: 'one-request' }, 'chat.error')).code, 'duplicate_request_id')
        const next = await dedupe.connect()
        const current = await next.request({ type: 'account.session', token: auth.session.token }, 'account.authenticated')
        assert.equal((await next.request({ type: 'chat.send', text: 'repeat', request_id: 'one-request' }, 'chat.error')).code, 'duplicate_request_id')
        assert.equal((await next.request({ type: 'chat.send', text: 'over quota', request_id: 'two-request' }, 'chat.error')).code, 'account_daily_limit')
        assert.equal(dedupe.model.calls.length, calls)
        assert.equal([...dedupe.history.values()][0].length, 2)
        await dedupe.restart()
        const restarted = await dedupe.connect()
        await restarted.request({ type: 'account.session', token: current.session.token }, 'account.authenticated')
        assert.equal((await restarted.request({ type: 'chat.send', text: 'restart bypass', request_id: 'three-request' }, 'chat.error')).code, 'account_daily_limit')
    } finally { await dedupe.cleanup() }

    const cancel = await fixture({ max_connections: 2 })
    try {
        const wire = await cancel.connect(); await authenticate(wire)
        cancel.model.gate = gate()
        for (let n = 0; n < 2; n++) {
            const requestId = `cancel-${n}`
            wire.send({ type: 'chat.send', text: 'cancel attempt', request_id: requestId })
            await wire.wait('chat.started', requestId)
            await until(() => cancel.model.calls.filter(stage => stage === 'mobile_chat').length === n + 1)
            await wire.request({ type: 'chat.cancel', request_id: requestId }, 'chat.cancelled')
            await Promise.allSettled([...cancel.server.inFlight])
        }
        assert.equal(cancel.server.pendingSubmissions.size, 2)
        assert.equal((await wire.request({ type: 'chat.send', text: 'too many underlying calls', request_id: 'over' }, 'chat.error')).code, 'busy')
        assert.equal(cancel.history.size, 0)
        cancel.model.gate.release(); await until(() => cancel.server.pendingSubmissions.size === 0)
        await chat(wire, 'recovered')
    } finally { await cancel.cleanup() }

    const timeout = await fixture({ auth_timeout_seconds: 5 })
    try {
        const wire = await timeout.connect()
        wire.socket.ping('does not extend authentication deadline')
        assert.equal((await wire.wait('error', undefined, 6500)).code, 'authentication_timeout')
        assert.equal((await wire.closed)[0], 1008)
    } finally { await timeout.cleanup() }
    console.log('mobile_ws_security_eval: passed (handshake gate, secret rotation, proxy trust, brute force, caps, flood, persistent quotas, KDF migration, deduplication, cancelled model accounting)')
} finally {
    for (const f of fixtures) await f.cleanup()
    for (const store of stores) await store.close()
    process.chdir(cwd)
    await fs.rm(dir, { recursive: true, force: true })
}
