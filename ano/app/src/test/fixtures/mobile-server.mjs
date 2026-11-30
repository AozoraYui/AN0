// Real plugin transport and SQLite, with an isolated directory and deterministic AI.
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'

const temporary = await fs.mkdtemp(path.join(os.tmpdir(), 'ano-integration-'))
process.chdir(temporary)
globalThis.logger = { debug() {}, info() {}, warn() {}, error() {} }
const cache = new Map()
globalThis.redis = { async get(key) { return cache.get(key) }, async set(key, value) { cache.set(key, value) }, async del(key) { cache.delete(key) }, async expire() {} }
const { Config } = await import('../../../../../utils/config.js')
Config.enable_vector_memory = false
Config.AUTO_SUMMARY_THRESHOLD = 0
const { MobileWsServer } = await import('../../../../../utils/mobile_ws.js')
const { MobileAccountStore } = await import('../../../../../utils/mobile_account_store.js')
const { ConversationManager } = await import('../../../../../model/conversation.js')
const { AIDatabase } = await import('../../../../../utils/database.js')
const store = new MobileAccountStore({ dbPath: path.join(temporary, 'account.db') })
const db = new AIDatabase({ dbPath: path.join(temporary, 'memory.db') })
const manager = new ConversationManager({ db, skipMigration: true })
const access = await store.ensureServerAccessKey()
const pairing = await store.createPairingToken('123456789')
const client = {
    activeModelPools: { flash: { chat: [{}] } },
    async makeRequest(type, payload, group, maxTokens, options) {
        return { success: true, data: options.stage === 'mobile_chat_input_safety'
            ? JSON.stringify({ decision: 'allow', confidence: 0.99, categories: [] })
            : '## ANO 测试回复\n\n**连接成功**，这条回复会写入共享记忆。' }
    }
}
const server = new MobileWsServer({ client, accountStore: store, conversationManager: manager,
    config: { enabled: true, port: 0, max_auth_per_minute: 120 } })
await server.start()
process.stdout.write('ANO_FIXTURE:' + JSON.stringify({
    url: `ws://127.0.0.1:${server.httpServer.address().port}/ai-plugin/mobile`,
    access: access.token, pairing: pairing.token
}) + '\n')
let closing = false
async function shutdown() {
    if (closing) return
    closing = true
    await server.close()
    await store.close()
    await new Promise(resolve => db.db.close(() => resolve()))
    await fs.rm(temporary, { recursive: true, force: true })
    process.exit(0)
}
process.on('SIGTERM', shutdown)
process.on('SIGINT', shutdown)
process.stdin.resume()
process.stdin.on('end', shutdown)
