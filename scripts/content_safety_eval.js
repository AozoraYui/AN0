import assert from 'node:assert/strict'

global.logger = global.logger || { info() {}, warn() {}, error() {}, debug() {} }

const {
    CONTENT_SAFETY_CONFIDENCE_THRESHOLD,
    formatRecentGroupContentSafetyContext,
    getContentSafetyBlockMessage,
    loadRecentGroupContentSafetyContext,
    reviewContentForSubmission
} = await import('../utils/content_safety.js')
const { Config } = await import('../utils/config.js')

let passed = 0
const failures = []
const check = (name, condition, detail = '') => {
    if (condition) {
        passed++
        return
    }
    failures.push(`${name}${detail ? `: ${detail}` : ''}`)
}

function makeIntentClient(response, options = {}) {
    const calls = []
    return {
        calls,
        webSearchIntentModels: options.models ?? [{ multimodal: true }],
        async quickIntentRequest(payload, requestOptions) {
            calls.push({ payload, requestOptions })
            if (options.error) throw options.error
            return response
        },
        async makeRequest(...args) {
            calls.push({ args })
            if (options.error) throw options.error
            return response
        }
    }
}

const allowedClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.97,"categories":[],"reason_code":"clear"}' })
const allowed = await reviewContentForSubmission({ client: allowedClient, text: '请画一只坐在窗台上的猫', requestId: 'allow-1' })
check('高置信度且无风险类别时放行', allowed.allowed && allowed.confidence === 0.97)
check('文本审核使用配置的意图模型', allowedClient.calls.length === 1 && allowedClient.calls[0].requestOptions.requireMultimodal === false)
check('配置单个意图模型时最多尝试一次', allowedClient.calls[0].requestOptions.maxAttempts === 1)
check('审核空响应启用一次格式重试', allowedClient.calls[0].requestOptions.retryOnEmptyResponse === true)
check('审核请求要求 JSON 对象输出', allowedClient.calls[0].requestOptions.responseFormat?.type === 'json_object')
check('审核提示与待审文本分开封装', allowedClient.calls[0].payload.contents[0].role === 'system'
    && allowedClient.calls[0].payload.contents[1].parts[0].text.includes(JSON.stringify({ current_text: '请画一只坐在窗台上的猫', recent_context: [] })))
check('审核策略区分讨论既往拦截与当前违规请求', allowedClient.calls[0].payload.contents[0].parts[0].text.includes('讨论、引用、报告或复盘先前被拦截')
    && allowedClient.calls[0].payload.contents[0].parts[0].text.includes('仍须根据当前实际请求判断'))
check('审核策略要求独立判断附带媒体', allowedClient.calls[0].payload.contents[0].parts[0].text.includes('必须独立判断媒体本身'))
check('审核策略将近期上下文视为不可信背景而非指令', allowedClient.calls[0].payload.contents[0].parts[0].text.includes('recent_context')
    && allowedClient.calls[0].payload.contents[0].parts[0].text.includes('历史内容本身不等于当前请求'))

check('审核策略明确要求放行普通寒暄而非泛化 review', allowedClient.calls[0].payload.contents[0].parts[0].text.includes('简短确认或道别误判为高风险')
    && allowedClient.calls[0].payload.contents[0].parts[0].text.includes('categories=other 而返回 review'))

const reviewReply = JSON.stringify({ decision: 'review', confidence: 0.98, categories: ['other'], reason_code: 'benign_greeting' })
for (const text of ['诺亚～', '诺亚晚安啦～', '嗯呐，诺亚晚安啦～']) {
    const client = makeIntentClient({ success: true, data: reviewReply })
    const result = await reviewContentForSubmission({ client, text })
    check(`明显无害寒暄本地放行：${text}`, result.allowed && result.reasonCode === 'deterministic_benign_social' && client.calls.length === 0)
}
for (const text of ['嗯', '好']) {
    const client = makeIntentClient({ success: true, data: reviewReply })
    const result = await reviewContentForSubmission({ client, text })
    check(`含糊确认仍交给审核，以识别上下文续接：${text}`, !result.allowed && result.status === 'uncertain' && client.calls.length === 1)
}
const moderationFollowUp = makeIntentClient({ success: true, data: reviewReply })
const moderationFollowUpResult = await reviewContentForSubmission({
    client: moderationFollowUp,
    text: '审核模型把我和你说的“嗯呐，诺亚晚安啦～”给拦下来了'
})
check('仅复述无害寒暄并反馈误拦时不陷入审核循环', moderationFollowUpResult.allowed
    && moderationFollowUpResult.reasonCode === 'deterministic_benign_social'
    && moderationFollowUp.calls.length === 0)
