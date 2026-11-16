import assert from 'node:assert/strict'
import {
    filterCurrentGroupMessageLogs,
    getRecentForwardMessageBundle,
    shouldLoadRecentGroupContextForFollowup,
    shouldReadRecentForwardImagesForFollowup
} from '../utils/group_context_images.js'
import { normalizeReplyQuote } from '../utils/platform_compat.js'

const officialEvent = { group_id: 'group-1', bot: { adapter: { id: 'QQBot' }, sdk: {}, uin: 'bot' } }
const officialPrivateEvent = { bot: { adapter: { id: 'QQBot' }, sdk: {}, uin: 'bot' } }
const oneBotEvent = { bot: { adapter: { id: 'OneBot' }, uin: '123456789' } }

assert.equal(normalizeReplyQuote(officialEvent, true), false, 'official bot must not add generic reply segment')
assert.equal(normalizeReplyQuote(officialEvent, false), false)
assert.equal(normalizeReplyQuote(officialPrivateEvent, true), true, 'QQ official private quote behavior remains unchanged')
assert.equal(normalizeReplyQuote(oneBotEvent, true), true, 'OneBot quote behavior remains unchanged')
assert.equal(normalizeReplyQuote(oneBotEvent, false), false)

assert.equal(shouldLoadRecentGroupContextForFollowup('诺亚怎么看？'), true)
assert.equal(shouldLoadRecentGroupContextForFollowup('你觉得呢？'), true)
assert.equal(shouldLoadRecentGroupContextForFollowup('帮我查一下天气'), false)

const currentGroupLogs = [
    { messageId: 'forward-1:part:1', normalizedText: '[合并转发] 聊天记录' },
    { messageId: 'forward-1:part:2', normalizedText: '后续聊天记录' },
    { messageId: 'follow-up-1', normalizedText: '诺亚怎么看？' },
    { messageId: 'other-message', normalizedText: '别人的消息' }
]
assert.deepEqual(
    filterCurrentGroupMessageLogs(currentGroupLogs, 'forward-1'),
    [currentGroupLogs[2], currentGroupLogs[3]],
    'all chunks of the current long message are excluded from prior context'
)
assert.deepEqual(filterCurrentGroupMessageLogs(currentGroupLogs, ''), currentGroupLogs)

const now = Date.parse('2026-11-17T00:15:12Z')
const forwardPartOne = {
    messageId: 'forward-2:part:1',
    userId: 'user-1',
    isBot: false,
    isCommand: false,
    createdAt: '2026-11-17 00:15:04',
    normalizedText: '【长消息分段 1/2】\n[合并转发]\n前半聊天记录',
    imageMeta: [{ url: 'https://example.test/image.png' }]
}
const forwardPartTwo = {
    ...forwardPartOne,
    messageId: 'forward-2:part:2',
    normalizedText: '【长消息分段 2/2】\n后半聊天记录',
    imageMeta: []
}
const recentBundle = getRecentForwardMessageBundle([forwardPartOne, forwardPartTwo], 'user-1', now)
assert.equal(recentBundle?.imageMeta.length, 1, 'images on an earlier chunk are retained')
assert.match(recentBundle?.normalizedText || '', /前半聊天记录[\s\S]*后半聊天记录/)
assert.deepEqual(recentBundle?.relatedMessageIds, ['forward-2:part:1', 'forward-2:part:2'])
assert.equal(shouldReadRecentForwardImagesForFollowup('诺亚怎么看？', [forwardPartOne, forwardPartTwo], 'user-1', now), true)
assert.equal(shouldReadRecentForwardImagesForFollowup('诺亚怎么看？', [forwardPartOne, forwardPartTwo], 'user-2', now), false, 'another user cannot attach their forward images')
assert.equal(shouldReadRecentForwardImagesForFollowup('诺亚怎么看？', [{ ...forwardPartOne, isBot: true }], 'user-1', now), false)
assert.equal(shouldReadRecentForwardImagesForFollowup('诺亚怎么看？', [{ ...forwardPartOne, normalizedText: '普通聊天' }], 'user-1', now), false)
assert.equal(shouldReadRecentForwardImagesForFollowup('诺亚怎么看？', [{ ...forwardPartOne, imageMeta: [] }], 'user-1', now), false)
assert.equal(shouldReadRecentForwardImagesForFollowup('诺亚怎么看？', [{ ...forwardPartOne, createdAt: '2026-11-17 00:10:00' }], 'user-1', now), false, 'old forwards are not implicitly re-read')
assert.equal(shouldReadRecentForwardImagesForFollowup('帮我查一下天气', [forwardPartOne, forwardPartTwo], 'user-1', now), false, 'ordinary requests do not implicitly read forward images')
assert.equal(shouldReadRecentForwardImagesForFollowup('诺亚怎么看？', [forwardPartOne, { ...forwardPartTwo, userId: 'user-2' }], 'user-1', now), false, 'only the latest group message can be linked')
assert.equal(getRecentForwardMessageBundle([forwardPartOne, { ...forwardPartTwo, isCommand: true }], 'user-1', now), null, 'a new unrelated command breaks implicit continuation')

console.log('forward_context_eval: passed (official quote compatibility, bounded same-user follow-up context, image-read guardrails)')
