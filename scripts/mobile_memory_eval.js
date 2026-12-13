import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'

const cwd = process.cwd(), dir = await fs.mkdtemp(path.join(os.tmpdir(), 'ai-mobile-memory-'))
process.chdir(dir)
process.env.AN0_CONFIG_DIR = path.join(dir, 'config')
globalThis.logger = { debug() {}, info() {}, warn() {}, error() {} }
const cache = new Map()
globalThis.redis = { async get(key) { return cache.get(key) }, async set(key, value) { cache.set(key, value) }, async del(key) { cache.delete(key) }, async expire() {} }
const { Config } = await import('../utils/config.js')
Config.enable_vector_memory = false
const { AIDatabase } = await import('../utils/database.js')
const { ConversationManager } = await import('../model/conversation.js')
const { buildSpeakerMeta, toModelHistory } = await import('../utils/speaker_context.js')
const db = new AIDatabase({ dbPath: path.join(dir, 'memory.db') })
let second
try {
    await db.waitForReady()
    second = new AIDatabase({ dbPath: path.join(dir, 'memory.db') })
    await second.waitForReady()
    const qq = new ConversationManager({ db, skipMigration: true })
    const mobile = new ConversationManager({ db: second, skipMigration: true })
    await Promise.all([qq.waitForMigration(), mobile.waitForMigration()])
    const pair = (i, source) => [
        { role: 'user', parts: [{ text: `question-${i}` }], meta: buildSpeakerMeta({ userId: '123456789', nickname: 'Alice', scope: 'private', source }) },
        { role: 'model', parts: [{ text: `answer-${i}` }], meta: buildSpeakerMeta({ isBot: true, nickname: 'AI', scope: 'private', source }) }
    ]
    await qq.appendUserHistory('123456789', pair('seed', 'direct_chat'))
    const staleQq = await qq.getUserHistory('123456789')
    const staleMobile = (await mobile.getUserHistoryWithCheckpoint('123456789')).history
    assert.equal(staleQq.length, 2)
    assert.equal(staleMobile.length, 2)
    // Both senders had the same old snapshot before generation; only their new pair is saved.
    await Promise.all(Array.from({ length: 40 }, (_, index) => (index % 2 ? qq : mobile).appendUserHistory('123456789', pair(index, index % 2 ? 'direct_chat' : 'mobile_chat'))))
    const history = (await qq.getUserHistoryWithCheckpoint('123456789')).history
    assert.equal(history.length, 82)
    for (let i = 0; i < history.length; i += 2) {
        assert.equal(history[i].role, 'user')
        assert.equal(history[i + 1].role, 'model')
        assert.equal(history[i].parts[0].text.replace('question', 'answer'), history[i + 1].parts[0].text)
    }
    assert.equal((await mobile.getUserHistory('123456789')).length, 82)
    const model = JSON.stringify(toModelHistory(history))
    assert.match(model, /历史对话来源：QQ 私聊/)
    assert.match(model, /历史对话来源：移动客户端/)
    assert.ok(history.every(turn => /^\d{4}-\d{2}-\d{2}$/.test(turn.date_str)))
    // A failure in the second row must not leave the first half of a conversation.
    await assert.rejects(mobile.appendUserHistory('123456789', [pair('bad', 'mobile_chat')[0], { role: 'model', parts: undefined }]))
    assert.equal((await db.getConversationHistory('123456789')).length, 82)
    await qq.appendUserHistory('123456789', pair('after-failure', 'direct_chat'))
    assert.equal((await db.getConversationHistory('123456789')).length, 84)
    const originalDel = redis.del
    cache.set('ai-plugin:history:123456789', JSON.stringify(staleQq))
    redis.del = async () => new Promise(() => {})
    await qq.appendUserHistory('123456789', pair('redis-stalled', 'direct_chat'))
    assert.equal((await qq.getUserHistory('123456789')).length, 86)
    redis.del = originalDel
    await mobile.appendUserHistory('123456789', pair('redis-restored', 'mobile_chat'))
    assert.equal(cache.has('ai-plugin:history:123456789'), false)
    assert.equal((await qq.getUserHistory('123456789')).length, 88)
    cache.delete('ai-plugin:history:123456789')
    const originalRead = db.getConversationHistory.bind(db)
    let releaseRead, enteredRead
    const readPaused = new Promise(resolve => { enteredRead = resolve })
    const readGate = new Promise(resolve => { releaseRead = resolve })
    db.getConversationHistory = async userId => {
        const snapshot = await originalRead(userId)
        enteredRead(); await readGate; return snapshot
    }
    const oldRead = qq.getUserHistory('123456789')
    await readPaused
    await mobile.appendUserHistory('123456789', pair('read-race', 'mobile_chat'))
    releaseRead(); assert.equal((await oldRead).length, 88)
    db.getConversationHistory = originalRead
    assert.equal(cache.has('ai-plugin:history:123456789'), false)
    assert.equal((await qq.getUserHistory('123456789')).length, 90)
    await mobile.appendUserHistory('mobile_isolated', pair('isolated', 'mobile_chat'))
    assert.equal((await db.getConversationHistory('mobile_isolated')).length, 2)
    assert.equal((await db.getConversationHistory('another_user')).length, 0)
    console.log('mobile_memory_eval: passed (concurrent QQ/mobile appends, atomic pairs, source, cache, isolation)')
} finally {
    if (second) await new Promise((resolve, reject) => second.db.close(error => error ? reject(error) : resolve()))
    await new Promise((resolve, reject) => db.db.close(error => error ? reject(error) : resolve()))
    process.chdir(cwd)
    await fs.rm(dir, { recursive: true, force: true })
}
