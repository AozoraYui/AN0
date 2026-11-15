import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { MobileAccountStore } from '../utils/mobile_account_store.js'
import {
    handleQQOfficialIdentityCommand,
    isQQOfficialIdentityControlMessage,
    resolveMemoryUserId
} from '../utils/qq_official_identity.js'

const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'ai-qq-official-identity-'))
let now = Date.now()
const store = new MobileAccountStore({ dbPath: path.join(dir, 'account.db'), clock: () => now })
const userOpenId = 'A12B3C4D00112233445566778899AABB'
const otherOpenId = 'B12B3C4D00112233445566778899AABB'
const officialBot = {
    adapter: { id: 'QQBot', name: 'QQBot' }, sdk: {}, uin: 'official-bot-001',
    async reply(text) { this.lastReply = text }
}
const oneBot = { adapter: { id: 'OneBot' }, sendApi() {} }
try {
    await store.waitForReady()

    assert.equal(isQQOfficialIdentityControlMessage('#ai官方绑定码'), true)
    assert.equal(isQQOfficialIdentityControlMessage(`#ai官方绑定 ${'a'.repeat(32)}`), true)
    assert.equal(isQQOfficialIdentityControlMessage('#ai普通聊天内容'), false)

    const issuer = {
        bot: oneBot, user_id: '123456789', message_type: 'private', isPrivate: true,
        msg: '#ai官方绑定码', async reply(text) { this.replyText = text }
    }
    assert.equal(await handleQQOfficialIdentityCommand(issuer, { store }), true)
    const token = issuer.replyText.match(/#ai官方绑定\s+([A-Za-z0-9_-]{32})/)?.[1]
    assert.ok(token, 'QQ-side pairing code is delivered to its private session')
    assert.equal(issuer._aiPluginSensitiveIdentityMessage, true)
    assert.equal((await store._all('SELECT token_hash FROM qq_official_identity_tokens'))[0].token_hash.length, 64)
    assert.notEqual((await store._all('SELECT token_hash FROM qq_official_identity_tokens'))[0].token_hash, token)

    const unrelatedIssuer = { ...issuer, bot: { adapter: { id: 'Telegram' } }, user_id: '123456789', replyText: '' }
    assert.equal(await handleQQOfficialIdentityCommand(unrelatedIssuer, { store }), true)
    assert.match(unrelatedIssuer.replyText, /普通 QQ\/OneBot/)
    const officialIssuer = { ...issuer, bot: officialBot, user_id: userOpenId, replyText: '' }
    assert.equal(await handleQQOfficialIdentityCommand(officialIssuer, { store }), true)
    assert.match(officialIssuer.replyText, /普通 QQ\/OneBot/)

    const groupIssuer = { ...issuer, group_id: '12345', msg: '#ai官方绑定码', replyText: '' }
    assert.equal(await handleQQOfficialIdentityCommand(groupIssuer, { store }), true)
    assert.match(groupIssuer.replyText, /私聊/)

    const officialUser = {
        bot: officialBot, user_id: userOpenId, message_type: 'private', isPrivate: true,
        msg: `#ai官方绑定 ${token}`, async reply(text) { this.replyText = text }
    }
    assert.equal(await handleQQOfficialIdentityCommand(officialUser, { store }), true)
    assert.match(officialUser.replyText, /绑定成功/)
    assert.equal(await store.getQQForOfficialOpenId('official-bot-001', userOpenId), '123456789')
    assert.equal(await resolveMemoryUserId(officialUser, { store }), '123456789')
    assert.equal(await resolveMemoryUserId({ user_id: userOpenId, bot: oneBot }, { store }), userOpenId)
    assert.equal(await store.getQQForOfficialOpenId('different-bot-002', userOpenId), '')
    await assert.rejects(store.bindQQOfficialOpenId('official-bot-001', otherOpenId, token), error => error.code === 'invalid_pairing_token')

    const secondToken = await store.createQQOfficialIdentityToken('987654321')
    await assert.rejects(store.bindQQOfficialOpenId('official-bot-001', userOpenId, secondToken.token), error => error.code === 'openid_already_linked')
    assert.deepEqual(await store.bindQQOfficialOpenId('official-bot-001', otherOpenId, secondToken.token), { qqUserId: '987654321' })
    await assert.rejects(store.bindQQOfficialOpenId('official-bot-001', 'C12B3C4D00112233445566778899AABB', secondToken.token), error => error.code === 'invalid_pairing_token')
    const anotherBotToken = await store.createQQOfficialIdentityToken('987654321')
    assert.deepEqual(await store.bindQQOfficialOpenId('different-bot-002', 'C12B3C4D00112233445566778899AABB', anotherBotToken.token), { qqUserId: '987654321' })
    assert.equal(await store.getQQForOfficialOpenId('different-bot-002', 'C12B3C4D00112233445566778899AABB'), '987654321')

    assert.equal(await store.unbindQQOfficialOpenId('official-bot-001', userOpenId), true)
    assert.equal(await store.unbindQQOfficialOpenId('official-bot-001', otherOpenId), true)
    assert.equal(await store.unbindQQOfficialOpenId('different-bot-002', 'C12B3C4D00112233445566778899AABB'), true)
    const adminCleanupToken = await store.createQQOfficialIdentityToken('987654321')
    await store.bindQQOfficialOpenId('official-bot-001', 'D12B3C4D00112233445566778899AABB', adminCleanupToken.token)
    const deniedAdminUnbind = {
        isMaster: false, message_type: 'private', user_id: '123456789', msg: '#ai官方解绑QQ 987654321',
        async reply(text) { this.replyText = text }
    }
    assert.equal(await handleQQOfficialIdentityCommand(deniedAdminUnbind, { store }), true)
    assert.match(deniedAdminUnbind.replyText, /只有 Yunzai 主人/)
    assert.equal(await store.getQQForOfficialOpenId('official-bot-001', 'D12B3C4D00112233445566778899AABB'), '987654321')
    const adminUnbind = { ...deniedAdminUnbind, isMaster: true, replyText: '' }
    await handleQQOfficialIdentityCommand(adminUnbind, { store })
    assert.match(adminUnbind.replyText, /已解除/)
    assert.equal(await store.getQQForOfficialOpenId('official-bot-001', 'D12B3C4D00112233445566778899AABB'), '')
    assert.equal(await store.getQQForOfficialOpenId('official-bot-001', userOpenId), '')
    assert.equal(await resolveMemoryUserId(officialUser, { store }), userOpenId)

    const expiring = await store.createQQOfficialIdentityToken('123456789')
    now += 5 * 60 * 1000
    await assert.rejects(store.bindQQOfficialOpenId('official-bot-001', otherOpenId, expiring.token), error => error.code === 'invalid_pairing_token')

    const officialGroup = {
        bot: officialBot, user_id: otherOpenId, group_id: 'C12B3C4D00112233445566778899AABB',
        message_type: 'group', msg: `#ai官方绑定 ${'x'.repeat(32)}`,
        async reply(text) { this.replyText = text }
    }
    assert.equal(await handleQQOfficialIdentityCommand(officialGroup, { store }), true)
    assert.match(officialGroup.replyText, /私聊/)

    console.log('qq_official_identity_eval: passed (private pairing, one-time expiry, identity resolution, unbind, sensitive-command detection)')
} finally {
    await store.close()
    await fs.rm(dir, { recursive: true, force: true })
}
