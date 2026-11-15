import assert from 'node:assert/strict'

globalThis.logger = globalThis.logger || { info() {}, warn() {}, error() {}, debug() {} }
const { Config } = await import('../utils/config.js')
const { VectorDBClient } = await import('../utils/vector_db.js')

const originalFetch = globalThis.fetch
const originalEnabled = Config.enable_vector_memory
const client = new VectorDBClient()
let searchCalls = 0
let healthChecks = 0
let recoveries = 0

try {
    Config.enable_vector_memory = true
    client.waitForReady = async () => true
    client.probeHealth = async () => {
        healthChecks++
        return { compatible: true, ready: true }
    }
    client.recoverAfterRequestFailure = async () => { recoveries++; return true }
    globalThis.fetch = async url => {
        assert.match(String(url), /\/search$/)
        searchCalls++
        if (searchCalls === 1) {
            throw new TypeError('fetch failed', {
                cause: Object.assign(new Error('other side closed'), { code: 'UND_ERR_SOCKET' })
            })
        }
        return {
            ok: true,
            async json() { return { results: [{ id: 'memory-1', text: 'retrieved' }] } }
        }
    }
    const hits = await client.search('a relevant memory query')
    assert.deepEqual(hits, [{ id: 'memory-1', text: 'retrieved' }])
    assert.equal(searchCalls, 2, 'a transient socket close is retried')
    assert.equal(healthChecks, 1, 'the service is health-checked before retry')
    assert.equal(recoveries, 0, 'healthy service does not trigger a restart')
    assert.equal(client.lastError, '', 'successful retry clears the stale failure')

    searchCalls = 0
    healthChecks = 0
    client.probeHealth = async () => { healthChecks++; return { compatible: false, ready: false } }
    globalThis.fetch = async url => {
        assert.match(String(url), /\/search$/)
        searchCalls++
        throw new TypeError('fetch failed', {
            cause: Object.assign(new Error('other side closed'), { code: 'UND_ERR_SOCKET' })
        })
    }
    assert.deepEqual(await client.search('a relevant memory query'), [])
    await new Promise(resolve => setImmediate(resolve))
    assert.equal(searchCalls, 1, 'an unavailable server is not synchronously retried')
    assert.equal(healthChecks, 1, 'an unhealthy server is detected')
    assert.equal(recoveries, 1, 'recovery is scheduled without delaying chat')
    assert.match(client.lastError, /fetch failed/)

    searchCalls = 0
    healthChecks = 0
    globalThis.fetch = async url => {
        assert.match(String(url), /\/search$/)
        searchCalls++
        return { ok: false, status: 400, async text() { return 'invalid request' } }
    }
    assert.deepEqual(await client.search('a relevant memory query'), [])
    assert.equal(searchCalls, 1, 'non-transient client errors are not retried')
    assert.equal(healthChecks, 0, 'non-transient errors do not probe or restart service')
    assert.match(client.lastError, /HTTP 400/)

    const recoveryClient = new VectorDBClient()
    let initCalls = 0
    recoveryClient.probeHealth = async () => ({ compatible: false, ready: false })
    recoveryClient.init = async () => {
        initCalls++
        await new Promise(resolve => setTimeout(resolve, 10))
        return true
    }
    recoveryClient.waitForReady = async () => true
    await Promise.all([
        recoveryClient.recoverAfterRequestFailure(new Error('socket reset')),
        recoveryClient.recoverAfterRequestFailure(new Error('socket reset'))
    ])
    assert.equal(initCalls, 1, 'concurrent failures share one background recovery')
    recoveryClient.shutdown()

    console.log('vector_db_eval: passed (transient socket retry, background recovery, recovery deduplication, non-transient fail-fast)')
} finally {
    globalThis.fetch = originalFetch
    Config.enable_vector_memory = originalEnabled
    client.shutdown()
}
