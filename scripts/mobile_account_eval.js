import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { MobileAccountStore, mobileMemoryUserId } from '../utils/mobile_account_store.js'
import { handleMobileAccountCommand } from '../utils/mobile_account_admin.js'

const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'ai-mobile-account-'))
let now = Date.now()
const dbPath = path.join(dir, 'mobile_client_db', 'account.db')
let store = new MobileAccountStore({ dbPath, clock: () => now })
const password = '初始密码😀abc123456789'
const errorCode = code => error => error.code === code
try {
    await store.waitForReady()
    const brokenPath = path.join(dir, 'directory-as-database.db')
    await fs.mkdir(brokenPath)
    const broken = new MobileAccountStore({ dbPath: brokenPath })
    await assert.rejects(broken.waitForReady(), /SQLITE_CANTOPEN/)
    await broken.close()
    assert.equal((await fs.stat(dbPath)).mode & 0o777, 0o600)
    await assert.rejects(store.register('x', password), errorCode('invalid_username'))
    await assert.rejects(store.register('alice', 'short'), errorCode('invalid_password'))
    await assert.rejects(store.register("alice' OR 1=1", password), errorCode('invalid_username'))
    const alice = await store.register('Alice', password, 'Android phone')
    const bob = await store.register('bob', 'bob-password-123')
    assert.equal(alice.account.username, 'alice')
    assert.match(mobileMemoryUserId(alice.account), /^mobile_/)
    assert.notEqual(alice.token, bob.token)
    await assert.rejects(store.register('ALICE', password), errorCode('username_taken'))
    await assert.rejects(store.login('alice', 'wrong-password'), errorCode('authentication_failed'))
    await assert.rejects(store.login('nobody', password), errorCode('authentication_failed'))
    await assert.rejects(store.login('alice', { password }), errorCode('authentication_failed'))
    await assert.rejects(store.login('alice', password + 'a'.repeat(129)), errorCode('authentication_failed'))
    const desktop = await store.login('ALICE', password, 'second device')
    assert.equal(desktop.account.id, alice.account.id)
    assert.equal((await store.listSessions(alice.sessionId)).length, 2)
    assert.equal(await store.revokeSession(bob.sessionId, desktop.sessionId), false)
    assert.equal(await store.revokeSession(alice.sessionId, desktop.sessionId), true)
    assert.equal(await store.resumeSession(desktop.token), null)
    const resumed = await store.resumeSession(alice.token, 'phone reconnected')
    assert.equal(resumed.sessionId, alice.sessionId)
    assert.notEqual(resumed.token, alice.token)
    assert.equal(await store.resumeSession(alice.token), null)
    await assert.rejects(store.withSession(alice.sessionId, alice.tokenVersion, '', () => {}), errorCode('session_expired'))
    await assert.rejects(store.listSessions(alice.sessionId, alice.tokenVersion), errorCode('session_expired'))
    await assert.rejects(store.logout(alice.sessionId, alice.tokenVersion), errorCode('session_expired'))

    // Concurrent token exchange must have exactly one winner.
    const rotates = await Promise.all([store.resumeSession(resumed.token), store.resumeSession(resumed.token)])
    assert.equal(rotates.filter(Boolean).length, 1)
    let current = rotates.find(Boolean)
    const oldCode = await store.createPairingToken('123456789')
    const code = await store.createPairingToken('123456789')
    await assert.rejects(store.bindQq(current.sessionId, oldCode.token, '123456789'), errorCode('invalid_pairing_token'))
    await assert.rejects(store.bindQq(current.sessionId, code.token, '987654321'), errorCode('invalid_pairing_token'))
    assert.equal(await store.getAccountForQq('123456789'), null)
    const races = await Promise.allSettled([
        store.bindQq(current.sessionId, code.token, '123456789'),
        store.bindQq(bob.sessionId, code.token, '123456789')
    ])
    assert.equal(races.filter(item => item.status === 'fulfilled').length, 1)
    assert.equal(races[0].value.qqUserId, '123456789')
    assert.equal(mobileMemoryUserId(races[0].value), '123456789')
    await assert.rejects(store.bindQq(bob.sessionId, code.token, '123456789'), errorCode('invalid_pairing_token'))
    await assert.rejects(store.createPairingToken('123456789'), errorCode('qq_already_bound'))
    const expires = await store.createPairingToken('222222222')
    now += 5 * 60 * 1000
    await assert.rejects(store.bindQq(bob.sessionId, expires.token, '222222222'), errorCode('invalid_pairing_token'))
    // A failed operation must roll back and leave the operation queue usable.
    const bobCode = await store.createPairingToken('222222222')
    assert.equal((await store.bindQq(bob.sessionId, bobCode.token, '222222222')).qqUserId, '222222222')
    const row = await store._get('SELECT password_hash, password_salt FROM mobile_accounts WHERE account_id = ?', [alice.account.id])
    assert.equal(row.password_hash.length, 128)
    assert.notEqual(row.password_hash, password)
    const tokens = await store._all('SELECT token_hash FROM mobile_account_sessions UNION ALL SELECT token_hash FROM mobile_qq_pairing_tokens')
    for (const row of tokens) assert.match(row.token_hash, /^[a-f0-9]{64}$/)
    await store.close()
    store = new MobileAccountStore({ dbPath, clock: () => now })
    const restored = await store.resumeSession(current.token)
    assert.equal(restored.account.qqUserId, '123456789')
    current = restored
    const other = await store.login('alice', password, 'other phone')
    const newPassword = 'new-password-😀-123456789'
    await assert.rejects(store.changePassword(current.sessionId, 'wrong-password', newPassword), errorCode('authentication_failed'))
    const changed = await store.changePassword(current.sessionId, password, newPassword)
    assert.equal(await store.resumeSession(other.token), null)
    assert.equal(await store.resumeSession(current.token), null)
    await assert.rejects(store.login('alice', password), errorCode('authentication_failed'))
    assert.equal((await store.login('alice', newPassword)).account.qqUserId, '123456789')
    const resetSessionA = await store.login('alice', newPassword, 'reset phone A')
    const resetSessionB = await store.login('alice', newPassword, 'reset phone B')
    const expiredRecovery = await store.createPasswordResetToken('ALICE')
    const storedRecovery = await store._get('SELECT token_hash FROM mobile_password_reset_tokens WHERE account_id = ?', [alice.account.id])
    assert.equal(storedRecovery.token_hash.length, 64)
    assert.notEqual(storedRecovery.token_hash, expiredRecovery.token)
    await assert.rejects(store.resetPassword('alice', 'x'.repeat(43), 'recovered-password-123'), errorCode('invalid_recovery_code'))
    now += 10 * 60 * 1000
    await assert.rejects(store.resetPassword('alice', expiredRecovery.token, 'recovered-password-123'), errorCode('invalid_recovery_code'))
    const recovery = await store.createPasswordResetToken('alice')
    const recoveredPassword = 'recovered-password-123'
    assert.deepEqual(await store.resetPassword('alice', recovery.token, recoveredPassword), { id: alice.account.id, username: 'alice' })
    await assert.rejects(store.resetPassword('alice', recovery.token, 'another-password-123'), errorCode('invalid_recovery_code'))
    assert.equal(await store.resumeSession(resetSessionA.token), null)
    assert.equal(await store.resumeSession(resetSessionB.token), null)
    await assert.rejects(store.login('alice', newPassword), errorCode('authentication_failed'))
    assert.equal((await store.login('alice', recoveredPassword)).account.id, alice.account.id)
    const leaseSession = await store.login('alice', recoveredPassword, 'lease test')
    // Revocation waits for an already authorized commit, then blocks all later commits.
    let release, entered
    const inside = new Promise(resolve => { entered = resolve })
    const lease = store.withSession(leaseSession.sessionId, leaseSession.tokenVersion, '123456789', async () => {
        entered(); await new Promise(resolve => { release = resolve })
    })
    await inside
    const revoke = store.revokeSession(leaseSession.sessionId, leaseSession.sessionId)
    release(); await lease; await revoke
    await assert.rejects(store.withSession(leaseSession.sessionId, leaseSession.tokenVersion, '123456789', () => {}), errorCode('session_expired'))

    const replies = [], output = []
    const command = msg => ({ isMaster: true, msg, async reply(text) { replies.push(text) } })
    assert.equal(await handleMobileAccountCommand({ ...command('#ai移动端绑定码 333333333'), isMaster: false }, { store, stdout: { write: x => output.push(x) } }), false)
    assert.equal(output.length, 0)
    await handleMobileAccountCommand(command('#ai移动端找回码 alice'), { store, stdout: { write: x => output.push(x) } })
    const recoverySecret = output.at(-1).split('\n').find(line => /^[A-Za-z0-9_-]{43}$/.test(line))
    assert.ok(recoverySecret)
    assert.ok(replies.every(reply => !reply.includes(recoverySecret)))
    assert.match(replies.at(-1), /服务器控制台/)
    await handleMobileAccountCommand(command('#ai移动端绑定码 333333333'), { store, stdout: { write: x => output.push(x) } })
    const secret = output.at(-1).split('\n').find(line => /^[A-Za-z0-9_-]{43}$/.test(line))
    assert.ok(secret)
    assert.ok(replies.every(reply => !reply.includes(secret)))
    await handleMobileAccountCommand(command('#ai移动端绑定状态 123456789'), { store })
    assert.match(replies.at(-1), /alice/)
    const active = await store.login('alice', recoveredPassword)
    const invalidated = []
    await handleMobileAccountCommand(command('#ai移动端解绑 123456789'), { store, server: { invalidateSessions: value => invalidated.push(value) } })
    assert.equal(await store.getAccountForQq('123456789'), null)
    assert.equal(await store.resumeSession(active.token), null)
    assert.equal(invalidated[0].accountId, alice.account.id)
    const bobPrimary = await store.login('bob', 'bob-password-123', 'Old Phone')
    const bobBackup = await store.issueBackupSession(bobPrimary.sessionId, bobPrimary.tokenVersion, 'ANO 配置备份')
    assert.notEqual(bobBackup.sessionId, bobPrimary.sessionId)
    assert.notEqual(bobBackup.token, bobPrimary.token)
    assert.equal(bobBackup.expiresAt - now, 7 * 24 * 60 * 60 * 1000)
    // Primary session rotating multiple times MUST NOT invalidate the independent backup session
    const bobPrimaryRotated = await store.resumeSession(bobPrimary.token, 'Old Phone')
    assert.ok(bobPrimaryRotated && bobPrimaryRotated.token !== bobPrimary.token)
    // Even issuing 12 backup sessions must never evict caller's active session
    for (let i = 0; i < 12; i++) {
        await store.issueBackupSession(bobPrimaryRotated.sessionId, bobPrimaryRotated.tokenVersion, `Backup-${i}`)
    }
    assert.ok(await store.getSession(bobPrimaryRotated.sessionId))
    // Backup session can be resumed cleanly on new device and rotates to single-use
    const freshBackup = await store.issueBackupSession(bobPrimaryRotated.sessionId, bobPrimaryRotated.tokenVersion, 'ANO 配置备份')
    const restoredOnNewPhone = await store.resumeSession(freshBackup.token, 'New Phone')
    assert.ok(restoredOnNewPhone && restoredOnNewPhone.sessionId === freshBackup.sessionId)
    assert.notEqual(restoredOnNewPhone.token, freshBackup.token)
    assert.equal(await store.resumeSession(freshBackup.token, 'Replay Phone'), null)
    // Unused backup session expires after 7 days
    const expiringBackup = await store.issueBackupSession(bobPrimaryRotated.sessionId, bobPrimaryRotated.tokenVersion, 'Expiring Backup')
    now += 8 * 24 * 60 * 60 * 1000
    assert.equal(await store.resumeSession(expiringBackup.token), null)

    const expiredSession = await store.login('bob', 'bob-password-123')
    now += 31 * 24 * 60 * 60 * 1000
    assert.equal(await store.resumeSession(expiredSession.token), null)
    await store.close()
    await store.close()
    console.log('mobile_account_eval: passed (credentials, rotation, pairing races, leases, restart, admin secret boundary)')
} finally {
    await store.close()
    await fs.rm(dir, { recursive: true, force: true })
}