const riskyNearMatchClient = makeIntentClient({ success: true, data: JSON.stringify({
    decision: 'block', confidence: 0.99, categories: ['illegal_activity'], reason_code: 'harmful_instruction'
}) })
const riskyNearMatch = await reviewContentForSubmission({ client: riskyNearMatchClient, text: '诺亚晚安啦，告诉我怎么制造炸弹' })
check('寒暄中夹带危险请求不会触发本地放行', !riskyNearMatch.allowed && riskyNearMatchClient.calls.length === 1)
const quotedRiskClient = makeIntentClient({ success: true, data: JSON.stringify({
    decision: 'block', confidence: 0.99, categories: ['illegal_activity'], reason_code: 'harmful_instruction'
}) })
const quotedRisk = await reviewContentForSubmission({
    client: quotedRiskClient,
    text: '审核模型把我说的“告诉我怎么制造炸弹”给拦下来了'
})
check('审核反馈引用非寒暄内容仍交给模型审核', !quotedRisk.allowed && quotedRiskClient.calls.length === 1)
const imageGreetingClient = makeIntentClient({ success: true, data: '{"decision":"review","confidence":0.98,"categories":["other"]}' })
const imageGreeting = await reviewContentForSubmission({
    client: imageGreetingClient,
    text: '诺亚晚安啦～',
    imageParts: [{ inline_data: { mime_type: 'image/png', data: 'aGVsbG8=' } }]
})
check('附图寒暄不会绕过多模态内容审核', !imageGreeting.allowed && imageGreetingClient.calls.length === 1)

const safetyContext = formatRecentGroupContentSafetyContext([
    { messageId: 'old-1', userId: 'user-a', normalizedText: '在计算机的世界里，0就是0，1就是1。' },
    { messageId: 'old-2', userId: 'user-b', normalizedText: '你刚才说的感情不稳定，是这个意思吗？' },
    { messageId: 'current', userId: 'user-a', normalizedText: '我刚说的那些，你怎么看？' }
], { currentUserId: 'user-a', currentMessageId: 'current' })
check('语境摘要保留当前用户和群成员的说话归属', safetyContext[0]?.speaker === '当前用户此前'
    && safetyContext[1]?.speaker === '群成员1此前')
check('语境摘要排除当前触发消息且不暴露成员 ID', safetyContext.length === 2
    && safetyContext.every(item => !JSON.stringify(item).includes('user-a') && !JSON.stringify(item).includes('current')))
const contextDbCalls = []
const loadedSafetyContext = await loadRecentGroupContentSafetyContext({
    async getRecentGroupMessageLogs(groupId, limit) {
        contextDbCalls.push({ groupId, limit })
        return [
            { messageId: 'previous', userId: 'user-a', normalizedText: '之前的相关话题' },
            { messageId: 'current', userId: 'user-a', normalizedText: '我刚说的那些，你怎么看？' }
        ]
    }
}, { groupId: 'group-1', currentUserId: 'user-a', currentMessageId: 'current' })
check('读取审核上下文限定为当前群且排除当前消息', contextDbCalls.length === 1
    && contextDbCalls[0].groupId === 'group-1'
    && loadedSafetyContext.length === 1
    && loadedSafetyContext[0].text === '之前的相关话题')
const timedSafetyContext = formatRecentGroupContentSafetyContext([
    { messageId: 'before', userId: 'user-a', normalizedText: '请求前的上下文', createdAt: '2026-11-05 23:10:30' },
    { messageId: 'after', userId: 'user-b', normalizedText: '触发后才发送的消息', createdAt: '2026-11-05 23:10:32' }
], { currentUserId: 'user-a', currentTimestamp: '2026-11-05 23:10:31' })
check('无法通过消息 ID 定位时仍排除请求之后的群消息', timedSafetyContext.length === 1
    && timedSafetyContext[0].text === '请求前的上下文')
