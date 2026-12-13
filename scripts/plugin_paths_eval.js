import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import sqlite3 from 'sqlite3'
import {
    PLUGIN_ROOT,
    PLUGIN_DIR_NAME,
    PLUGIN_RELATIVE_PATH,
    PLUGIN_APPS_DIR,
    PLUGIN_DATABASE_DIR,
    PLUGIN_MOBILE_ACCOUNT_DB_FILE,
    PLUGIN_CHARACTERS_DIR
} from '../utils/plugin_paths.js'
import { DB_FILE, migrateLegacyDatabase } from '../utils/database.js'
import { MOBILE_ACCOUNT_DB_FILE } from '../utils/mobile_account_store.js'
import { getRuntimeRootHints, inferExpectedDirectory } from '../utils/shell_safety.js'
import { parsePluginUpdateRequest } from '../utils/tool_intent.js'
import { resolvePathInput } from '../utils/file_access.js'

// 1. Dynamic plugin root paths must derive from actual PLUGIN_ROOT (no hardcoded plugins/AI-Plugin assumption)
assert.equal(fs.existsSync(path.join(PLUGIN_ROOT, 'index.js')), true)
assert.equal(PLUGIN_APPS_DIR, path.join(PLUGIN_ROOT, 'apps'))
assert.equal(PLUGIN_CHARACTERS_DIR, path.join(PLUGIN_ROOT, 'data', 'characters'))
assert.equal(DB_FILE, path.join(PLUGIN_DATABASE_DIR, 'an0.db'))
assert.equal(MOBILE_ACCOUNT_DB_FILE, PLUGIN_MOBILE_ACCOUNT_DB_FILE)
assert.equal(MOBILE_ACCOUNT_DB_FILE, path.join(PLUGIN_ROOT, 'data', 'mobile_client_db', 'account.db'))

// 2. Database legacy migration: ai_plugin.db (+wal/shm) -> an0.db without data loss, and never overwrites existing an0.db
const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'an0-paths-eval-'))
try {
    const dbDir = path.join(tmpRoot, 'database')
    fs.mkdirSync(dbDir, { recursive: true })
    const legacyDb = path.join(dbDir, 'ai_plugin.db')
    const targetDb = path.join(dbDir, 'an0.db')

    await new Promise((resolve, reject) => {
        const conn = new sqlite3.Database(legacyDb)
        conn.serialize(() => {
            conn.run('CREATE TABLE t (k TEXT PRIMARY KEY, v TEXT)')
            conn.run("INSERT INTO t VALUES ('hello', 'an0-migrated')")
            conn.close(err => err ? reject(err) : resolve())
        })
    })
    fs.writeFileSync(legacyDb + '-wal', 'wal-marker')
    fs.writeFileSync(legacyDb + '-shm', 'shm-marker')

    const res = migrateLegacyDatabase(targetDb, [dbDir])
    assert.equal(res.migrated, true)
    assert.equal(fs.existsSync(targetDb), true)
    assert.equal(fs.existsSync(legacyDb), false)
    assert.equal(fs.readFileSync(targetDb + '-wal', 'utf8'), 'wal-marker')
    assert.equal(fs.readFileSync(targetDb + '-shm', 'utf8'), 'shm-marker')

    // Clean dummy wal/shm markers before opening SQLite to verify intact content
    fs.unlinkSync(targetDb + '-wal')
    fs.unlinkSync(targetDb + '-shm')
    const val = await new Promise((resolve, reject) => {
        const conn = new sqlite3.Database(targetDb)
        conn.get("SELECT v FROM t WHERE k = 'hello'", (err, row) => {
            conn.close()
            if (err) reject(err)
            else resolve(row?.v)
        })
    })
    assert.equal(val, 'an0-migrated')

    // If an0.db already exists, migrateLegacyDatabase must NOT overwrite it even if an old ai_plugin.db appears
    fs.writeFileSync(legacyDb, 'should-not-overwrite')
    const res2 = migrateLegacyDatabase(targetDb, [dbDir])
    assert.equal(res2.migrated, false)
    assert.equal(fs.existsSync(legacyDb), true)

    // 3. Shell safety root detection works cleanly for plugins/AN0 directory name
    const fakeBotRoot = path.join(tmpRoot, 'Yunzai-AN0')
    const an0Dir = path.join(fakeBotRoot, 'plugins', 'AN0')
    fs.mkdirSync(an0Dir, { recursive: true })
    const hintsFromBot = getRuntimeRootHints(fakeBotRoot)
    assert.equal(hintsFromBot.botRoot, fakeBotRoot)
    assert.equal(hintsFromBot.pluginRoot, an0Dir)

    const hintsFromAn0 = getRuntimeRootHints(an0Dir)
    assert.equal(hintsFromAn0.botRoot, fakeBotRoot)
    assert.equal(hintsFromAn0.pluginRoot, an0Dir)

    const expectedForAn0 = inferExpectedDirectory({ userMessage: '更新一下 AN0 插件', baseDirectory: fakeBotRoot })
    assert.equal(expectedForAn0.expectedDirectory, an0Dir)

    // 4. tool_intent recognizes AN0 as well as AI-Plugin and uses dynamic PLUGIN_RELATIVE_PATH
    const updAn0 = parsePluginUpdateRequest('#c更新一下AN0')
    assert.equal(updAn0?.command, 'git pull')
    assert.equal(updAn0?.cwd, PLUGIN_RELATIVE_PATH)
    const updLegacy = parsePluginUpdateRequest('#c更新一下AI-Plugin')
    assert.equal(updLegacy?.command, 'git pull')
    assert.equal(updLegacy?.cwd, PLUGIN_RELATIVE_PATH)

    // 5. file_access alias resolves AN0 and 当前插件 to actual PLUGIN_ROOT
    assert.equal(path.resolve(resolvePathInput('AN0')), PLUGIN_ROOT)
    assert.equal(path.resolve(resolvePathInput('当前插件')), PLUGIN_ROOT)
} finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true })
}

console.log(`plugin_paths_eval passed (PLUGIN_DIR_NAME=${PLUGIN_DIR_NAME}, DB_FILE=${DB_FILE})`)
