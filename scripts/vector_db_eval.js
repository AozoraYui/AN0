import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import fsp from 'node:fs/promises'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const capturedLogs = []
globalThis.logger = {
    info: (...args) => capturedLogs.push(`info ${args.map(String).join(' ')}`),
    warn: (...args) => capturedLogs.push(`warn ${args.map(String).join(' ')}`),
    error: (...args) => capturedLogs.push(`error ${args.map(String).join(' ')}`),
    debug: (...args) => capturedLogs.push(`debug ${args.map(String).join(' ')}`)
}
const { Config } = await import('../utils/config.js')
const { runWithPluginLogContext } = await import('../utils/plugin_logger.js')
const { VectorDBClient, isChromaCorruptionText, vectorDB } = await import('../utils/vector_db.js')
const { migrateVectorMemoryFromSQLite, pauseVectorMemoryMigration, getVectorMemoryStatus, summarizeVectorProgress, vectorMemory } = await import('../utils/vector_memory.js')
const { isSensitiveWorkspacePath, WORKSPACE_SENSITIVE_RG_EXCLUDES } = await import('../utils/file_access.js')

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url))
const PLUGIN_DIR = path.dirname(SCRIPT_DIR)
const VECTOR_SERVER_PY = path.join(PLUGIN_DIR, 'scripts', 'vector_server.py')
const VECTOR_STATE_FILE = path.join(PLUGIN_DIR, 'data', 'vector_index_state.json')

const originalFetch = globalThis.fetch
const originalEnabled = Config.enable_vector_memory
const client = new VectorDBClient()
let searchCalls = 0
let healthChecks = 0
let recoveries = 0

function getFreePort() {
    return new Promise((resolve, reject) => {
        const srv = net.createServer()
        srv.unref()
        srv.on('error', reject)
        srv.listen(0, '127.0.0.1', () => {
            const port = srv.address().port
            srv.close(() => resolve(port))
        })
    })
}

async function waitForChildExit(child, timeoutMs = 15000) {
    if (child.exitCode !== null) return child.exitCode
    return await new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error('python child exit timeout')), timeoutMs)
        child.once('exit', code => {
            clearTimeout(timer)
            resolve(code)
        })
    })
}

const tempRoot = await fsp.mkdtemp(path.join(os.tmpdir(), 'ai-vector-eval-'))
const hadOrigStateFile = fs.existsSync(VECTOR_STATE_FILE)
const origStateContent = hadOrigStateFile ? await fsp.readFile(VECTOR_STATE_FILE, 'utf8') : null