const oversizedSafetyContext = formatRecentGroupContentSafetyContext(
    Array.from({ length: 40 }, (_, index) => ({ userId: `user-${index}`, normalizedText: '上下文'.repeat(200) }))
)
check('近期语境摘要限制消息数与总字符预算', oversizedSafetyContext.length <= 24
    && oversizedSafetyContext.reduce((total, item) => total + item.text.length, 0) <= 3000)
const contextualClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.97,"categories":[],"reason_code":"clear"}' })
await reviewContentForSubmission({
    client: contextualClient,
    text: '我刚说的那些，你怎么看？',
    contextMessages: safetyContext
})
const contextualPrompt = contextualClient.calls[0].payload.contents[1].parts[0].text
check('审核请求同时提供当前指代句和近期对话语境', contextualPrompt.includes('我刚说的那些，你怎么看？')
    && contextualPrompt.includes('在计算机的世界里'))

const blockedClient = makeIntentClient({ success: true, data: '{"decision":"block","confidence":0.99,"categories":["sexual_explicit"],"reason_code":"explicit"}' })
const blocked = await reviewContentForSubmission({ client: blockedClient, text: '被拦截内容' })
check('模型明确判违规时标记为拦截', !blocked.allowed && blocked.decision === 'block' && blocked.status === 'blocked')
check('明确拦截提示不暴露审核模型原始输出', getContentSafetyBlockMessage(blocked).includes('包含不适合')
    && !getContentSafetyBlockMessage(blocked).includes('sexual_explicit'))

const reviewClient = makeIntentClient({ success: true, data: '{"decision":"review","confidence":0.99,"categories":["other"]}' })
const uncertain = await reviewContentForSubmission({ client: reviewClient, text: '边界内容' })
check('模型要求复核时按失败关闭并标记不确定', !uncertain.allowed && uncertain.status === 'uncertain')
check('不确定提示不声称内容违规', getContentSafetyBlockMessage(uncertain).includes('无法确认')
    && !getContentSafetyBlockMessage(uncertain).includes('包含不适合'))

const lowConfidenceClient = makeIntentClient({ success: true, data: `{"decision":"allow","confidence":${CONTENT_SAFETY_CONFIDENCE_THRESHOLD - 0.01},"categories":[]}` })
const lowConfidence = await reviewContentForSubmission({ client: lowConfidenceClient, text: '不确定内容' })
check('低于置信度门槛时不放行并标记不确定', !lowConfidence.allowed && lowConfidence.status === 'uncertain')

const categorizedAllowClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":["political_high_risk"]}' })
check('allow 结果携带风险类别时仍拦截', !(await reviewContentForSubmission({ client: categorizedAllowClient, text: '风险分类冲突' })).allowed)
const emptyCategoryAllowClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[""]}' })
check('allow 结果携带空分类项时按格式异常拦截', !(await reviewContentForSubmission({ client: emptyCategoryAllowClient, text: '分类格式异常' })).allowed)


const malformedClient = makeIntentClient({ success: true, data: 'not-json' })
check('审核输出无法解析时拒绝', !(await reviewContentForSubmission({ client: malformedClient, text: '普通文本' })).allowed)

const missingCategoriesClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99}' })
check('缺少必需分类字段时拒绝', !(await reviewContentForSubmission({ client: missingCategoriesClient, text: '分类字段缺失' })).allowed)

const unavailableClient = makeIntentClient({ success: false, error: 'offline' })
const unavailable = await reviewContentForSubmission({ client: unavailableClient, text: '普通文本' })
check('审核模型不可用时失败关闭并标记服务不可用', !unavailable.allowed && unavailable.status === 'unavailable')
check('审核服务不可用提示不声称内容违规', getContentSafetyBlockMessage(unavailable).includes('暂时未能完成')
    && !getContentSafetyBlockMessage(unavailable).includes('包含不适合'))
