import assert from 'node:assert/strict'

globalThis.logger = globalThis.logger || { info() {}, warn() {}, error() {}, debug() {} }
const { Config } = await import('../utils/config.js')
const { buildUserProfilePrompt } = await import('../utils/user_profile.js')

const originalGroupDigest = Config.GROUP_DIGEST_MAX_LOGS
const originalProfileMaxChars = Config.USER_PROFILE_MAX_CHARS
const originalProfileOutputTokens = Config.USER_PROFILE_OUTPUT_MAX_TOKENS
const originalContentSafetyMaxTokens = Config.content_safety_max_tokens
const originalIntentMaxTokens = Config.intent_max_tokens
const originalAgentLoopMaxRounds = Config.AGENT_LOOP_MAX_ROUNDS
const originalAgentMaxToolCalls = Config.AGENT_MAX_TOOL_CALLS

try {
    Config.GROUP_DIGEST_MAX_LOGS = undefined
    assert.equal(Config.GROUP_DIGEST_MAX_LOGS, 2000)

    Config.GROUP_DIGEST_MAX_LOGS = 5000
    assert.equal(Config.GROUP_DIGEST_MAX_LOGS, 5000)

    Config.GROUP_DIGEST_MAX_LOGS = 99
    assert.equal(Config.GROUP_DIGEST_MAX_LOGS, 100)

    Config.GROUP_DIGEST_MAX_LOGS = 10001
    assert.equal(Config.GROUP_DIGEST_MAX_LOGS, 10000)

    Config.GROUP_DIGEST_MAX_LOGS = 2500.9
    assert.equal(Config.GROUP_DIGEST_MAX_LOGS, 2500)

    Config.GROUP_DIGEST_MAX_LOGS = 'invalid'
    assert.equal(Config.GROUP_DIGEST_MAX_LOGS, 2000)

    // USER_PROFILE_MAX_CHARS: default 24000, 0 means unlimited, positive clamped to [2000, 200000]
    Config.USER_PROFILE_MAX_CHARS = undefined
    assert.equal(Config.USER_PROFILE_MAX_CHARS, 24000)
    Config.USER_PROFILE_MAX_CHARS = 0
    assert.equal(Config.USER_PROFILE_MAX_CHARS, 0)
    Config.USER_PROFILE_MAX_CHARS = 500
    assert.equal(Config.USER_PROFILE_MAX_CHARS, 2000)
    Config.USER_PROFILE_MAX_CHARS = 300000
    assert.equal(Config.USER_PROFILE_MAX_CHARS, 200000)
    Config.USER_PROFILE_MAX_CHARS = 32000
    assert.equal(Config.USER_PROFILE_MAX_CHARS, 32000)
    Config.USER_PROFILE_MAX_CHARS = 'bad'
    assert.equal(Config.USER_PROFILE_MAX_CHARS, 24000)

    // USER_PROFILE_OUTPUT_MAX_TOKENS: default 16384, clamped to [1024, 32768]
    Config.USER_PROFILE_OUTPUT_MAX_TOKENS = undefined
    assert.equal(Config.USER_PROFILE_OUTPUT_MAX_TOKENS, 16384)
    Config.USER_PROFILE_OUTPUT_MAX_TOKENS = 512
    assert.equal(Config.USER_PROFILE_OUTPUT_MAX_TOKENS, 1024)
    Config.USER_PROFILE_OUTPUT_MAX_TOKENS = 99999
    assert.equal(Config.USER_PROFILE_OUTPUT_MAX_TOKENS, 32768)
    Config.USER_PROFILE_OUTPUT_MAX_TOKENS = 12288
    assert.equal(Config.USER_PROFILE_OUTPUT_MAX_TOKENS, 12288)

    // buildUserProfilePrompt respects Config.USER_PROFILE_MAX_CHARS (including 0 = unlimited)
    const longOldProfile = '记'.repeat(26000) + 'TAIL_MARKER_26K'
    Config.USER_PROFILE_MAX_CHARS = 24000
    const truncatedPrompt = buildUserProfilePrompt({
        userId: '10001',
        oldProfile: { info: longOldProfile },
        summaryText: '本次新增一条稳定偏好',
        summaryType: 'manual'
    })
    assert.ok(truncatedPrompt.includes('[内容过长，后续已截断]'))
    assert.ok(!truncatedPrompt.includes('TAIL_MARKER_26K'))
    assert.ok(truncatedPrompt.includes('不要为了缩短篇幅而大幅删减已记录的有效内容'))

    Config.USER_PROFILE_MAX_CHARS = 0
    const unlimitedPrompt = buildUserProfilePrompt({
        userId: '10001',
        oldProfile: { info: longOldProfile },
        summaryText: '本次新增一条稳定偏好',
        summaryType: 'manual'
    })
    assert.ok(!unlimitedPrompt.includes('[内容过长，后续已截断]'))
    assert.ok(unlimitedPrompt.includes('TAIL_MARKER_26K'))

    // content_safety_max_tokens & intent_max_tokens: default 2048, clamped to [256, 16384]
    Config.content_safety_max_tokens = undefined
    assert.equal(Config.content_safety_max_tokens, 2048)
    Config.content_safety_max_tokens = 100
    assert.equal(Config.content_safety_max_tokens, 256)
    Config.content_safety_max_tokens = 99999
    assert.equal(Config.content_safety_max_tokens, 16384)
    Config.content_safety_max_tokens = 4096
    assert.equal(Config.content_safety_max_tokens, 4096)
    Config.content_safety_max_tokens = 'bad'
    assert.equal(Config.content_safety_max_tokens, 2048)

    Config.intent_max_tokens = undefined
    assert.equal(Config.intent_max_tokens, 2048)
    Config.intent_max_tokens = 128
    assert.equal(Config.intent_max_tokens, 256)
    Config.intent_max_tokens = 32768
    assert.equal(Config.intent_max_tokens, 16384)
    Config.intent_max_tokens = 3072
    assert.equal(Config.intent_max_tokens, 3072)

    // AGENT_LOOP_MAX_ROUNDS: default 8, 0 means unlimited, positive clamped to [1, 64]
    Config.AGENT_LOOP_MAX_ROUNDS = undefined
    assert.equal(Config.AGENT_LOOP_MAX_ROUNDS, 8)
    Config.AGENT_LOOP_MAX_ROUNDS = 0
    assert.equal(Config.AGENT_LOOP_MAX_ROUNDS, 0)
    Config.AGENT_LOOP_MAX_ROUNDS = 16
    assert.equal(Config.AGENT_LOOP_MAX_ROUNDS, 16)
    Config.AGENT_LOOP_MAX_ROUNDS = 999
    assert.equal(Config.AGENT_LOOP_MAX_ROUNDS, 64)
    Config.AGENT_LOOP_MAX_ROUNDS = -5
    assert.equal(Config.AGENT_LOOP_MAX_ROUNDS, 8)
    Config.AGENT_LOOP_MAX_ROUNDS = 'bad'
    assert.equal(Config.AGENT_LOOP_MAX_ROUNDS, 8)

    // AGENT_MAX_TOOL_CALLS: default 32, 0 means unlimited, positive clamped to [1, 512]
    Config.AGENT_MAX_TOOL_CALLS = undefined
    assert.equal(Config.AGENT_MAX_TOOL_CALLS, 32)
    Config.AGENT_MAX_TOOL_CALLS = 0
    assert.equal(Config.AGENT_MAX_TOOL_CALLS, 0)
    Config.AGENT_MAX_TOOL_CALLS = 100
    assert.equal(Config.AGENT_MAX_TOOL_CALLS, 100)
    Config.AGENT_MAX_TOOL_CALLS = 9999
    assert.equal(Config.AGENT_MAX_TOOL_CALLS, 512)
    Config.AGENT_MAX_TOOL_CALLS = -1
    assert.equal(Config.AGENT_MAX_TOOL_CALLS, 32)
    Config.AGENT_MAX_TOOL_CALLS = 'bad'
    assert.equal(Config.AGENT_MAX_TOOL_CALLS, 32)

    console.log('配置评估通过：GROUP_DIGEST_MAX_LOGS、USER_PROFILE_*、content_safety_max_tokens、intent_max_tokens 与 AGENT_* 校验均正常。')
} finally {
    Config.GROUP_DIGEST_MAX_LOGS = originalGroupDigest
    Config.USER_PROFILE_MAX_CHARS = originalProfileMaxChars
    Config.USER_PROFILE_OUTPUT_MAX_TOKENS = originalProfileOutputTokens
    Config.content_safety_max_tokens = originalContentSafetyMaxTokens
    Config.intent_max_tokens = originalIntentMaxTokens
    Config.AGENT_LOOP_MAX_ROUNDS = originalAgentLoopMaxRounds
    Config.AGENT_MAX_TOOL_CALLS = originalAgentMaxToolCalls
}
