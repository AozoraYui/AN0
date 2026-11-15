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
    assert.equal(isQQOfficialIdentityControlMessage('#ai官方申请绑定956753394'), true)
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

    const makeOfficialEvent = (userId, msg, extra = {}) => ({
        bot: officialBot, user_id: userId, message_type: 'private', isPrivate: true, msg,
        async reply(text) { this.replyText = text }, ...extra
    })
    const application = makeOfficialEvent(otherOpenId, '#ai官方申请绑定135792468')
    assert.equal(await handleQQOfficialIdentityCommand(application, { store }), true)
    assert.match(application.replyText, /绑定申请已提交/)
    assert.match(application.replyText, /无法验证你填写的 QQ 号/)
    assert.equal(application._aiPluginSensitiveIdentityMessage, true)
    const requestId = application.replyText.match(/编号：([a-f0-9]{12})/)?.[1]
    assert.ok(requestId)
    assert.equal(await store.getQQForOfficialOpenId('official-bot-001', otherOpenId), '')

    const repeatedApplication = makeOfficialEvent(otherOpenId, '#ai官方申请绑定 135792468')
    await handleQQOfficialIdentityCommand(repeatedApplication, { store })
    assert.match(repeatedApplication.replyText, /已在审核中/)
    assert.equal(repeatedApplication.replyText.match(/编号：([a-f0-9]{12})/)?.[1], requestId)

    const conflictingRequest = await store.createQQOfficialIdentityRequest('official-bot-001', otherOpenId, '246813579')
        .then(() => null, error => error)
    assert.equal(conflictingRequest?.code, 'identity_request_pending')
    const claimedQqDifferentOpenId = 'F12B3C4D00112233445566778899AABB'
    const qqAlreadyPending = await store.createQQOfficialIdentityRequest('official-bot-001', claimedQqDifferentOpenId, '135792468')
        .then(() => null, error => error)
    assert.equal(qqAlreadyPending?.code, 'identity_request_pending')

    const deniedReview = makeOfficialEvent('123456789', '#ai官方绑定申请列表', { isMaster: false })
    await handleQQOfficialIdentityCommand(deniedReview, { store })
    assert.match(deniedReview.replyText, /只有 Yunzai 主人/)
    assert.equal(deniedReview._aiPluginSensitiveIdentityMessage, true)

    const officialMasterReview = makeOfficialEvent('A12B3C4D00112233445566778899AABB', '#ai官方绑定申请列表', { isMaster: true })
    await handleQQOfficialIdentityCommand(officialMasterReview, { store })
    assert.match(officialMasterReview.replyText, /待审核申请/)
    assert.match(officialMasterReview.replyText, new RegExp(requestId))

    for (let i = 0; i < 9; i++) {
        await store.createQQOfficialIdentityRequest('official-bot-001', `9${String(i + 1).padStart(31, '0')}`, String(770000000 + i))
    }
    const secondPendingOpenId = '912B3C4D00112233445566778899AABB'
    const secondPending = await store.createQQOfficialIdentityRequest('official-bot-001', secondPendingOpenId, '998877665')
    const firstPage = await store.listPendingQQOfficialIdentityRequests(10, 0)
    const secondPage = await store.listPendingQQOfficialIdentityRequests(10, 10)
    assert.equal(firstPage.requests[0].request_id, requestId)
    assert.equal(firstPage.requests.length, 10)
    assert.equal(firstPage.hasMore, true)
    assert.equal(secondPage.requests[0].request_id, secondPending.requestId)
    assert.equal(secondPage.hasMore, false)

    const owner = {
        user_id: '123456789', message_type: 'private', isPrivate: true, isMaster: true,
        msg: '#ai官方绑定申请列表', async reply(text) { this.replyText = text }
    }
    await handleQQOfficialIdentityCommand(owner, { store })
    assert.match(owner.replyText, new RegExp(requestId))
    assert.match(owner.replyText, /135792468/)
    assert.match(owner.replyText, /非平台验证/)
    assert.doesNotMatch(owner.replyText, new RegExp(otherOpenId))
    const ownerSecondPage = { ...owner, msg: '#ai官方绑定申请列表 2', replyText: '' }
    await handleQQOfficialIdentityCommand(ownerSecondPage, { store })
    assert.match(ownerSecondPage.replyText, new RegExp(secondPending.requestId))

    const wrongQqApproval = { ...owner, msg: `#ai官方批准绑定 ${requestId} 135792469`, replyText: '' }
    await handleQQOfficialIdentityCommand(wrongQqApproval, { store })
    assert.match(wrongQqApproval.replyText, /与确认的 QQ 号不一致/)
    assert.equal(await store.getQQForOfficialOpenId('official-bot-001', otherOpenId), '')

    const approveRequest = { ...owner, msg: `#ai官方批准绑定 ${requestId} 135792468`, replyText: '' }
    await handleQQOfficialIdentityCommand(approveRequest, { store })
    assert.match(approveRequest.replyText, /已批准申请/)
    assert.match(approveRequest.replyText, /不会获得 Yunzai 主人/)
    assert.equal(await store.getQQForOfficialOpenId('official-bot-001', otherOpenId), '135792468')
    const approvedAudit = await store._get('SELECT request_id FROM qq_official_identity_requests WHERE request_id = ?', [requestId])
    assert.equal(approvedAudit, null, 'approved request PII is deleted after creating the link')
    assert.equal(await resolveMemoryUserId(makeOfficialEvent(otherOpenId, 'hello'), { store }), '135792468')
    const duplicateApproval = { ...approveRequest, replyText: '' }
    await handleQQOfficialIdentityCommand(duplicateApproval, { store })
    assert.match(duplicateApproval.replyText, /申请不存在、已过期或已处理/)

    const rejectedOpenId = 'C12B3C4D00112233445566778899AABB'
    const rejectRequest = await store.createQQOfficialIdentityRequest('official-bot-001', rejectedOpenId, '112233445')
    const rejectCommand = { ...owner, msg: `#ai官方拒绝绑定 ${rejectRequest.requestId}`, replyText: '' }
    await handleQQOfficialIdentityCommand(rejectCommand, { store })
    assert.match(rejectCommand.replyText, /已拒绝/)
    assert.equal(await store.getQQForOfficialOpenId('official-bot-001', rejectedOpenId), '')
    const rejectedAudit = await store._get('SELECT request_id FROM qq_official_identity_requests WHERE request_id = ?', [rejectRequest.requestId])
    assert.equal(rejectedAudit, null, 'rejected request PII is deleted')
    await assert.rejects(store.approveQQOfficialIdentityRequest(rejectRequest.requestId, '112233445', owner.user_id), error => error.code === 'request_not_pending')

    const expiringRequestOpenId = 'E12B3C4D00112233445566778899AABB'
    const expiringRequest = await store.createQQOfficialIdentityRequest('official-bot-001', expiringRequestOpenId, '556677889')
    now = expiringRequest.expiresAt
    assert.deepEqual(await store.approveQQOfficialIdentityRequest(expiringRequest.requestId, '556677889'), { expired: true })
    assert.equal(await store.getQQForOfficialOpenId('official-bot-001', expiringRequestOpenId), '')
    const expiredAudit = await store._get('SELECT request_id FROM qq_official_identity_requests WHERE request_id = ?', [expiringRequest.requestId])
    assert.equal(expiredAudit, null, 'expired request PII is deleted')
    const afterExpiry = await store.createQQOfficialIdentityRequest('official-bot-001', expiringRequestOpenId, '556677889')
    assert.notEqual(afterExpiry.requestId, expiringRequest.requestId)

    const nonOfficialApplication = {
        bot: oneBot, user_id: '123456789', message_type: 'private', isPrivate: true,
        msg: '#ai官方申请绑定 135792468', async reply(text) { this.replyText = text }
    }
    await handleQQOfficialIdentityCommand(nonOfficialApplication, { store })
    assert.match(nonOfficialApplication.replyText, /请在 QQ 官方机器人私聊/)

    const groupApplication = {
        bot: officialBot, user_id: otherOpenId, group_id: 'C12B3C4D00112233445566778899AABB',
        message_type: 'group', msg: '#ai官方申请绑定 135792468',
        async reply(text) { this.replyText = text }
    }
    await handleQQOfficialIdentityCommand(groupApplication, { store })
    assert.match(groupApplication.replyText, /私聊/)

    const officialGroup = {
        bot: officialBot, user_id: otherOpenId, group_id: 'C12B3C4D00112233445566778899AABB',
        message_type: 'group', msg: `#ai官方绑定 ${'x'.repeat(32)}`,
        async reply(text) { this.replyText = text }
    }
    assert.equal(await handleQQOfficialIdentityCommand(officialGroup, { store }), true)
    assert.match(officialGroup.replyText, /私聊/)

    console.log('qq_official_identity_eval: passed (private pairing, official application and owner approval, expiry, identity resolution, unbind, sensitive-command detection)')
} finally {
    await store.close()
    await fs.rm(dir, { recursive: true, force: true })
}