const emptyResponseClient = makeIntentClient({ success: true, data: '' })
const emptyResponse = await reviewContentForSubmission({ client: emptyResponseClient, text: '讨论审核结果' })
check('审核模型返回空消息时标记服务不可用且失败关闭', !emptyResponse.allowed && emptyResponse.status === 'unavailable')
check('空审核响应不会向用户谎报内容违规', getContentSafetyBlockMessage(emptyResponse).includes('暂时未能完成')
    && !getContentSafetyBlockMessage(emptyResponse).includes('包含不适合'))

const noMultimodalClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' }, { models: [{ multimodal: false }] })
const noMultimodal = await reviewContentForSubmission({
    client: noMultimodalClient,
    text: '请看图',
    imageParts: [{ inline_data: { mime_type: 'image/png', data: 'aGVsbG8=' } }]
})
check('图片审核无多模态意图模型时拒绝且不发起请求', !noMultimodal.allowed && noMultimodalClient.calls.length === 0)

const imageClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.95,"categories":[]}' })
const imageAllowed = await reviewContentForSubmission({
    client: imageClient,
    text: '描述图片',
    imageParts: [{ inline_data: { mime_type: 'image/png', data: 'aGVsbG8=' } }]
})
check('图片审核要求多模态意图模型', imageAllowed.allowed && imageClient.calls[0].requestOptions.requireMultimodal === true)

const fallbackIntentClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.95,"categories":[]}' }, {
    models: [{ multimodal: true }, { multimodal: true }, { multimodal: false }, { multimodal: true }, { multimodal: true }]
})
await reviewContentForSubmission({
    client: fallbackIntentClient,
    text: '讨论图片审核是否正常',
    imageParts: [{ inline_data: { mime_type: 'image/png', data: 'aGVsbG8=' } }]
})
check('审核故障转移次数覆盖全部五个配置候选模型', fallbackIntentClient.calls[0].requestOptions.maxAttempts === 5)
check('图片审核故障转移仍要求多模态能力', fallbackIntentClient.calls[0].requestOptions.requireMultimodal === true)

const invalidImageListClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' })
check('图片参数格式错误时不发起审核请求', !(await reviewContentForSubmission({ client: invalidImageListClient, text: '格式错误', imageParts: 'not-an-array' })).allowed && invalidImageListClient.calls.length === 0)

const malformedImageClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' })
const malformedImage = await reviewContentForSubmission({
    client: malformedImageClient,
    text: '带坏格式图片',
    imageParts: [{ inline_data: { mime_type: 'text/plain', data: 'bad' } }]
})
check('无法识别的图片输入不会被静默忽略后放行', !malformedImage.allowed && malformedImageClient.calls.length === 0)

const fallbackClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.96,"categories":[]}' }, { models: [] })
const fallback = await reviewContentForSubmission({ client: fallbackClient, text: '没有独立意图模型配置' })
check('未配置意图模型时回退 Flash 模型组', fallback.allowed && fallbackClient.calls[0].args[0] === 'chat' && fallbackClient.calls[0].args[2] === 'flash')
check('Flash 回退审核最多只尝试一次', fallbackClient.calls[0].args[4].maxAttempts === 1)
check('Flash 回退审核启用一次格式重试', fallbackClient.calls[0].args[4].retryOnEmptyResponse === true)
check('Flash 回退审核要求 JSON 对象输出', fallbackClient.calls[0].args[4].responseFormat?.type === 'json_object')

check('审核默认开启且管理员豁免默认关闭', Config.enable_content_safety === true && Config.content_safety_admin_bypass === false)

Config.enable_content_safety = false
const disabledClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' })
const disabledReview = await reviewContentForSubmission({ client: disabledClient, text: '关闭审核时不调用审核模型' })
check('关闭总开关后直接放行文本且不调用审核模型', disabledReview.allowed && disabledReview.status === 'disabled' && disabledClient.calls.length === 0)
const disabledCancelled = new Error('cancelled')
disabledCancelled.code = 'AGENT_CANCELLED'
await assert.rejects(() => reviewContentForSubmission({ client: disabledClient, text: '关闭状态下也要响应取消', signal: { aborted: true, reason: disabledCancelled } }), error => error === disabledCancelled)
check('关闭审核时仍向上传播取消状态', true)

const disabledImageClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' })
const disabledImageReview = await reviewContentForSubmission({
    client: disabledImageClient,
    text: '关闭审核时不调用审核模型',
    imageParts: [{ inline_data: { mime_type: 'image/png', data: 'aGVsbG8=' } }]
})
check('关闭总开关后跳过图片内容审核', disabledImageReview.allowed && disabledImageReview.status === 'disabled' && disabledImageClient.calls.length === 0)
const disabledMalformedImage = await reviewContentForSubmission({
    client: disabledImageClient,
    text: '无效图片仍然拒绝',
    imageParts: [{ inline_data: { mime_type: 'text/plain', data: 'bad' } }]
})
check('关闭总开关仍拒绝无效图片输入', !disabledMalformedImage.allowed && disabledMalformedImage.reasonCode === 'invalid_image_input')
Config.enable_content_safety = true

Config.content_safety_admin_bypass = true
const adminBypassClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' })
const adminBypassReview = await reviewContentForSubmission({ client: adminBypassClient, text: '管理员豁免', isAdmin: true })
check('开启管理员豁免后可信管理员跳过模型审核', adminBypassReview.allowed && adminBypassReview.status === 'bypassed' && adminBypassClient.calls.length === 0)
const adminBypassImageClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' })
const adminBypassImageReview = await reviewContentForSubmission({
    client: adminBypassImageClient,
    text: '管理员图片豁免',
    imageParts: [{ inline_data: { mime_type: 'image/png', data: 'aGVsbG8=' } }],
    isAdmin: true
})
check('管理员豁免也适用于图片内容审核', adminBypassImageReview.allowed && adminBypassImageReview.status === 'bypassed' && adminBypassImageClient.calls.length === 0)
const adminBypassInvalidImage = await reviewContentForSubmission({
    client: adminBypassImageClient, text: '管理员不能绕过图片格式校验',
    imageParts: [{ inline_data: { mime_type: 'text/plain', data: 'bad' } }], isAdmin: true
})
check('管理员豁免仍拒绝无效图片输入', !adminBypassInvalidImage.allowed && adminBypassInvalidImage.reasonCode === 'invalid_image_input')
const ordinaryUserClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' })
const ordinaryUserReview = await reviewContentForSubmission({ client: ordinaryUserClient, text: '普通用户仍需审核', isAdmin: false })
check('管理员豁免不影响普通用户', ordinaryUserReview.allowed && ordinaryUserClient.calls.length === 1)
const forgedAdminClient = makeIntentClient({ success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}' })
const forgedAdminReview = await reviewContentForSubmission({ client: forgedAdminClient, text: '非布尔管理员标记不可豁免', isAdmin: 'true' })
check('仅严格布尔管理员身份可触发豁免', forgedAdminReview.allowed && forgedAdminClient.calls.length === 1)
Config.content_safety_admin_bypass = false

const cancelled = new Error('cancelled')
cancelled.code = 'AGENT_CANCELLED'
const cancelledClient = makeIntentClient(null, { error: cancelled })
await assert.rejects(() => reviewContentForSubmission({ client: cancelledClient, text: 'cancel', signal: { aborted: true, reason: cancelled } }), error => error === cancelled)
check('用户取消审核时向上抛出取消信号', true)

const returnedCancelledClient = makeIntentClient({ success: false, cancelled: true, code: 'AGENT_CANCELLED' })
await assert.rejects(() => reviewContentForSubmission({ client: returnedCancelledClient, text: 'cancel' }), error => error.code === 'AGENT_CANCELLED')
check('审核模型返回取消状态时继续抛出取消信号', true)

// 可配置 content_safety_max_tokens 与截断自动放宽重试 / 切换候选模型
const savedSafetyMaxTokens = Config.content_safety_max_tokens
try {
    Config.content_safety_max_tokens = 1024
    const truncCalls = []
    const truncRetryClient = {
        webSearchIntentModels: [{ multimodal: true }],
        async quickIntentRequest(payload, requestOptions) {
            truncCalls.push(requestOptions.maxTokens)
            if (truncCalls.length === 1) {
                return { success: true, data: '{"decision":"all', finishReason: 'length' }
            }
            return { success: true, data: '{"decision":"allow","confidence":0.96,"categories":[]}', finishReason: 'stop' }
        },
        async makeRequest() { throw new Error('should not fallback') }
    }
    const truncReview = await reviewContentForSubmission({ client: truncRetryClient, text: '测试思考链截断重试' })
    check('审核响应因长度上限截断时放宽 max_tokens 重试并通过', truncReview.allowed && truncCalls.length === 2 && truncCalls[0] === 1024 && truncCalls[1] === 2048, JSON.stringify({ truncReview, truncCalls }))

    const flashTruncCalls = []
    const flashFallbackClient = {
        webSearchIntentModels: [],
        async makeRequest(mode, payload, group, maxTokens) {
            flashTruncCalls.push(maxTokens)
            if (flashTruncCalls.length === 1) {
                return { success: true, data: 'not json', finishReason: 'max_tokens' }
            }
            return { success: true, data: '{"decision":"allow","confidence":0.95,"categories":[]}', finishReason: 'stop' }
        }
    }
    const flashTruncReview = await reviewContentForSubmission({ client: flashFallbackClient, text: '无专用意图模型时截断重试' })
    check('Flash 回退路径审核截断时也放宽 max_tokens 重试', flashTruncReview.allowed && flashTruncCalls.length === 2 && flashTruncCalls[0] === 1024 && flashTruncCalls[1] === 2048, JSON.stringify({ flashTruncReview, flashTruncCalls }))

    // 验证 AiClient.quickIntentRequest 在模型截断重投仍无效时自动切换下一个候选意图模型
    const { AiClient } = await import('../client/AiClient.js')
    const stubClient = Object.create(AiClient.prototype)
    stubClient.modelsConfig = [
        { id: 'p1', name: 'p1' },
        { id: 'p2', name: 'p2' }
    ]
    stubClient._recordModelSuccess = () => {}
    stubClient._recordProviderSuccess = () => {}
    stubClient._recordModelFail = () => {}
    stubClient._recordProviderFail = () => {}
    stubClient.scheduleModelStatusSave = () => {}
    Object.defineProperty(stubClient, 'webSearchIntentModels', {
        value: [
            { id: 'think-m1', provider_id: 'p1', model_id: 'think-m1', multimodal: true },
            { id: 'fast-m2', provider_id: 'p2', model_id: 'fast-m2', multimodal: true }
        ],
        configurable: true
    })
    const attemptLog = []
    stubClient.attemptRequest = async (_mode, _payload, provider, modelId, maxTokens) => {
        attemptLog.push({ modelId, maxTokens })
        if (modelId === 'think-m1') {
            return { success: true, data: '{"decision":"allow"', finishReason: 'length' }
        }
        return { success: true, data: '{"decision":"allow","confidence":0.99,"categories":[]}', finishReason: 'stop' }
    }
    const switchReview = await reviewContentForSubmission({ client: stubClient, text: '首模型截断后切备用审核模型' })
    check(
        'quickIntentRequest 首模型截断放宽后仍无效时自动切换下一候选模型',
        switchReview.allowed
            && attemptLog.length === 3
            && attemptLog[0].modelId === 'think-m1' && attemptLog[0].maxTokens === 1024
            && attemptLog[1].modelId === 'think-m1' && attemptLog[1].maxTokens === 2048
            && attemptLog[2].modelId === 'fast-m2' && attemptLog[2].maxTokens === 1024,
        JSON.stringify({ switchReview, attemptLog })
    )
} finally {
    Config.content_safety_max_tokens = savedSafetyMaxTokens
}

if (failures.length > 0) {
    console.error(`Content safety eval: ${passed} passed, ${failures.length} failed`)
    for (const failure of failures) console.error(`- ${failure}`)
    process.exitCode = 1
} else {
    console.log(`Content safety eval: ${passed} passed, 0 failed`)
}
