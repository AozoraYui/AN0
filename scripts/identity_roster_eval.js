import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { MobileAccountStore } from '../utils/mobile_account_store.js'
import { buildEventIdentityContext, buildMobileIdentityContext } from '../utils/identity_roster.js'

const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'ai-identity-roster-'))
const store = new MobileAccountStore({ dbPath: path.join(dir, 'account.db') })
const password = 'identity-roster-test-password'
const openId = 'A12B3C4D00112233445566778899AABB'
const officialBot = { adapter: { id: 'QQBot' }, sdk: {}, uin: 'official-bot-001' }
try {
    await store.waitForReady()
    const mobile = await store.register('rosteruser', password)
    const pairing = await store.createPairingToken('956753394')
    const linkedMobile = await store.bindQq(mobile.sessionId, pairing.token, '956753394', mobile.tokenVersion)
    const officialToken = await store.createQQOfficialIdentityToken('956753394')
    await store.bindQQOfficialOpenId('official-bot-001', openId, officialToken.token)

    const expectedMap = {
        canonical_user_id: 'qq:956753394',
        verified_identities: [
            { platform: 'qq', user_id: '956753394' },
            { platform: 'qq_official_bot', bot_id: 'official-bot-001', open_id: openId },
            { platform: 'mobile_client', account_id: mobile.account.id }
        ]
    }
    assert.deepEqual(await store.getVerifiedIdentityMapForQQ('956753394'), expectedMap)
    assert.deepEqual(await store.getVerifiedIdentityMapForMobileAccount(mobile.account.id), expectedMap)

    const officialEvent = {
        bot: officialBot,
        user_id: openId,
        self_id: 'official-bot-001',
        message_type: 'private',
        isPrivate: true
    }
    const officialContext = await buildEventIdentityContext(officialEvent, { store })
    assert.match(officialContext, /服务端身份映射/)
    assert.match(officialContext, /"platform":"qq_official_bot","open_id":"A12B3C4D00112233445566778899AABB","bot_id":"official-bot-001"/)
    assert.match(officialContext, /"platform":"qq","user_id":"956753394"/)
    assert.match(officialContext, /"platform":"mobile_client","account_id":"[0-9a-f-]{36}"/)
    assert.match(officialContext, /"verified_same_person":true/)
    assert.doesNotMatch(officialContext, /password|token_hash|pairing_code/i)

    const wrongBotContext = await buildEventIdentityContext({
        ...officialEvent,
        bot: { ...officialBot, uin: 'different-official-bot' },
        self_id: 'different-official-bot'
    }, { store })
    assert.match(wrongBotContext, /"verified_same_person":false/)
    assert.doesNotMatch(wrongBotContext, /956753394/)

    const qqEvent = {
        bot: { adapter: { id: 'OneBot' } },
        user_id: '956753394',
        message_type: 'private',
        isPrivate: true
    }
    const qqContext = await buildEventIdentityContext(qqEvent, { store })
    assert.match(qqContext, /"current_session":\{"platform":"qq","platform_user_id":"956753394"\}/)
    assert.match(qqContext, /"verified_same_person":true/)

    const mobileContext = await buildMobileIdentityContext(mobile.account, { store })
    assert.match(mobileContext, /"platform":"mobile_client","platform_user_id":"[0-9a-f-]{36}"/)
    assert.match(mobileContext, /"canonical_user_id":"qq:956753394"/)
    assert.match(mobileContext, /"platform":"qq","user_id":"956753394"/)
    assert.match(mobileContext, /"verified_same_person":true/)

    const groupContext = await buildEventIdentityContext({ ...qqEvent, group_id: '12345' }, { store })
    assert.equal(groupContext, '', 'cross-platform identity rosters are not injected into group chats')
    const ambiguousGroupContext = await buildEventIdentityContext({ ...qqEvent, group_id: undefined, message_type: 'group', isPrivate: false }, { store })
    assert.equal(ambiguousGroupContext, '', 'group events stay isolated even if the adapter omits group_id')

    const unlinkedOfficial = await buildEventIdentityContext({
        ...officialEvent,
        user_id: 'B12B3C4D00112233445566778899AABB'
    }, { store })
    assert.match(unlinkedOfficial, /"verified_same_person":false/)
    assert.doesNotMatch(unlinkedOfficial, /956753394/)
    assert.doesNotMatch(unlinkedOfficial, new RegExp(mobile.account.id))

    const standalone = await store.register('standalone', password)
    const standaloneContext = await buildMobileIdentityContext(standalone.account, { store })
    assert.match(standaloneContext, new RegExp(`"canonical_user_id":"mobile_${standalone.account.id}"`))
    assert.match(standaloneContext, /"verified_same_person":false/)
    assert.doesNotMatch(standaloneContext, /956753394|A12B3C4D/)

    console.log('identity_roster_eval: passed (verified QQ, official bot and mobile aliases; private-scope isolation; unlinked account isolation)')
} finally {
    await store.close()
    await fs.rm(dir, { recursive: true, force: true })
}
