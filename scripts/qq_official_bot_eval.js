import assert from 'node:assert/strict'
import {
    findCachedBotAvatar,
    getAdapterId,
    getEventPlatformName,
    getEventPlatformSource,
    isQQOfficialBot,
    isSupportedPlatformId,
    pickEventGroup,
    pickGroupMember
} from '../utils/platform_compat.js'
import { fetchLiveGroups, executeGroupSend } from '../tools/group_send.js'
import { getAvatarUrl, setMsgEmojiLike } from '../utils/common.js'
import { groupMuteTool, resolveGroupOperatorRole } from '../tools/group_admin.js'

const userOpenId = 'A12B3C4D00112233445566778899AABB'
const groupOpenId = 'B12B3C4D00112233445566778899AABB'
const adminOpenId = 'C12B3C4D00112233445566778899AABB'

assert.equal(isSupportedPlatformId('123456789'), true)
assert.equal(getAdapterId({ bot: { adapter: { id: 'OneBot' } } }, '123456789'), 123456789)
assert.equal(getAdapterId({ bot: { adapter: { id: 'QQBot' }, sdk: {} } }, '123456789'), '123456789')
assert.equal(isSupportedPlatformId(userOpenId), true)
assert.equal(isSupportedPlatformId(`102000000:${userOpenId}`), true)
assert.equal(isSupportedPlatformId(`qg_${userOpenId}`), true)
assert.equal(isSupportedPlatformId('openid with spaces'), false)

const memberMap = new Map([[userOpenId, { user_id: userOpenId, avatar: 'https://cdn.example/avatar.png' }]])
const group = {
    async getBotState() { return { member_role: 'admin', mute_left: 0 } },
    pickMember(id) {
        assert.equal(id, userOpenId)
        return { info: { user_id: id, role: 'member' } }
    },
    async getMemberMap() { return memberMap },
    async muteMember(id, seconds) {
        this.muteCall = { id, seconds }
    },
    async sendMsg(text) { this.sent = text }
}
const bot = {
    adapter: { id: 'QQBot', name: 'QQBot', rawId: id => id, makeId: (_botId, id) => id },
    sdk: {},
    uin: '1234567890',
    fl: new Map(),
    gl: new Map([[groupOpenId, { group_id: groupOpenId, group_name: '测试群' }]]),
    gml: new Map([[groupOpenId, memberMap]]),
    pickGroup(id) {
        assert.equal(id, groupOpenId)
        return group
    },
}
const event = {
    bot,
    self_id: bot.uin,
    group_id: groupOpenId,
    user_id: adminOpenId,
    isGroup: true,
    isMaster: true,
    sender: { user_id: adminOpenId, member_role: 'owner' }
}

assert.equal(isQQOfficialBot(event), true)
assert.equal(getEventPlatformSource(event), 'qq_official_bot')
assert.equal(getEventPlatformName(event), 'QQ官方Bot')
assert.equal(getEventPlatformSource({ bot: { adapter: { id: 'OneBot' } } }), 'qq')
assert.equal(getEventPlatformName({ bot: { adapter: { id: 'OneBot' } } }), 'QQ')
assert.equal(isQQOfficialBot({ bot: { adapter: { id: 'Other' }, sdk: {} } }), false)
assert.equal(pickEventGroup(event), group)
assert.equal(pickGroupMember(group, event, userOpenId).info.user_id, userOpenId)
assert.equal(findCachedBotAvatar(userOpenId, { uin: ['1234567890'], '1234567890': bot }), 'https://cdn.example/avatar.png')
globalThis.Bot = { uin: ['1234567890'], '1234567890': bot }
assert.equal(await getAvatarUrl(userOpenId), 'https://cdn.example/avatar.png')
assert.equal(await getAvatarUrl('123456789'), 'https://q1.qlogo.cn/g?b=qq&nk=123456789&s=640')
let emojiCalls = 0
await setMsgEmojiLike({ ...event, message_id: 'msg-1', bot: { ...bot, async sendApi() { emojiCalls++ } } }, 10)
assert.equal(emojiCalls, 0)

globalThis.AIPluginClient = { enableGroupSend: true, enableGroupAdmin: true }
const cachedGroups = await fetchLiveGroups(bot)
assert.equal(cachedGroups.groups.length, 1)
assert.equal(cachedGroups.groups[0].groupId, groupOpenId)
assert.match(cachedGroups.error, /未必完整/)

const sent = await executeGroupSend({
    groups: [{ groupId: groupOpenId, groupName: '测试群' }],
    message: 'OpenID 群聊发送测试'
}, event)
assert.equal(sent.ok, true)
assert.equal(group.sent, 'OpenID 群聊发送测试')

assert.equal(await resolveGroupOperatorRole(event), 'master')
assert.equal(await resolveGroupOperatorRole({ ...event, isMaster: false, sender: { member_role: 'admin' } }), 'admin')
globalThis.AIPluginClient = { enableGroupAdmin: true }
globalThis.cfg = { masterQQ: [] }
const muteResult = await groupMuteTool.execute({ user_id: userOpenId, time: 2, unit: '分钟' }, { event })
assert.equal(muteResult?.ok, true, JSON.stringify(muteResult))
assert.deepEqual(group.muteCall, { id: userOpenId, seconds: 120 })

console.log('QQ official bot eval: 26 passed, 0 failed')