try {
    // 1. Existing retry, background recovery, deduplication, non-transient fail-fast tests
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

    let capturedQueryLen = 0
    globalThis.fetch = async (url, init) => {
        assert.match(String(url), /\/search$/)
        const payload = JSON.parse(String(init?.body || '{}'))
        capturedQueryLen = String(payload.query || '').length
        assert.ok(capturedQueryLen > 0 && capturedQueryLen <= 4000, `oversized search query must be truncated safely, got ${capturedQueryLen}`)
        return {
            ok: true,
            async json() { return { results: [{ id: 'long-1', text: 'ok' }] } }
        }
    }
    const longHits = await client.search('长文本'.repeat(6000))
    assert.deepEqual(longHits, [{ id: 'long-1', text: 'ok' }])
    assert.equal(capturedQueryLen, 4000, 'oversized query should be capped at 4000 chars before hitting vector server')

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

    // 2. Exponential init backoff & force bypass
    const backoffClient = new VectorDBClient({ backoffScheduleMs: [30000, 60000, 120000] })
    let internalInitAttempts = 0
    backoffClient._init = async () => {
        internalInitAttempts++
        backoffClient.lastError = 'InternalError: Failed to apply logs to the hnsw segment writer'
        return false
    }
    backoffClient.checkHealth = async () => false
    assert.equal(await backoffClient.init(), false)
    assert.equal(internalInitAttempts, 1)
    assert.equal(backoffClient.initFailureCount, 1)
    assert.equal(backoffClient.isInInitBackoff(), true)
    const firstRetryAt = backoffClient.nextInitRetryAt
    assert.equal(await backoffClient.waitForReady(0), false)
    assert.equal(await backoffClient.init(), false)
    assert.equal(internalInitAttempts, 1, 'calls during backoff must not re-spawn init')
    assert.equal(await backoffClient.init({ force: true }), false)
    assert.equal(internalInitAttempts, 2, 'force=true bypasses backoff')
    assert.equal(backoffClient.initFailureCount, 1, 'force clears prior failure count before recording fresh failure')
    assert.ok(backoffClient.nextInitRetryAt >= firstRetryAt)
    backoffClient._init = async () => { backoffClient.isReady = true; return true }
    assert.equal(await backoffClient.init({ force: true }), true)
    assert.equal(backoffClient.initFailureCount, 0)
    assert.equal(backoffClient.isInInitBackoff(), false)
    backoffClient.shutdown()

    // 3. ALS log context isolation: vectorDB.init() triggered inside mobile request context must never tag logs with requestId
    const alsClient = new VectorDBClient({ backoffScheduleMs: [5000] })
    const alsLogStart = capturedLogs.length
    alsClient._init = async () => {
        // Trigger log inside _init via pluginLogger (same logger used by vector_db.js)
        const { pluginLogger } = await import('../utils/plugin_logger.js')
        pluginLogger.info('[AI-Plugin] [向量服务] als isolation probe line')
        return false
    }
    await runWithPluginLogContext({ source: 'mobile_client', requestId: 'mobile-als-leak-test-42' }, async () => {
        await alsClient.init()
    })
    const alsLogs = capturedLogs.slice(alsLogStart).join('\n')
    assert.match(alsLogs, /als isolation probe line/)
    assert.equal(alsLogs.includes('mobile-als-leak-test-42'), false, 'vector init logs must not inherit mobile request ALS context')
    assert.equal(alsLogs.includes('source=mobile_client') || alsLogs.includes('[mobile '), false, 'vector init logs must not inherit mobile source ALS context')
    alsClient.shutdown()

    // 4. Corruption text detection & quarantineAndResetStorage safety + backup retention
    assert.equal(isChromaCorruptionText('chromadb.errors.InternalError: Error sending backfill request to compactor: Failed to apply logs to the hnsw segment writer'), true)
    assert.equal(isChromaCorruptionText('sqlite3.DatabaseError: database disk image is malformed'), true)
    assert.equal(isChromaCorruptionText('normal network timeout'), false)

    const storageParent = path.join(tempRoot, 'storage-test')
    const chromaDir = path.join(storageParent, 'chroma_db')
    const sqliteFile = path.join(storageParent, 'memory.db')
    await fsp.mkdir(chromaDir, { recursive: true })
    await fsp.writeFile(path.join(chromaDir, 'corrupt.bin'), 'broken-hnsw', 'utf8')
    await fsp.writeFile(sqliteFile, 'precious-sqlite-data', 'utf8')

    const storageClient = new VectorDBClient({ dataDir: chromaDir })
    const q1 = await storageClient.quarantineAndResetStorage('hnsw corruption 1')
    assert.equal(q1.ok, true)
    assert.ok(q1.backupPath && fs.existsSync(path.join(q1.backupPath, 'corrupt.bin')))
    assert.equal(fs.existsSync(chromaDir), true)
    assert.equal((await fsp.readdir(chromaDir)).length, 0, 'clean chroma_db directory recreated')
    assert.equal(await fsp.readFile(sqliteFile, 'utf8'), 'precious-sqlite-data', 'sibling SQLite file must never be touched')

    // Create 2 more corruptions -> total 3 quarantines -> max 2 retained
    await fsp.writeFile(path.join(chromaDir, 'corrupt2.bin'), 'b2', 'utf8')
    await storageClient.quarantineAndResetStorage('hnsw corruption 2')
    await fsp.writeFile(path.join(chromaDir, 'corrupt3.bin'), 'b3', 'utf8')
    await storageClient.quarantineAndResetStorage('hnsw corruption 3')
    const backups = (await fsp.readdir(storageParent)).filter(name => name.startsWith('chroma_db.corrupt.'))
    assert.equal(backups.length, 2, `should retain at most 2 corrupt backups, got ${backups.length}`)

    // Symlink target must be rejected
    const symlinkTarget = path.join(tempRoot, 'real-target')
    const symlinkPath = path.join(tempRoot, 'chroma_link')
    await fsp.mkdir(symlinkTarget, { recursive: true })
    await fsp.symlink(symlinkTarget, symlinkPath)
    const symlinkClient = new VectorDBClient({ dataDir: symlinkPath })
    await assert.rejects(() => symlinkClient.quarantineAndResetStorage('symlink test'), /符号链接/)
    storageClient.shutdown()
    symlinkClient.shutdown()

    // 5. file_access.js sensitive path protection for chroma_db.corrupt.*
    assert.equal(isSensitiveWorkspacePath(path.join(PLUGIN_DIR, 'data', 'chroma_db.corrupt.20261211-012000', 'chroma.sqlite3')), true)
    assert.equal(isSensitiveWorkspacePath(path.join(PLUGIN_DIR, 'data', 'chroma_db.corrupt.20261211-012000')), true)
    assert.equal(isSensitiveWorkspacePath(path.join(PLUGIN_DIR, 'data', '.chroma_db.lock')), true)
    assert.ok(WORKSPACE_SENSITIVE_RG_EXCLUDES.includes('!**/data/chroma_db*/**'))
    assert.ok(WORKSPACE_SENSITIVE_RG_EXCLUDES.includes('!**/data/.chroma_db.lock'))

    // 6. #ai向量重建 deadlock recovery & corruption callback clearing stale vector_index_state.json
    await fsp.mkdir(path.dirname(VECTOR_STATE_FILE), { recursive: true })
    await fsp.writeFile(VECTOR_STATE_FILE, JSON.stringify({ schemaVersion: 2, lastIds: { user_histories: 999 } }), 'utf8')

    const origInit = vectorDB.init.bind(vectorDB)
    const origWait = vectorDB.waitForReady.bind(vectorDB)
    const origQuarantine = vectorDB.quarantineAndResetStorage.bind(vectorDB)
    const origAddDocs = vectorDB.addDocuments.bind(vectorDB)
    const origStats = vectorDB.stats.bind(vectorDB)
    let initFailFirst = true
    let quarantineCalled = 0
    let addedDocsCount = 0
    const fakeDb = {
        async getVectorSourceCounts() {
            return {
                user_histories: { count: 1, maxId: 1 },
                group_message_logs: { count: 0, maxId: 0 },
                memory_checkpoints: { count: 0, maxId: 0 },
                summary_cache: { count: 0, maxId: 0 },
                user_profiles: { count: 0, maxId: 0 }
            }
        },
        async getVectorHistoryRowsAfter(lastId) {
            return lastId === 0 ? [{ id: 1, user_id: 'u1', role: 'user', parts: [{ text: '测试向量重建记录' }], created_at: '2026-12-11 01:00:00', meta: {} }] : []
        },
        async getVectorGroupMessageRowsAfter() { return [] },
        async getVectorCheckpointRowsAfter() { return [] },
        async getVectorSummaryRowsAfter() { return [] },
        async getVectorProfileRows() { return [] }
    }
    try {
        vectorDB.init = async () => {
            if (initFailFirst) {
                vectorDB.lastError = 'chromadb.errors.InternalError: Failed to apply logs to the hnsw segment writer'
                vectorDB.lastErrorCode = 'chroma_corrupted'
                return false
            }
            vectorDB.isReady = true
            vectorDB.lastError = ''
            vectorDB.lastErrorCode = ''
            return true
        }
        vectorDB.waitForReady = async () => !initFailFirst
        vectorDB.quarantineAndResetStorage = async (reason) => {
            quarantineCalled++
            initFailFirst = false
            vectorDB.recoveredFromCorruption = true
            vectorDB.recoveryInfo = { backupPath: '/tmp/fake-corrupt-backup', reason }
            return { ok: true, backupPath: '/tmp/fake-corrupt-backup' }
        }
        vectorDB.addDocuments = async (docs) => { addedDocsCount += docs.length; return true }
        vectorDB.stats = async () => ({
            enabled: true, ready: true, count: addedDocsCount,
            recovered: vectorDB.recoveredFromCorruption, recoveryInfo: vectorDB.recoveryInfo
        })

        const rebuildResult = await migrateVectorMemoryFromSQLite(fakeDb, { rebuild: true })
        assert.equal(rebuildResult.ok, true, `rebuild should recover from HNSW corruption without deadlocking: ${JSON.stringify(rebuildResult)}`)
        assert.equal(quarantineCalled, 1)
        assert.ok(addedDocsCount >= 1, 'SQLite rows should be re-indexed after quarantine')

        const memStatus = await getVectorMemoryStatus(fakeDb)
        assert.equal(memStatus.recovered, true)
        assert.equal(memStatus.recoveryInfo?.backupPath, '/tmp/fake-corrupt-backup')

        // Corruption recovery listener must delete stale state file immediately
        await fsp.writeFile(VECTOR_STATE_FILE, JSON.stringify({ stale: true }), 'utf8')
        vectorDB._notifyCorruptionRecovered({ backupPath: '/tmp/auto-recover-backup', reason: 'hnsw writer error' })
        assert.equal(fs.existsSync(VECTOR_STATE_FILE), false, 'corruption recovery callback must immediately remove stale state file')
    } finally {
        vectorDB.init = origInit
        vectorDB.waitForReady = origWait
        vectorDB.quarantineAndResetStorage = origQuarantine
        vectorDB.addDocuments = origAddDocs
        vectorDB.stats = origStats
        vectorDB.isReady = false
        vectorDB.recoveredFromCorruption = false
        vectorDB.recoveryInfo = null
    }

    // 7. Real Python subprocess verification of scripts/vector_server.py with mock chromadb & sentence_transformers
    globalThis.fetch = originalFetch
    const mockSite = path.join(tempRoot, 'mock-python')
    await fsp.mkdir(path.join(mockSite, 'chromadb', 'api'), { recursive: true })
    await fsp.writeFile(path.join(mockSite, 'sentence_transformers.py'), `
import os
class SentenceTransformer:
    def __init__(self, model_name):
        self.model_name = model_name
        counter_file = os.environ.get("MOCK_MODEL_LOAD_LOG", "")
        if counter_file:
            with open(counter_file, "a", encoding="utf-8") as fh:
                fh.write("load\\n")
    def encode(self, texts, normalize_embeddings=True, show_progress_bar=False):
        if isinstance(texts, list):
            return [[0.1, 0.2, 0.3] for _ in texts]
        return [0.1, 0.2, 0.3]
`, 'utf8')
    await fsp.writeFile(path.join(mockSite, 'chromadb', 'api', '__init__.py'), '', 'utf8')
    await fsp.writeFile(path.join(mockSite, 'chromadb', 'api', 'shared_system_client.py'), `
class SharedSystemClient:
    cleared = 0
    @classmethod
    def clear_system_cache(cls):
        cls.cleared += 1
`, 'utf8')
    await fsp.writeFile(path.join(mockSite, 'chromadb', '__init__.py'), `
import os
from chromadb.api.shared_system_client import SharedSystemClient

class InternalError(Exception):
    pass

import time

def _append_event(name):
    log_path = os.environ.get("MOCK_EVENT_LOG", "")
    if log_path:
        with open(log_path, "a", encoding="utf-8") as fh:
            fh.write(f"{name}\\n")
            fh.flush()

class _FakeSystem:
    def __init__(self, state):
        self._state = state
    def stop(self):
        self._state["stopped"] += 1
        _append_event("system_stop")

class _FakeCollection:
    def __init__(self, db_path, system_state):
        self.db_path = db_path
        self._system_state = system_state
        self._docs = {}
    def count(self):
        if os.path.exists(os.path.join(self.db_path, "CORRUPT_MARKER")):
            raise InternalError("Error executing plan: Error sending backfill request to compactor: Failed to apply logs to the hnsw segment writer")
        return len(self._docs)
    def upsert(self, ids, embeddings=None, documents=None, metadatas=None):
        _append_event("upsert_start")
        delay_ms = int(os.environ.get("MOCK_UPSERT_DELAY_MS", "0") or "0")
        if delay_ms > 0:
            time.sleep(delay_ms / 1000.0)
        for doc_id in ids:
            self._docs[doc_id] = True
        _append_event("upsert_done")

class PersistentClient:
    _cache = {}
    def __init__(self, path):
        # Simulate ChromaDB SharedSystemClient caching: if cache wasn't cleared, reuse stale path!
        if path in PersistentClient._cache:
            self._effective_path, self._state = PersistentClient._cache[path]
        else:
            self._state = {"stopped": 0}
            self._effective_path = path
            PersistentClient._cache[path] = (path, self._state)
        self._system = _FakeSystem(self._state)
    @classmethod
    def clear_system_cache(cls):
        cls._cache.clear()
        SharedSystemClient.clear_system_cache()
    def get_or_create_collection(self, name):
        return _FakeCollection(self._effective_path, self._state)
`, 'utf8')

    // Scenario 7A: Auto-recover ON -> single model load, quarantines corrupt dir, serves healthy /health with recovered=true
    const pyAutoDir = path.join(tempRoot, 'py-auto', 'chroma_db')
    const loadLog = path.join(tempRoot, 'py-auto', 'loads.txt')
    await fsp.mkdir(pyAutoDir, { recursive: true })
    await fsp.writeFile(path.join(pyAutoDir, 'CORRUPT_MARKER'), 'boom', 'utf8')
    const portAuto = await getFreePort()
    const token = 'vector-eval-secret-token-1234567890'
    const pyAuto = spawn('python3', [VECTOR_SERVER_PY, pyAutoDir, '127.0.0.1', String(portAuto), 'mock-model'], {
        stdio: ['ignore', 'pipe', 'pipe'],
        env: {
            ...process.env,
            PYTHONUNBUFFERED: '1',
            PYTHONPATH: mockSite,
            AI_PLUGIN_VECTOR_AUTH_TOKEN: token,
            AI_PLUGIN_VECTOR_AUTO_RECOVER: '1',
            MOCK_MODEL_LOAD_LOG: loadLog
        }
    })
    let pyAutoOut = ''
    pyAuto.stdout.on('data', d => { pyAutoOut += d.toString() })
    pyAuto.stderr.on('data', d => { pyAutoOut += d.toString() })
    try {
        let healthData = null
        const deadline = Date.now() + 10000
        while (Date.now() < deadline) {
            try {
                const res = await fetch(`http://127.0.0.1:${portAuto}/health`, {
                    headers: { Authorization: `Bearer ${token}` },
                    signal: AbortSignal.timeout(2000)
                })
                if (res.ok) {
                    const data = await res.json()
                    if (data.ready) { healthData = data; break }
                }
            } catch { /* waiting for server startup */ }
            await new Promise(r => setTimeout(r, 100))
        }
        assert.ok(healthData, `vector_server.py should auto-recover and become ready; output:\n${pyAutoOut}`)
        assert.equal(healthData.ready, true)
        assert.equal(healthData.recovered, true)
        assert.equal(healthData.server_version, '2026-12-11.2')
        assert.ok(healthData.recovery_backup && fs.existsSync(path.join(healthData.recovery_backup, 'CORRUPT_MARKER')))
        assert.equal(fs.existsSync(path.join(pyAutoDir, 'CORRUPT_MARKER')), false, 'clean chroma_db must not have corrupt marker')
        const modelLoads = (await fsp.readFile(loadLog, 'utf8')).trim().split('\n').filter(Boolean)
        assert.equal(modelLoads.length, 1, 'embedding model must be loaded only once during corruption auto-recovery')
        const statsRes = await fetch(`http://127.0.0.1:${portAuto}/stats`, { headers: { Authorization: `Bearer ${token}` } })
        const statsJson = await statsRes.json()
        assert.equal(statsJson.ready, true)
        assert.equal(statsJson.recovered, true)
        assert.equal(statsJson.count, 0)
    } finally {
        pyAuto.kill('SIGTERM')
        await waitForChildExit(pyAuto, 5000).catch(() => pyAuto.kill('SIGKILL'))
    }

    // Scenario 7B: Auto-recover OFF -> must exit with non-zero exit code (1), not 0
    const pyNoRecDir = path.join(tempRoot, 'py-norec', 'chroma_db')
    await fsp.mkdir(pyNoRecDir, { recursive: true })
    await fsp.writeFile(path.join(pyNoRecDir, 'CORRUPT_MARKER'), 'boom', 'utf8')
    const portNoRec = await getFreePort()
    const pyNoRec = spawn('python3', [VECTOR_SERVER_PY, pyNoRecDir, '127.0.0.1', String(portNoRec), 'mock-model'], {
        stdio: ['ignore', 'pipe', 'pipe'],
        env: {
            ...process.env,
            PYTHONUNBUFFERED: '1',
            PYTHONPATH: mockSite,
            AI_PLUGIN_VECTOR_AUTH_TOKEN: token,
            AI_PLUGIN_VECTOR_AUTO_RECOVER: '0'
        }
    })
    let pyNoRecOut = ''
    pyNoRec.stdout.on('data', d => { pyNoRecOut += d.toString() })
    pyNoRec.stderr.on('data', d => { pyNoRecOut += d.toString() })
    const noRecCode = await waitForChildExit(pyNoRec, 10000)
    assert.equal(noRecCode, 1, `init failure must exit with code 1 instead of 0; got ${noRecCode}\n${pyNoRecOut}`)
    assert.match(pyNoRecOut, /Failed to apply logs to the hnsw segment writer/)


    // Scenario 7C: Full Node VectorDBClient <-> vector_server.py auto-recovery + real child ALS log isolation
    const pyE2eDir = path.join(tempRoot, 'py-e2e', 'chroma_db')
    await fsp.mkdir(pyE2eDir, { recursive: true })
    await fsp.writeFile(path.join(pyE2eDir, 'CORRUPT_MARKER'), 'boom-e2e', 'utf8')
    const portE2e = await getFreePort()
    const origPort = Config.VECTOR_SERVER_PORT
    const origPythonPath = process.env.PYTHONPATH
    const e2eClient = new VectorDBClient({ dataDir: pyE2eDir })
    const recoveredEvents = []
    e2eClient.onCorruptionRecovered(info => recoveredEvents.push(info))
    const e2eLogStart = capturedLogs.length
    try {
        Config.VECTOR_SERVER_PORT = portE2e
        process.env.PYTHONPATH = origPythonPath ? `${mockSite}${path.delimiter}${origPythonPath}` : mockSite
        const ok = await runWithPluginLogContext({ source: 'mobile_client', requestId: 'mobile-e2e-als-777' }, () => e2eClient.init())
        assert.equal(ok, true, `VectorDBClient <-> vector_server.py E2E recovery failed: ${e2eClient.lastError}`)
        assert.equal(e2eClient.recoveredFromCorruption, true)
        assert.equal(recoveredEvents.length, 1, 'onCorruptionRecovered must fire exactly once (deduplicated across stdout + /health)')
        assert.ok(recoveredEvents[0].backupPath && fs.existsSync(path.join(recoveredEvents[0].backupPath, 'CORRUPT_MARKER')))
        const e2eStats = await e2eClient.stats()
        assert.equal(e2eStats.ready, true)
        assert.equal(e2eStats.recovered, true)
        const e2eLogs = capturedLogs.slice(e2eLogStart).join('\n')
        assert.match(e2eLogs, /Vector database ready/)
        assert.equal(e2eLogs.includes('mobile-e2e-als-777'), false, 'real child stdout/exit logs must not carry mobile requestId')
        assert.equal(e2eLogs.includes('source=mobile_client') || e2eLogs.includes('[mobile '), false, 'real child stdout/exit logs must not carry mobile source')
    } finally {
        e2eClient.shutdown()
        Config.VECTOR_SERVER_PORT = origPort
        if (origPythonPath === undefined) delete process.env.PYTHONPATH
        else process.env.PYTHONPATH = origPythonPath
    }


    // Scenario 7D: Graceful SIGTERM mid-write finishes in-flight upsert, sends HTTP 200, then flushes _system.stop() and exits 0
    const pyGraceDir = path.join(tempRoot, 'py-grace', 'chroma_db')
    const graceEventLog = path.join(tempRoot, 'py-grace', 'events.log')
    await fsp.mkdir(pyGraceDir, { recursive: true })
    const portGrace = await getFreePort()
    const pyGrace = spawn('python3', [VECTOR_SERVER_PY, pyGraceDir, '127.0.0.1', String(portGrace), 'mock-model'], {
        stdio: ['ignore', 'pipe', 'pipe'],
        env: {
            ...process.env,
            PYTHONUNBUFFERED: '1',
            PYTHONPATH: mockSite,
            AI_PLUGIN_VECTOR_AUTH_TOKEN: token,
            MOCK_UPSERT_DELAY_MS: '350',
            MOCK_EVENT_LOG: graceEventLog
        }
    })
    let pyGraceOut = ''
    pyGrace.stdout.on('data', d => { pyGraceOut += d.toString() })
    pyGrace.stderr.on('data', d => { pyGraceOut += d.toString() })
    try {
        let ready = false
        const deadline = Date.now() + 10000
        while (Date.now() < deadline) {
            try {
                const res = await fetch(`http://127.0.0.1:${portGrace}/health`, {
                    headers: { Authorization: `Bearer ${token}` },
                    signal: AbortSignal.timeout(2000)
                })
                if (res.ok && (await res.json()).ready) { ready = true; break }
            } catch { /* wait */ }
            await new Promise(r => setTimeout(r, 80))
        }
        assert.equal(ready, true, `pyGrace should become ready; output:\n${pyGraceOut}`)

        const addPromise = fetch(`http://127.0.0.1:${portGrace}/add`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
            body: JSON.stringify({ id: 'grace-doc-1', text: 'in-flight write during SIGTERM' }),
            signal: AbortSignal.timeout(5000)
        })
        const waitStartDeadline = Date.now() + 5000
        while (Date.now() < waitStartDeadline) {
            if (fs.existsSync(graceEventLog) && (await fsp.readFile(graceEventLog, 'utf8')).includes('upsert_start')) break
            await new Promise(r => setTimeout(r, 20))
        }
        pyGrace.kill('SIGTERM')
        const addRes = await addPromise
        assert.equal(addRes.status, 200, 'in-flight write started before SIGTERM must finish and return HTTP 200')
        const addJson = await addRes.json()
        assert.equal(addJson.success, true)
        const graceCode = await waitForChildExit(pyGrace, 10000)
        assert.equal(graceCode, 0, `graceful SIGTERM shutdown must exit 0; got ${graceCode}\n${pyGraceOut}`)
        const events = (await fsp.readFile(graceEventLog, 'utf8')).trim().split('\n').filter(Boolean)
        assert.deepEqual(events, ['upsert_start', 'upsert_done', 'system_stop'], `expected strict flush order, got ${JSON.stringify(events)}`)
        assert.match(pyGraceOut, /Received SIGTERM, shutting down vector server gracefully/)
        assert.match(pyGraceOut, /Vector database flushed and closed cleanly/)
    } finally {
        if (pyGrace.exitCode === null) pyGrace.kill('SIGKILL')
    }

    // Scenario 7E: Exclusive single-instance storage lock blocks concurrent open AND hands off cleanly across restart
    const pyLockParent = path.join(tempRoot, 'py-lock')
    const pyLockDir = path.join(pyLockParent, 'chroma_db')
    const lockEventLog = path.join(pyLockParent, 'events.log')
    await fsp.mkdir(pyLockDir, { recursive: true })
    const portLock1 = await getFreePort()
    const portLock2 = await getFreePort()
    const portLock3 = await getFreePort()
    const waitReady = async (port) => {
        const deadline = Date.now() + 10000
        while (Date.now() < deadline) {
            try {
                const res = await fetch(`http://127.0.0.1:${port}/health`, {
                    headers: { Authorization: `Bearer ${token}` },
                    signal: AbortSignal.timeout(2000)
                })
                if (res.ok && (await res.json()).ready) return true
            } catch { /* wait */ }
            await new Promise(r => setTimeout(r, 80))
        }
        return false
    }
    const pyLock1 = spawn('python3', [VECTOR_SERVER_PY, pyLockDir, '127.0.0.1', String(portLock1), 'mock-model'], {
        stdio: ['ignore', 'pipe', 'pipe'],
        env: {
            ...process.env,
            PYTHONUNBUFFERED: '1',
            PYTHONPATH: mockSite,
            AI_PLUGIN_VECTOR_AUTH_TOKEN: token,
            MOCK_UPSERT_DELAY_MS: '350',
            MOCK_EVENT_LOG: lockEventLog
        }
    })
    let pyLock1Out = ''
    pyLock1.stdout.on('data', d => { pyLock1Out += d.toString() })
    pyLock1.stderr.on('data', d => { pyLock1Out += d.toString() })
    let pyLock3 = null
    try {
        assert.equal(await waitReady(portLock1), true, `pyLock1 failed to start:\n${pyLock1Out}`)

        // Second process on same chroma_db must fail with storage_locked without touching or quarantining chroma_db
        const pyLock2 = spawn('python3', [VECTOR_SERVER_PY, pyLockDir, '127.0.0.1', String(portLock2), 'mock-model'], {
            stdio: ['ignore', 'pipe', 'pipe'],
            env: {
                ...process.env,
                PYTHONUNBUFFERED: '1',
                PYTHONPATH: mockSite,
                AI_PLUGIN_VECTOR_AUTH_TOKEN: token,
                AI_PLUGIN_VECTOR_LOCK_WAIT_SECONDS: '0.4'
            }
        })
        let pyLock2Out = ''
        pyLock2.stdout.on('data', d => { pyLock2Out += d.toString() })
        pyLock2.stderr.on('data', d => { pyLock2Out += d.toString() })
        const lock2Code = await waitForChildExit(pyLock2, 10000)
        assert.equal(lock2Code, 1, `concurrent process must exit 1 when lock held; got ${lock2Code}\n${pyLock2Out}`)
        assert.match(pyLock2Out, /Another vector_server process holds the ChromaDB lock/)
        const corruptDirs = (await fsp.readdir(pyLockParent)).filter(name => name.startsWith('chroma_db.corrupt.'))
        assert.equal(corruptDirs.length, 0, 'lock contention must NOT trigger corruption quarantine')

        // Graceful handoff: start slow write on pyLock1, send SIGTERM, immediately launch pyLock3 -> pyLock3 waits for flush & starts cleanly
        const handoffWrite = fetch(`http://127.0.0.1:${portLock1}/add`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
            body: JSON.stringify({ id: 'handoff-doc-1', text: 'handoff write' }),
            signal: AbortSignal.timeout(5000)
        })
        const waitStart = Date.now() + 5000
        while (Date.now() < waitStart) {
            if (fs.existsSync(lockEventLog) && (await fsp.readFile(lockEventLog, 'utf8')).includes('upsert_start')) break
            await new Promise(r => setTimeout(r, 20))
        }
        pyLock1.kill('SIGTERM')
        pyLock3 = spawn('python3', [VECTOR_SERVER_PY, pyLockDir, '127.0.0.1', String(portLock3), 'mock-model'], {
            stdio: ['ignore', 'pipe', 'pipe'],
            env: {
                ...process.env,
                PYTHONUNBUFFERED: '1',
                PYTHONPATH: mockSite,
                AI_PLUGIN_VECTOR_AUTH_TOKEN: token,
                AI_PLUGIN_VECTOR_LOCK_WAIT_SECONDS: '5'
            }
        })
        let pyLock3Out = ''
        pyLock3.stdout.on('data', d => { pyLock3Out += d.toString() })
        pyLock3.stderr.on('data', d => { pyLock3Out += d.toString() })
        const handoffRes = await handoffWrite
        assert.equal(handoffRes.status, 200)
        assert.equal(await waitForChildExit(pyLock1, 10000), 0)
        assert.equal(await waitReady(portLock3), true, `pyLock3 should wait for lock release and start cleanly:\n${pyLock3Out}`)
        pyLock3.kill('SIGTERM')
        assert.equal(await waitForChildExit(pyLock3, 10000), 0)
    } finally {
        if (pyLock1.exitCode === null) pyLock1.kill('SIGKILL')
        if (pyLock3 && pyLock3.exitCode === null) pyLock3.kill('SIGKILL')
    }

    // Scenario 7F: Closed stdout/stderr pipes during SIGTERM (simulating parent Node process.exit() on #重启) still flushes cleanly without BrokenPipeError
    const pyPipeDir = path.join(tempRoot, 'py-pipe', 'chroma_db')
    const pipeEventLog = path.join(tempRoot, 'py-pipe', 'events.log')
    await fsp.mkdir(pyPipeDir, { recursive: true })
    const portPipe = await getFreePort()
    const pyPipe = spawn('python3', [VECTOR_SERVER_PY, pyPipeDir, '127.0.0.1', String(portPipe), 'mock-model'], {
        stdio: ['ignore', 'pipe', 'pipe'],
        env: {
            ...process.env,
            PYTHONUNBUFFERED: '1',
            PYTHONPATH: mockSite,
            AI_PLUGIN_VECTOR_AUTH_TOKEN: token,
            MOCK_UPSERT_DELAY_MS: '350',
            MOCK_EVENT_LOG: pipeEventLog
        }
    })
    pyPipe.stdout.resume()
    pyPipe.stderr.resume()
    try {
        assert.equal(await waitReady(portPipe), true, 'pyPipe should become ready')
        const pipeAddPromise = fetch(`http://127.0.0.1:${portPipe}/add`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
            body: JSON.stringify({ id: 'pipe-doc-1', text: 'in-flight write with closed stdout pipe' }),
            signal: AbortSignal.timeout(5000)
        })
        const pipeWaitStart = Date.now() + 5000
        while (Date.now() < pipeWaitStart) {
            if (fs.existsSync(pipeEventLog) && (await fsp.readFile(pipeEventLog, 'utf8')).includes('upsert_start')) break
            await new Promise(r => setTimeout(r, 20))
        }
        // Close parent-side read ends of stdout/stderr right before SIGTERM to trigger EPIPE on naive print()
        pyPipe.stdout.destroy()
        pyPipe.stderr.destroy()
        pyPipe.kill('SIGTERM')
        const pipeAddRes = await pipeAddPromise
        assert.equal(pipeAddRes.status, 200, 'in-flight write must still return HTTP 200 even when stdout/stderr pipes are closed')
        const pipeExitCode = await waitForChildExit(pyPipe, 10000)
        assert.equal(pipeExitCode, 0, `closed-pipe SIGTERM shutdown must still exit 0, got ${pipeExitCode}`)
        const pipeEvents = (await fsp.readFile(pipeEventLog, 'utf8')).trim().split('\n').filter(Boolean)
        assert.deepEqual(pipeEvents, ['upsert_start', 'upsert_done', 'system_stop'], `expected strict flush order on closed pipe, got ${JSON.stringify(pipeEvents)}`)
    } finally {
        if (pyPipe.exitCode === null) pyPipe.kill('SIGKILL')
    }

    // 10. Resumable checkpointing: pause/resume, rebuild protection guard, empty-collection guard & startup auto-resume
    {
        const origInit2 = vectorDB.init.bind(vectorDB)
        const origWait2 = vectorDB.waitForReady.bind(vectorDB)
        const origAdd2 = vectorDB.addDocuments.bind(vectorDB)
        const origStats2 = vectorDB.stats.bind(vectorDB)
        const origReset2 = vectorDB.reset.bind(vectorDB)
        const origBackfill2 = vectorMemory.backfillRecent.bind(vectorMemory)

        // Build 30 group log rows (3 batches of 10) + 2 history rows with large ID gap
        const historyRows = [
            { id: 500001, user_id: 'u1', role: 'user', parts: [{ text: '历史对话一' }], created_at: '2026-12-11 01:00:00', meta: {} },
            { id: 1006938, user_id: 'u1', role: 'assistant', parts: [{ text: '历史对话二' }], created_at: '2026-12-11 01:01:00', meta: {} }
        ]
        const groupRows = Array.from({ length: 30 }, (_, idx) => ({
            id: idx + 1,
            group_id: 'g1',
            user_id: 'u1',
            nickname: 'yui',
            normalizedText: `群聊测试消息内容记录 ${idx + 1}`,
            created_at: '2026-12-11 02:00:00'
        }))
        const fetchedGroupLastIds = []
        const writtenDocIds = new Set()
        let resetCalls = 0
        let backfillCalls = 0
        let pauseOnGroupBatch = 0
        let groupBatchCounter = 0

        const resumeDb = {
            async getVectorSourceCounts() {
                return {
                    user_histories: { count: historyRows.length, maxId: 1006938 },
                    group_message_logs: { count: groupRows.length, maxId: groupRows.length },
                    memory_checkpoints: { count: 0, maxId: 0 },
                    summary_cache: { count: 0, maxId: 0 },
                    user_profiles: { count: 0, maxId: 0 }
                }
            },
            async getVectorHistoryRowsAfter(lastId, limit) {
                return historyRows.filter(r => r.id > lastId).slice(0, limit)
            },
            async getVectorGroupMessageRowsAfter(lastId, limit) {
                fetchedGroupLastIds.push(lastId)
                return groupRows.filter(r => r.id > lastId).slice(0, limit)
            },
            async getVectorCheckpointRowsAfter() { return [] },
            async getVectorSummaryRowsAfter() { return [] },
            async getVectorProfileRows() { return [] }
        }

        try {
            if (fs.existsSync(VECTOR_STATE_FILE)) await fsp.unlink(VECTOR_STATE_FILE)
            vectorDB.init = async () => { vectorDB.isReady = true; return true }
            vectorDB.waitForReady = async () => true
            vectorDB.reset = async () => { resetCalls++; writtenDocIds.clear(); return true }
            vectorDB.stats = async () => ({ enabled: true, ready: true, cached: false, busy: false, count: writtenDocIds.size })
            vectorDB.addDocuments = async (docs) => {
                for (const d of docs) writtenDocIds.add(d.id)
                if (docs.some(d => d.metadata?.source === 'group_message')) {
                    groupBatchCounter++
                    if (pauseOnGroupBatch > 0 && groupBatchCounter === pauseOnGroupBatch) {
                        const pauseRes = pauseVectorMemoryMigration({ reason: 'manual_pause', byUser: true })
                        assert.equal(pauseRes.ok, true)
                    }
                }
                return true
            }
            vectorMemory.backfillRecent = async () => { backfillCalls++ }

            // 10A. Pause after batch 1 of group_message_logs (rows 1..10)
            pauseOnGroupBatch = 1
            const pausedRes = await migrateVectorMemoryFromSQLite(resumeDb, { rebuild: false, batchSize: 10, attachShutdownSignals: false })
            assert.equal(pausedRes.ok, true)
            assert.equal(pausedRes.paused, true)
            assert.equal(pausedRes.pausedByUser, true)
            assert.equal(pausedRes.state.completedAt, '')
            assert.equal(pausedRes.state.lastIds.user_histories, 1006938)
            assert.equal(pausedRes.state.lastIds.group_message_logs, 10)
            // Ensure no leftover .tmp files from atomic write
            const leftoverTmp = (await fsp.readdir(path.dirname(VECTOR_STATE_FILE))).filter(f => f.startsWith('vector_index_state.json.') && f.endsWith('.tmp'))
            assert.deepEqual(leftoverTmp, [], 'atomic write must not leave stray .tmp files')

            // 10B. Status & progress summary (handles large ID gap accurately)
            const statusPaused = await getVectorMemoryStatus(resumeDb)
            assert.equal(statusPaused.resumable, true)
            assert.equal(statusPaused.protectedCheckpoint, true)
            assert.equal(statusPaused.pausedByUser, true)
            assert.equal(statusPaused.progress.sources.user_histories.percent, 100)
            assert.equal(statusPaused.progress.sources.group_message_logs.effectiveRows, 10)
            assert.equal(statusPaused.progress.indexedRows, 12)
            assert.equal(statusPaused.progress.totalRows, 32)
            assert.equal(summarizeVectorProgress(statusPaused.state, await resumeDb.getVectorSourceCounts()).percent, 37.5)

            // 10C. #ai向量重建 protection guard blocks accidental reset, while forceRebuild clears & rebuilds
            const guardedRebuild = await migrateVectorMemoryFromSQLite(resumeDb, { rebuild: true, protectCheckpoint: true, batchSize: 10, attachShutdownSignals: false })
            assert.equal(guardedRebuild.ok, false)
            assert.equal(guardedRebuild.blockedByCheckpoint, true)
            assert.equal(resetCalls, 0, 'protected rebuild must not clear Chroma collection')

            // 10D. Manually paused checkpoint must NOT auto-resume on init()
            await vectorMemory.init({ db: resumeDb, autoResumeDelayMs: 15, backfillDelayMs: 15 })
            await new Promise(r => setTimeout(r, 60))
            assert.equal(JSON.parse(await fsp.readFile(VECTOR_STATE_FILE, 'utf8')).lastIds.group_message_logs, 10, 'manually paused checkpoint must stay paused across init()')

            // 10E. Resume from checkpoint only fetches remaining batches (lastId=10, 20, 30) and finishes
            pauseOnGroupBatch = 0
            fetchedGroupLastIds.length = 0
            const resumedRes = await migrateVectorMemoryFromSQLite(resumeDb, { rebuild: false, batchSize: 10, attachShutdownSignals: false })
            assert.equal(resumedRes.ok, true)
            assert.equal(resumedRes.paused, false)
            assert.equal(resumedRes.resumedFromCheckpoint, true)
            assert.deepEqual(fetchedGroupLastIds, [10, 20, 30], `resume must start strictly after lastId=10, got ${JSON.stringify(fetchedGroupLastIds)}`)
            assert.ok(resumedRes.state.completedAt, 'completedAt must be set once resumed migration finishes')
            assert.equal(writtenDocIds.size, 32)

            // 10F. Empty-collection consistency guard: if state claims docs exist but Chroma reports count=0, reset cursor to 0
            const staleState = {
                ...resumedRes.state,
                completedAt: '',
                paused: false,
                pausedByUser: false,
                lastIds: { ...resumedRes.state.lastIds, user_histories: 1006938, group_message_logs: 20 },
                indexedRows: { ...resumedRes.state.indexedRows, user_histories: 2, group_message_logs: 20 },
                indexedDocs: { ...resumedRes.state.indexedDocs, user_histories: 2, group_message_logs: 20 }
            }
            await fsp.writeFile(VECTOR_STATE_FILE, JSON.stringify(staleState, null, 2), 'utf8')
            writtenDocIds.clear() // Chroma is now empty!
            fetchedGroupLastIds.length = 0
            const repairedRes = await migrateVectorMemoryFromSQLite(resumeDb, { rebuild: false, batchSize: 10, attachShutdownSignals: false })
            assert.equal(repairedRes.ok, true)
            assert.equal(repairedRes.resetFromEmptyCollection, true)
            assert.deepEqual(fetchedGroupLastIds, [0, 10, 20, 30], 'empty collection guard must rewind cursor to 0')
            assert.equal(writtenDocIds.size, 32)

            // 10G. Startup auto-resume when interrupted without pausedByUser (and skips backfillRecent)
            const interruptedState = {
                ...repairedRes.state,
                completedAt: '',
                paused: true,
                pausedByUser: false,
                pausedReason: 'SIGTERM',
                lastIds: { ...repairedRes.state.lastIds, user_histories: 1006938, group_message_logs: 20 },
                indexedRows: { ...repairedRes.state.indexedRows, user_histories: 2, group_message_logs: 20 },
                indexedDocs: { ...repairedRes.state.indexedDocs, user_histories: 2, group_message_logs: 20 }
            }
            await fsp.writeFile(VECTOR_STATE_FILE, JSON.stringify(interruptedState, null, 2), 'utf8')
            backfillCalls = 0
            fetchedGroupLastIds.length = 0
            await vectorMemory.init({ db: resumeDb, autoResumeDelayMs: 20, backfillDelayMs: 20 })
            const deadline = Date.now() + 3000
            while (Date.now() < deadline) {
                const st = JSON.parse(await fsp.readFile(VECTOR_STATE_FILE, 'utf8'))
                if (st.completedAt) break
                await new Promise(r => setTimeout(r, 25))
            }
            const autoDoneState = JSON.parse(await fsp.readFile(VECTOR_STATE_FILE, 'utf8'))
            assert.ok(autoDoneState.completedAt, 'init() must auto-resume non-user-paused incomplete checkpoint')
            assert.deepEqual(fetchedGroupLastIds, [20, 30], `auto-resume must continue from lastId=20, got ${JSON.stringify(fetchedGroupLastIds)}`)
            assert.equal(backfillCalls, 0, 'auto-resume must skip competing backfillRecent')

            // 10H. Force rebuild bypasses checkpoint guard and resets collection
            await fsp.writeFile(VECTOR_STATE_FILE, JSON.stringify(interruptedState, null, 2), 'utf8')
            const forcedRes = await migrateVectorMemoryFromSQLite(resumeDb, { rebuild: true, protectCheckpoint: true, forceRebuild: true, batchSize: 10, attachShutdownSignals: false })
            assert.equal(forcedRes.ok, true)
            assert.equal(resetCalls, 1)
            assert.ok(forcedRes.state.completedAt)
        } finally {
            vectorDB.init = origInit2
            vectorDB.waitForReady = origWait2
            vectorDB.addDocuments = origAdd2
            vectorDB.stats = origStats2
            vectorDB.reset = origReset2
            vectorDB.isReady = false
            vectorMemory.backfillRecent = origBackfill2
        }
    }

    console.log('vector_db_eval: passed (transient retry, backoff, ALS log isolation, quarantine & retention, rebuild deadlock fix, sensitive path guard, python HNSW auto-recovery, graceful SIGTERM flush, closed-pipe safety, exclusive storage lock & resumable checkpoints)')
} finally {
    globalThis.fetch = originalFetch
    Config.enable_vector_memory = originalEnabled
    client.shutdown()
    if (hadOrigStateFile && origStateContent !== null) {
        await fsp.writeFile(VECTOR_STATE_FILE, origStateContent, 'utf8')
    } else {
        await fsp.rm(VECTOR_STATE_FILE, { force: true }).catch(() => {})
    }
    await fsp.rm(tempRoot, { recursive: true, force: true }).catch(() => {})
}
