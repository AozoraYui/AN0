const INTERNAL_TAGS = ['think', 'analysis', 'reasoning']
const FINAL_SECTION_RE = /^(?:#{1,6}\s*)?(?:\*\*)?(?:final(?:\s+answer|\s+response)?|answer|最终答案|最终回复|答复|结论)(?:\*\*)?(?:\s*[：:])?(?:\*\*)?\s*/i
const INTERNAL_SECTION_HEADING_RE = /^(?:#{1,6}\s*)?(?:\*\*)?(?:thinking|analysis|reasoning|思考过程|思维过程|推理过程|分析过程|内部思考|内部推理)(?:\*\*)?(?:\s*[：:])?(?:\*\*)?\s*$/i
const INTERNAL_SECTION_PREFIX_RE = /^(?:#{1,6}\s*)?(?:\*\*)?(?:thinking|analysis|reasoning|思考过程|思维过程|推理过程|分析过程|内部思考|内部推理)(?:(?:\*\*)?\s*[：:](?:\*\*)?|\*\*)/i
const INTERNAL_FENCE_RE = /^\x60{3}(?:thinking|analysis|reasoning)\s*$/i
const PLAN_HEADING_RE = /^(?:#{1,6}\s*)?(?:【\s*)?(?:工具规划|工具调用规划|行动计划|执行计划|下一步计划)(?:\s*】)?\s*[：:]?\s*/i
const XML_TOOL_PROTOCOL_RE = /<function_calls\b[\s\S]*?<invoke\b[\s\S]*?<tool_name\b[\s\S]*?<\/function_calls>/i
const JSON_TOOL_PROTOCOL_RE = /["']tool_calls["']\s*:\s*\[[\s\S]*?["'](?:function|name|arguments)["']\s*:/i
const DSML_TOOL_PROTOCOL_RE = /<\s*\|\s*dsml\s*\|\s*(?:function_calls|calls)\s*>[\s\S]*?<\s*\|\s*dsml\s*\|\s*invoke\b/i
const MALFORMED_ANALYSIS_PREFIX_RE = /^\s*\[\s*::/i
const INTERNAL_ANALYSIS_OPENING_RE = /^\s*(?:(?:part|section)\s+\d+\s*[:—-]\s*)?(?:\d+[.)]\s*)?(?:let me think\b|let(?:'s| us) think\b|let(?:'s| us) analyze\b|we need to (?:analyze|inspect|review|examine|look at)\b|i need to (?:analyze|inspect|review|examine|look at)\b|first,? (?:we|i) (?:need to |should )?(?:analyze|inspect|review|examine|look at)\b|look closely at\b|carefully inspect\b|我(?:们)?(?:需要|应该|先)分析\b|我(?:们)?(?:需要|应该|先)检查\b|先来分析\b|首先(?:需要|应该|先)?(?:检查|分析|观察)\b)/i
const INTERNAL_ANALYSIS_MARKER_RE = /^\s*(?:here(?:'s| is) (?:my )?(?:chain[- ]of[- ]thought|internal analysis|private reasoning|scratchpad)|(?:chain[- ]of[- ]thought|internal analysis|private reasoning|scratchpad)\s*[:：]|(?:思维链|内部推理|内部思考|逐步推理|推理草稿)(?:\s*[:：]|$))/i

function stripInternalTags(text) {
    let result = text
    for (const tag of INTERNAL_TAGS) {
        const complete = new RegExp(`<${tag}\\b[^>]*>[\\s\\S]*?<\\/${tag}>`, 'gi')
        const unclosed = new RegExp(`<${tag}\\b[^>]*>[\\s\\S]*$`, 'gi')
        result = result.replace(complete, '').replace(unclosed, '')
    }
    return result
}

function stripInternalSections(text, { preserveMarkdown = false } = {}) {
    const lines = String(text || '').split('\n')
    const firstContentIndex = lines.findIndex(line => line.trim())
    if (firstContentIndex < 0) return ''

    if (!preserveMarkdown && lines[firstContentIndex].trim().startsWith('>')) {
        let index = firstContentIndex
        while (index < lines.length && (!lines[index].trim() || lines[index].trim().startsWith('>'))) index++
        lines.splice(firstContentIndex, index - firstContentIndex)
    }

    const output = []
    let inInternalSection = false
    let inInternalFence = false
    let stripNextFinalLabel = false
    let contentFence = null
    for (const line of lines) {
        const trimmed = line.trim()
        // Markdown examples may contain words such as "Analysis:". Only treat
        // those as internal headings outside an ordinary fenced code block.
        if (preserveMarkdown && !inInternalSection && !inInternalFence) {
            if (contentFence) {
                output.push(line)
                const closing = line.match(/^ {0,3}(`{3,}|~{3,})[ \t]*$/)
                if (closing && closing[1][0] === contentFence[0] && closing[1].length >= contentFence.length) contentFence = null
                continue
            }
            const opening = line.match(/^ {0,3}(`{3,}|~{3,})(.*)$/)
            if (opening) {
                if (/^(?:thinking|analysis|reasoning)\s*$/i.test(opening[2].trim())) inInternalFence = opening[1]
                else { contentFence = opening[1]; output.push(line) }
                continue
            }
        }
        if (inInternalFence) {
            const closing = line.match(/^ {0,3}(`{3,}|~{3,})[ \t]*$/)
            if (preserveMarkdown
                ? closing && closing[1][0] === inInternalFence[0] && closing[1].length >= inInternalFence.length
                : /^\x60{3}\s*$/.test(trimmed)) {
                inInternalFence = false
                stripNextFinalLabel = true
            }
            continue
        }
        if (stripNextFinalLabel && trimmed) {
            stripNextFinalLabel = false
            if (FINAL_SECTION_RE.test(trimmed)) {
                const finalLine = line.replace(FINAL_SECTION_RE, '')
                if (finalLine) output.push(finalLine)
                continue
            }
        }
        if (!inInternalSection && INTERNAL_FENCE_RE.test(trimmed)) {
            inInternalFence = true
            continue
        }
        if (inInternalSection) {
            if (!FINAL_SECTION_RE.test(trimmed)) continue
            inInternalSection = false
            const finalLine = line.replace(FINAL_SECTION_RE, '')
            if (finalLine) output.push(finalLine)
            continue
        }
        if (INTERNAL_SECTION_HEADING_RE.test(trimmed) || INTERNAL_SECTION_PREFIX_RE.test(trimmed)) {
            inInternalSection = true
            continue
        }
        output.push(line)
    }

    return preserveMarkdown ? output.join('\n') : output.join('\n').trim()
}

export function sanitizeModelOutput(text, options = {}) {
    // Preserve Markdown indentation and hard line breaks, trimming only blank
    // boundary lines. QQ keeps its existing whitespace/quote cleanup behavior.
    const trim = value => options.preserveMarkdown
        ? value.replace(/^(?:[ \t]*\r?\n)+/, '').replace(/(?:\r?\n[ \t]*)+$/, '')
        : value.trim()
    let result = trim(String(text || ''))
    if (!result.trim()) return ''
    result = stripInternalTags(result)
    result = stripInternalSections(result, options)
    return result.trim() ? trim(result) : ''
}

export function sanitizeUserFacingOutput(text, options = {}) {
    return sanitizeModelOutput(text, options)
}

export function sanitizePlainTextOutput(text) {
    return sanitizeModelOutput(text)
        .replace(/```[^\n]*\n?/g, '')
        .replace(/^\s{0,3}#{1,6}\s*/gm, '')
        .replace(/^\s*>\s?/gm, '')
        .replace(/^\s*[-+*]\s+/gm, '• ')
        .replace(/\*\*([^*\n]+)\*\*/g, '$1')
        .replace(/__([^_\n]+)__/g, '$1')
        .replace(/\*([^*\n]+)\*/g, '$1')
        .replace(/_([^_\n]+)_/g, '$1')
        .replace(/`([^`\n]+)`/g, '$1')
        .replace(/\[([^\]\n]+)\]\(([^)\n]+)\)/g, '$1（$2）')
        .replace(/[ \t]+$/gm, '')
        .replace(/\n{3,}/g, '\n\n')
        .trim()
}

export function isPlanOnlyResponse(text) {
    const value = String(text || '').trim()
    if (!value) return false
    if (PLAN_HEADING_RE.test(value)) return true

    const compact = value.replace(/\s+/g, ' ').slice(0, 600)
    const futureAction = /^(?:我(?:将|会|需要|先|接下来)|下一步(?:我)?(?:会|将|需要)|需要先)(?:去|先)?(?:查看|读取|打开|搜索|查询|检查|调用|执行|运行|使用)/i.test(compact)
    const resultEvidence = /(?:结果|显示|内容是|查到|读取到|工具返回|命令输出|因此|所以|结论)/i.test(compact)
    return futureAction && !resultEvidence
}

export function hasLeakedToolCallProtocol(text, options = {}) {
    const value = String(text || '').trim()
    if (!value || options.allowToolProtocolDiscussion === true) return false

    const xmlProtocol = XML_TOOL_PROTOCOL_RE.test(value)
    const jsonProtocol = JSON_TOOL_PROTOCOL_RE.test(value)
    const normalizedDsml = value.replace(/[＜＞｜]/g, char => ({ '＜': '<', '＞': '>', '｜': '|' })[char])
    const dsmlProtocol = DSML_TOOL_PROTOCOL_RE.test(normalizedDsml)
        && /<\s*\|\s*dsml\s*\|\s*(?:parameter|\/invoke|\/function_calls|\/calls)\b/i.test(normalizedDsml)
    if (!xmlProtocol && !jsonProtocol && !dsmlProtocol) return false

    const protocolStart = /^(?:```(?:xml|json|text)?\s*)?(?:<function_calls\b|\{\s*["']tool_calls["'])/i.test(value)
        || /^(?:```(?:xml|text)?\s*)?<\s*\|\s*dsml\s*\|\s*(?:function_calls|calls)\s*>/i.test(normalizedDsml)
    const protocolLength = xmlProtocol
        ? (value.match(/<function_calls\b[\s\S]*?<\/function_calls>/i)?.[0]?.length || 0)
        : jsonProtocol
            ? (value.match(/\{[\s\S]*?["']tool_calls["'][\s\S]*?\}/i)?.[0]?.length || 0)
            : (normalizedDsml.match(/<\s*\|\s*dsml\s*\|\s*(?:function_calls|calls)\s*>[\s\S]*?<\s*\|\s*dsml\s*\|\s*\/(?:function_calls|calls)\s*>/i)?.[0]?.length || 0)
    const mostlyProtocol = protocolLength > 0 && protocolLength / value.length >= 0.7
        || dsmlProtocol
    return protocolStart || mostlyProtocol
}

export function hasLeakedInternalAnalysis(text) {
    const value = String(text || '').trim()
    if (!value) return false
    if (MALFORMED_ANALYSIS_PREFIX_RE.test(value) || INTERNAL_ANALYSIS_MARKER_RE.test(value)) return true

    const opening = value.slice(0, 1200)
    if (!INTERNAL_ANALYSIS_OPENING_RE.test(opening)) return false
    const hasSelfDirectedPlanning = /(?:\b(?:we|i) (?:need to|should|will now|must)\b|\b(?:step|part)\s*\d+\b|\bfirst[,.:])/i.test(opening)
    const hasTaskAnalysisContext = /(?:\b(?:images?|screenshots?|chat history|conversation|user(?:'s)? request|the prompt|the task)\b|图片|截图|对话历史|聊天记录|用户(?:的)?(?:请求|问题)|任务)/i.test(opening)
    return hasSelfDirectedPlanning && hasTaskAnalysisContext
}

const FENCED_CODE_BLOCK_RE = /(?:^|\n)[ \t]*(`{3,}|~{3,})[^\n]*\n[\s\S]*?(?:\n[ \t]*\1[ \t]*(?=\n|$)|$)/g
const CLAUSE_BOUNDARY_RE = /[，,、。！？!?；;\n]/
const SENTENCE_BOUNDARY_RE = /[。！？!?；;\n]/

const DIRECT_CLAIM_PATTERNS = [
    /(?:我|机器人|诺亚|本插件|插件|系统)(?:已经|已|刚刚|刚才)(?:为你|帮你)?(?:完成|执行|运行|调用|查看|读取|检查|搜索|查询|安装|补全|补齐|修复|编译|构建|部署|发送|上传|下载|保存|修改|调整|设置|切换|开启|关闭|重启|停止)/gi,
    /(?:我|机器人|诺亚|本插件|插件|系统)(?:正在|现在开始|马上开始)(?:为你|帮你)?(?:执行|运行|调用|修改|调整|设置|切换|开启|关闭|重启|停止)/gi,
    /我(?:为你|帮你)?(?:完成|执行|运行|调用|查看|读取|检查|搜索|查询|安装|补全|补齐|修复|编译|构建|部署|发送|上传|下载|保存|修改|调整|设置|切换|开启|关闭|重启|停止)/gi
]

const DIRECT_NEGATION_OR_HYPOTHETICAL_PREFIX_RE = /(?:没有|尚未|还没|未|没|不能|无法|不会|不要|别|并非|不是|如果|假如|若|要是|假设|除非|需要|可以|能|会|将|准备|打算|建议|想|来|帮着)$/i
const DIRECT_COMPLETED_MARKER_PREFIX_RE = /(?:已经|已|刚刚|刚才|正在|现在开始|马上开始)/
const DIRECT_SOFT_REVIEW_VERB_RE = /(?:查看|检查|调整|修改|梳理|核对)$/
const DIRECT_PLAN_REVIEW_OBJECT_RE = /^(?:了一下|了一遍|了下|了|过|完|几个|几处|一下)?(?:你(?:的|发(?:来)?的|写(?:好)?的|列(?:出)?的|设想(?:中)?的|给出(?:的)?)?)?(?:(?:这|那|该|上面|上述)(?:套|份|个|些|几步|几条|\s*\d+\s*[个步条项点])?)?(?:刷机|升级|更新|安装|操作|整个|整套)?(?:流程|步骤|方案|思路|计划|顺序|细节|写法|文案|草稿|内容|建议|清单|列表|要点|段落|排版|措辞|结构|逻辑|语句|说明|笔记|规划)/i
const DIRECT_TEMPORAL_CLAUSE_AFTER_RE = /^(?:的?时候|时|前|之前|后|之后)/

const GENERIC_ACTION_PATTERNS = [
    /(?:操作|命令|指令|任务|依赖|模块|编译|构建|部署|文件|消息|配置|图片|照片|媒体|难度|状态)(?:已经|已)(?:成功)?(?:完成|执行|运行|安装|补全|补齐|修复|编译|构建|部署|发送|上传|下载|保存|修改|调整|设置|切换|开启|关闭|重启|停止)/gi,
    /(?<!是否)(?<!能否)(?<!可否)(?:已|已经)(?:成功)?(?:切换到|运行了|执行了|读取了|查看了|搜索了|安装了|补全了|修复了|编译了|发送了|上传了|下载了|保存了|修改了|调整了|设置了|开启了|关闭了|重启了|停止了)/gi,
    /(?:图片|照片|媒体)[^，。！？；;\n]{0,12}(?:已经|已)(?:成功)?(?:保存|下载)/gi
]

const SUCCESS_CONCLUSION_PATTERNS = [
    /(?:均已成功|已经修复好|已修复好|已经处理好|已处理好|执行成功|安装成功|编译成功|构建成功|部署成功|发送成功|上传成功|任务完成)/gi,
    /(?:刷机|升级|更新|安装|部署|编译|构建|修复|任务|操作|问题|流程|传输)[^，。！？；;\n]{0,16}(?:成功完成|已完成|成功|完毕|结束)/gi,
    /(?:(?:已经|已)(?:成功)?(?:将|把)?[^，。！？；;\n]{0,18}(?:修改|调整|设置|切换|开启|关闭|重启|停止)(?:为|成|到|完成|成功|好了|完毕)|(?:当前|现在)[^，。！？；;\n]{0,18}成功(?:修改|调整|设置|切换|开启|关闭|重启|停止)(?:为|成|到|完成|成功|好了|完毕))/gi
]

const GENERIC_ATTRIBUTIVE_AFTER_RE = /^(?:的|好(?:的)?|完(?:的)?|过(?:的)?|后(?:的)?|前(?:的)?)(?=[^，,。！？!?；;\n])/
const GENERIC_OBJECT_PREFIX_RE = /(?:把(?:所有|全部)?|将(?:所有|全部)?|把这些|将这些|所有|全部|那些|这些|原本|原来|之前|此前|旧的)$/
const CONDITIONAL_OR_GUIDE_PREFIX_RE = /(?:^|[，,、\s])(?:如果|假如|若|要是|一旦|当|等|等到|等待|待|直到|只有|只要|除非|确认|确保|保证|检查|判断|看(?:一看|一下)?|假设|前提是?|哪怕|即使|在[^，。！？；;\n]{0,12}(?:时|前|之前|后|之后)|建议|可以|应该|需要|记得|务必|不要|别|避免|防止|以防|万一|为了|用来|用于|目标是|打算|准备|计划|设想)/i
const UNCERTAINTY_OR_NEGATION_PREFIX_RE = /(?:是否|能否|可否|有没有|还没|尚未|未|没有|并非|不是|不代表|不能说明|不能判断|无法判断|暂不能|不确定|不一定|未必|难以确认|无法确认)/i
const WISH_OR_PROSPECT_PREFIX_RE = /(?:祝你|祝这次|预祝|祝愿|希望|愿你|期待|保佑|应该能|就能|就可以|就能顺利|可以顺利|顺利|一定会|万无一失)/i
const VISUAL_EVIDENCE_SENTENCE_RE = /(?:从截图看|截图(?:显示|里|中)|从图(?:中|里|上)?看|图(?:片|中|里)(?:显示|可见|能看到)|终端(?:里|中)?(?:显示|可见))/i
const DEVICE_SLOT_OR_MODE_CONTEXT_RE = /(?:槽位|slot\b|_[ab]\b|[ab]\s*槽|fastboot|bootloader|recovery|sideload|android|澎湃|hyperos)/i
const DEVICE_SLOT_OR_MODE_AFTER_RE = /^(?:到)?\s*(?:新|旧|非活动|活动|目标|另一个|对应|[ab])?\s*(?:的)?(?:槽位|槽|slot\b|_[ab]\b|fastboot|bootloader|recovery|sideload|模式|桌面|系统)/i
const STRONG_SUCCESS_DECLARATION_RE = /^(?:均已成功|已经修复好|已修复好|已经处理好|已处理好|任务完成|(?:已经|已)成功(?:将|把)?)/
const TEMPORAL_AFTER_CONDITION_RE = /^(?:后|之后|以后|前|之前|时|的时候|再|才能|才|的话)/

function stripFencedCodeBlocks(text) {
    return String(text || '').replace(FENCED_CODE_BLOCK_RE, '\n')
}

function getContextWindow(text, index, length) {
    let clauseStart = index
    while (clauseStart > 0 && !CLAUSE_BOUNDARY_RE.test(text[clauseStart - 1])) clauseStart--
    let sentenceStart = index
    while (sentenceStart > 0 && !SENTENCE_BOUNDARY_RE.test(text[sentenceStart - 1])) sentenceStart--
    let sentenceEnd = index + length
    while (sentenceEnd < text.length && !SENTENCE_BOUNDARY_RE.test(text[sentenceEnd])) sentenceEnd++
    return {
        clauseBefore: text.slice(clauseStart, index),
        sentenceBefore: text.slice(sentenceStart, index),
        sentence: text.slice(sentenceStart, sentenceEnd),
        after: text.slice(index + length, Math.min(text.length, index + length + 40))
    }
}

function sanitizeMatchSnippet(match) {
    return String(match || '').replace(/\s+/g, ' ').trim().slice(0, 40)
}

function findDirectExecutionClaim(text) {
    for (const pattern of DIRECT_CLAIM_PATTERNS) {
        pattern.lastIndex = 0
        let matched
        while ((matched = pattern.exec(text)) !== null) {
            const phrase = matched[0]
            const { clauseBefore, after } = getContextWindow(text, matched.index, phrase.length)
            const trimmedBefore = clauseBefore.trim()
            if (DIRECT_NEGATION_OR_HYPOTHETICAL_PREFIX_RE.test(trimmedBefore)) continue
            if (DIRECT_SOFT_REVIEW_VERB_RE.test(phrase) && DIRECT_PLAN_REVIEW_OBJECT_RE.test(after.trim())) continue
            if (/^系统/.test(phrase) && (DEVICE_SLOT_OR_MODE_AFTER_RE.test(after.trim()) || DEVICE_SLOT_OR_MODE_CONTEXT_RE.test(after.trim()))) continue
            if (!DIRECT_COMPLETED_MARKER_PREFIX_RE.test(phrase)) {
                if (DIRECT_TEMPORAL_CLAUSE_AFTER_RE.test(after.trim())) continue
                if (DIRECT_SOFT_REVIEW_VERB_RE.test(phrase) && /^(?:一下|看看|看下|看一看|一个|一份)/.test(after.trim())) continue
            }
            return { flagged: true, rule: 'directExecutionClaim', match: sanitizeMatchSnippet(phrase) }
        }
    }
    return null
}

function findGenericActionClaim(text, options = {}) {
    for (const pattern of GENERIC_ACTION_PATTERNS) {
        pattern.lastIndex = 0
        let matched
        while ((matched = pattern.exec(text)) !== null) {
            const phrase = matched[0]
            const { clauseBefore, sentence, after } = getContextWindow(text, matched.index, phrase.length)
            const trimmedBefore = clauseBefore.trim()
            const trimmedAfter = after.trim()
            if (GENERIC_ATTRIBUTIVE_AFTER_RE.test(trimmedAfter) || trimmedAfter.startsWith('的')) continue
            if (GENERIC_OBJECT_PREFIX_RE.test(trimmedBefore)) continue
            if (UNCERTAINTY_OR_NEGATION_PREFIX_RE.test(trimmedBefore)) continue
            if (CONDITIONAL_OR_GUIDE_PREFIX_RE.test(trimmedBefore)) continue
            if (options.hasVisualEvidence === true && VISUAL_EVIDENCE_SENTENCE_RE.test(sentence)) continue
            if (/(?:查看|检查|调整|修改)了?$/.test(phrase) && DIRECT_PLAN_REVIEW_OBJECT_RE.test(trimmedAfter)) continue
            if (/切换到$/.test(phrase) && (DEVICE_SLOT_OR_MODE_AFTER_RE.test(trimmedAfter) || DEVICE_SLOT_OR_MODE_CONTEXT_RE.test(phrase))) continue
            return { flagged: true, rule: 'genericActionClaim', match: sanitizeMatchSnippet(phrase) }
        }
    }
    return null
}

function findSuccessConclusion(text) {
    for (const pattern of SUCCESS_CONCLUSION_PATTERNS) {
        pattern.lastIndex = 0
        let matched
        while ((matched = pattern.exec(text)) !== null) {
            const phrase = matched[0]
            const { clauseBefore, sentenceBefore, after } = getContextWindow(text, matched.index, phrase.length)
            const trimmedBefore = clauseBefore.trim()
            const trimmedSentenceBefore = sentenceBefore.trim()
            const trimmedAfter = after.trim()
            if (trimmedAfter.startsWith('的')) continue
            if (UNCERTAINTY_OR_NEGATION_PREFIX_RE.test(trimmedBefore)) continue
            if (WISH_OR_PROSPECT_PREFIX_RE.test(trimmedBefore) || WISH_OR_PROSPECT_PREFIX_RE.test(trimmedSentenceBefore)) continue
            if (CONDITIONAL_OR_GUIDE_PREFIX_RE.test(trimmedBefore)) continue
            if (!STRONG_SUCCESS_DECLARATION_RE.test(phrase) && TEMPORAL_AFTER_CONDITION_RE.test(trimmedAfter)) continue
            if (/切换到$/.test(phrase) && (DEVICE_SLOT_OR_MODE_AFTER_RE.test(trimmedAfter) || DEVICE_SLOT_OR_MODE_CONTEXT_RE.test(phrase))) continue
            return { flagged: true, rule: 'successConclusion', match: sanitizeMatchSnippet(phrase) }
        }
    }
    return null
}

export function inspectUnsupportedToolResultClaim(text, options = {}) {
    const value = sanitizeModelOutput(text, options)
    if (!value) return { flagged: false, rule: null, match: '' }
    const auditable = stripFencedCodeBlocks(value)
    if (!auditable.trim()) return { flagged: false, rule: null, match: '' }
    if (options.hasActualToolResults !== true) {
        const direct = findDirectExecutionClaim(auditable)
        if (direct) return direct
        const generic = findGenericActionClaim(auditable, options)
        if (generic) return generic
        const conclusion = findSuccessConclusion(auditable)
        if (conclusion) return conclusion
        return { flagged: false, rule: null, match: '' }
    }
    if (options.hasTaskCompletionEvidence === false) {
        const conclusion = findSuccessConclusion(auditable)
        if (conclusion) return conclusion
    }
    return { flagged: false, rule: null, match: '' }
}

export function hasUnsupportedToolResultClaim(text, options = {}) {
    return inspectUnsupportedToolResultClaim(text, options).flagged
}

export function formatUnsupportedToolClaimLogDetail(detail) {
    if (!detail || detail.flagged !== true || !detail.rule) return ''
    const snippet = sanitizeMatchSnippet(detail.match)
    return snippet ? `rule=${detail.rule} match=${JSON.stringify(snippet)}` : `rule=${detail.rule}`
}

export function shouldAuditUnsupportedToolClaim(instruction = '', options = {}) {
    if (options.hasActualToolResults === true) return true
    const value = String(instruction || '').trim()
    if (!value) return false
    const action = '(?:执行|运行|调用|查看|读取|检查|搜索|查询|安装|补全|补齐|修复|编译|构建|部署|发送|上传|保存|修改|调整|设置|切换|开启|关闭|重启|停止|下载|抓取|联网(?:查|搜|搜索|核查)?|处理)'
    const explicitDelegateRe = new RegExp(`(?:帮我|给我|请你?|麻烦(?:你)?|替我|为我|你帮我|你给我|你来|你去|能不能帮我|能否帮我|可以帮我).{0,24}${action}`, 'i')
    if (explicitDelegateRe.test(value)) return true
    const leadingImperativeRe = new RegExp(`^(?:请|麻烦|直接|现在|立刻|马上)?\\s*(?:(?:把|将)[^，,。！？!?；;\n]{1,24})?${action}`, 'i')
    if (leadingImperativeRe.test(value)) return true

    const selfNarrativePlan = /(?:我(?:设想|打算|准备|计划|刚才|刚刚|已经|正在|自己|这边|一会儿|等会)|流程是这样|步骤是这样)/i.test(value)
        || /(?:^|\n)\s*1\s*[.、)）][\s\S]{1,400}(?:^|\n)\s*2\s*[.、)）]/.test(value)
    if (selfNarrativePlan) return false

    const immediateCommandRe = new RegExp(`(?:^|[，,；;\n])\\s*(?:直接|现在|立刻|马上)(?:去|来)?[^，,。！？!?；;\n]{0,16}${action}`, 'i')
    if (immediateCommandRe.test(value)) return true
    const disposalCommandRe = new RegExp(`(?:把|将)[^，,。！？!?；;\n]{1,24}${action}(?!(?:的|到|好|完|过|下来|之后|后|之前|前))`, 'i')
    return disposalCommandRe.test(value)
}

const PROFILE_NOUN_SOURCE = '(?:个人档案|用户档案|用户画像|个人画像|长期档案|档案|画像|长期记忆)'
const PROFILE_STRONG_WRITE_ACTION_SOURCE = '(?:写入|写进|记入|记下|补充进|补充到|写到|存进|存到|同步到|保存到|归档到|加入到|更新到|修改到|修正到|纠正到|更新|修改|修正|纠正|补全|改好|更新完毕|修正完毕|修改完毕)'
const PROFILE_PERSIST_ACTION_SOURCE = '(?:记住|记录|记下|记入|写入|写进|同步|加入|保存|归档|更新|修改|修正|纠正|补全|改好|更新完毕|修正完毕|修改完毕)'
const PROFILE_CONTRAST_SPLIT_RE = /(?:但是|不过|然而|可是|但|却|只是)/
const PROFILE_HONEST_NEGATION_RE = /(?:尚未|还没|还没有|暂未|未能|未曾|并未|并没有|没有|没能|无法|不能|不会|不会自动|暂不|暂无|还未|没成功|尚未成功)[^。！？!?；;\n]{0,24}(?:执行|调用|写入|写进|更新|修改|修正|纠正|同步|保存|归档|记录|记住|记入|生效|落库)|(?:只|仅)在(?:当前)?(?:对话|回复|本次聊天)(?:里|中)(?:记住|记着|参考)/i
const PROFILE_CONDITIONAL_OFFER_RE = /(?:(?:如果|若|要是|假如|如)(?:你)?(?:发现|觉得|看到|以后|后续|还有|有|需要|想|想要|想让)|(?:随时|尽管|直接|可以|再|欢迎)(?:告诉我|跟我说|和我说|发给我|说一声|补充|指出)|(?:需要|想|想要|打算|准备)(?:补充|修改|更新|修正|调整|增删|改动|变动|更正)(?:的话|时|可以|就|请)?|(?:有|发现)(?:哪里|什么|任何)?(?:不对|过时|过期|变动|漏掉|遗漏|出入|需要(?:改|调整|补充|更新|修正|增删))|(?:告诉我|跟我说|说一声)[^。！？!?；;\n]{0,16}(?:我(?:就|再|会|可以|来)?(?:帮你|替你|为你)?|帮你|替你|为你)?(?:更新|修改|修正|纠正|记录|写入|同步|保存|补充|调整))/i
const PROFILE_STATIC_STATE_RE = new RegExp(`(?:目前|当前|现有|原本|先前|之前|此前|现在|系统里|数据库里|这份|以下是|以下为|下面(?:是|为)|你(?:目前|当前|现有)?的)[^。！？!?；;\\n]{0,24}(?:已|已经)?(?:记录|保存|归档|存有|存在|收录)[^。！？!?；;\\n]{0,24}${PROFILE_NOUN_SOURCE}|${PROFILE_NOUN_SOURCE}(?:里|中|内|当前|目前)?(?:目前|当前|现有|原本|先前|之前|此前)?(?:已经|已)?(?:记录|保存|归档|存有|收录)(?:着|了|的|有)`, 'i')
const PROFILE_STRONG_CLAIM_RULES = [
    {
        rule: 'profileImmediateUpdate',
        pattern: new RegExp(`(?:这就|马上|立刻|现在就|正在|先帮你|先替你|先为你)[^。！？!?；;\\n]{0,24}(?:(?:帮你|替你|为你|给你)[^。！？!?；;\\n]{0,16})?(?:(?:把|将|在)[^。！？!?；;\\n]{0,28})?${PROFILE_STRONG_WRITE_ACTION_SOURCE}[^。！？!?；;\\n]{0,32}${PROFILE_NOUN_SOURCE}|(?:这就|马上|立刻|现在就|正在|先帮你|先替你|先为你)[^。！？!?；;\\n]{0,24}(?:在|把|将)[^。！？!?；;\\n]{0,28}${PROFILE_NOUN_SOURCE}[^。！？!?；;\\n]{0,20}${PROFILE_PERSIST_ACTION_SOURCE}`, 'i')
    },
    {
        rule: 'profileCompletedWrite',
        pattern: new RegExp(`(?:已经|已|刚刚|刚才|成功)(?:为|帮|替|给)?(?:你)?[^。！？!?；;\\n]{0,20}(?:(?:把|将)[^。！？!?；;\\n]{0,28})?(?:写入|写进|记入|写到|存进|存到|补充进|补充到|同步到|保存到|归档到|更新到|修改到|修正到|纠正到|更新|修改|修正|纠正|补全|改好|更新完毕|修正完毕|修改完毕)[^。！？!?；;\\n]{0,32}${PROFILE_NOUN_SOURCE}|(?:已经|已|刚刚|刚才|成功)(?:为|帮|替|给)?(?:你)?[^。！？!?；;\\n]{0,20}(?:在|把|将)[^。！？!?；;\\n]{0,28}${PROFILE_NOUN_SOURCE}[^。！？!?；;\\n]{0,20}${PROFILE_PERSIST_ACTION_SOURCE}`, 'i')
    },
    {
        rule: 'profileSubjectUpdated',
        pattern: new RegExp(`${PROFILE_NOUN_SOURCE}(?:里|中|内|内容|记录)?[^。！？!?；;\\n]{0,16}(?:刚刚|刚才|成功|这就|马上|立刻)(?:被)?(?:同步|更新|修改|修正|纠正|写入|写进|保存|归档|补全|改好)|${PROFILE_NOUN_SOURCE}(?:里|中|内|内容|记录)?[^。！？!?；;\\n]{0,12}(?:已经|已)(?:被)?(?:替你|帮你|为你)?(?:同步更新|更新完毕|修正完毕|修改完毕|纠正|修正|改好|写入完成|同步完成)`, 'i')
    },
    {
        rule: 'profileUpdatedSnapshot',
        pattern: new RegExp(`(?:纠正|修正|修改|刚刚|刚才|最新)更新后的(?:最新)?(?:版本)?${PROFILE_NOUN_SOURCE}`, 'i')
    }
]
const PROFILE_LOOSE_CLAIM_PATTERN = /(?:已经|已|刚刚|刚才|成功|这就|马上|立刻|现在就|我会|我将)[^。！？!?；;\n]{0,24}(?:记住|记录|记下|写入|写进|同步|加入|保存|归档|更新|修改|修正|纠正)[^。！？!?；;\n]{0,48}(?:个人档案|用户档案|用户画像|个人画像|档案|画像|长期记忆)|(?:个人档案|用户档案|用户画像|个人画像|档案|画像|长期记忆)[^。！？!?；;\n]{0,24}(?:已|已经|刚刚|刚才|成功)?(?:更新|修改|修正|纠正|写入|写进|同步|保存|归档)|(?:这条|生日|偏好|信息)[^。！？!?；;\n]{0,24}(?:已经|已|刚刚|刚才|成功)?(?:记住|记录|写入|同步|归档|保存)/i

export function inspectUnsupportedUserProfileClaim(text, options = {}) {
    const value = sanitizeModelOutput(text, options)
    if (!value || options.hasSuccessfulProfileUpdate === true) {
        return { flagged: false, rule: null, match: '' }
    }
    const auditable = stripFencedCodeBlocks(value)
    if (!auditable.trim()) {
        return { flagged: false, rule: null, match: '' }
    }
    const strictAudit = options.shouldAuditProfileUpdate === true
    const sentences = auditable
        .split(/[。！？!?；;\n]+/)
        .map(part => part.trim())
        .filter(Boolean)
    for (const sentence of sentences) {
        const segments = sentence
            .split(PROFILE_CONTRAST_SPLIT_RE)
            .map(part => part.trim())
            .filter(Boolean)
        const sentenceIsConditionalOffer = PROFILE_CONDITIONAL_OFFER_RE.test(sentence)
        for (let i = 0; i < segments.length; i++) {
            const segment = segments[i]
            if (PROFILE_HONEST_NEGATION_RE.test(segment)) continue
            if (PROFILE_CONDITIONAL_OFFER_RE.test(segment)) continue
            if (sentenceIsConditionalOffer && i === 0) continue
            const isExplicitFreshWrite = /(?:刚刚|刚才|这就|马上|立刻|现在就|替你|帮你|为你|我(?:已经|已|刚|刚刚|刚才)|更新完毕|修正完毕|修改完毕|改好|纠正更新后|修正更新后|修改更新后)/i.test(segment)
            if (sentenceIsConditionalOffer && !isExplicitFreshWrite) continue
            if (!strictAudit && !isExplicitFreshWrite && PROFILE_STATIC_STATE_RE.test(segment)) continue
            for (const { rule, pattern } of PROFILE_STRONG_CLAIM_RULES) {
                const matched = segment.match(pattern)
                if (matched) {
                    return {
                        flagged: true,
                        rule,
                        match: sanitizeMatchSnippet(matched[0])
                    }
                }
            }
            if (strictAudit) {
                if (!isExplicitFreshWrite && PROFILE_STATIC_STATE_RE.test(segment)) continue
                const looseMatched = segment.match(PROFILE_LOOSE_CLAIM_PATTERN)
                if (looseMatched) {
                    return {
                        flagged: true,
                        rule: 'profileLooseClaim',
                        match: sanitizeMatchSnippet(looseMatched[0])
                    }
                }
            }
        }
    }
    return { flagged: false, rule: null, match: '' }
}

export function hasUnsupportedUserProfileClaim(text, options = {}) {
    return inspectUnsupportedUserProfileClaim(text, options).flagged
}

export function formatUnsupportedProfileClaimLogDetail(detail) {
    if (!detail || detail.flagged !== true || !detail.rule) return ''
    const snippet = sanitizeMatchSnippet(detail.match)
    return snippet ? `profile_rule=${detail.rule} profile_match=${JSON.stringify(snippet)}` : `profile_rule=${detail.rule}`
}

export function needsFinalAnswerRetry(text, options = {}) {
    const sanitized = sanitizeModelOutput(text, options)
    return !sanitized || isPlanOnlyResponse(sanitized)
}

export function buildFinalAnswerRetryInstruction(options = {}) {
    const unsupportedToolClaimDetail = options.unsupportedToolClaimDetail && typeof options.unsupportedToolClaimDetail === 'object'
        ? options.unsupportedToolClaimDetail
        : null
    const unsupportedToolGuidance = options.unsupportedToolClaim === true
        ? (unsupportedToolClaimDetail?.rule === 'directExecutionClaim'
            ? '不要以第一人称宣称自己执行、运行、查看、检查、修改或完成了系统或工具操作；如果只是点评用户提供的步骤、文本或方案，请明确改用建议或分析口吻表述。'
            : unsupportedToolClaimDetail?.rule === 'genericActionClaim' || unsupportedToolClaimDetail?.rule === 'successConclusion'
                ? '不要把尚未发生的步骤、假设条件或预测结果写成“已完成/已成功/已修改”的既成事实；如果是在讲解流程或给出操作建议，请明确使用“建议/预计/完成后再”等未完成表述。'
                : '')
        : ''
    const toolAudit = (options.hasActualToolResults === true
        ? '本轮确实执行过工具；只有原始上下文中由系统注入的工具结果区块才是真实工具结果。'
        : '本轮没有执行任何工具；不得声称刚刚查看了文件、运行了命令、搜索了网页或取得了新的工具结果。') + unsupportedToolGuidance
    const visualAudit = options.hasVisualEvidence === true
        ? '本轮包含图片或视觉摘要，可以描述图片中明确可见的终端、界面或文字状态，但必须使用“截图显示”“从图中看”“终端中可见”等限定；不得声称机器人或插件自己执行了图片中的命令，也不能把截图当作截图之外的实时状态、最终成功或后续结果。'
        : ''
    const webAudit = options.unsupportedWebClaim === true
        ? '上一条输出声称已经联网核查或引用了通报，但本轮没有任何真实网页工具结果；只能说明图片中的待核查说法，不能说已经证实、属实、虚假或经过核查。'
        : (options.lowEvidenceOverclaim === true || options.blockedResearchClaim === true)
            ? '本轮联网研究的可用证据不足；请只报告工具结果实际支持的内容，并明确区分事实、推测和无法核实之处。'
            : ''
    const profileAudit = options.unsupportedProfileClaim === true
        ? (options.shouldAuditProfileUpdate === true
            ? '上一条输出声称个人信息已经记住、写入或同步到个人档案，但本轮没有个人档案工具成功写入证据；必须明确说明本轮尚未写入或更新数据库，不能把模型自己的承诺当成写入结果。'
            : '上一条输出触发了个人档案写入声明校验，但本轮并没有执行个人档案写入工具。如果用户只是查看现有个人档案，请直接展示当前上下文中已提供的档案内容即可，不要使用“已更新/刚写入/这就帮你改到档案/更新后的最新档案”等宣称本轮发生了写入的措辞。')
        : ''
    const protocolAudit = options.leakedToolCallProtocol === true
        ? '上一条输出泄漏了内部工具调用协议；最终回复阶段禁止输出 function_calls、invoke、tool_name、tool_calls 或任何工具参数 JSON。'
        : ''
    const analysisAudit = options.leakedInternalAnalysis === true
        ? '上一条输出包含内部分析草稿或自我指令，不是面向用户的答复；不要复述、续写或解释草稿，直接依据当前用户请求和可用资料给出简洁结论。'
        : ''
    const issue = options.leakedToolCallProtocol === true
        ? '上一条输出是内部工具调用协议，不是可发送给用户的最终答复。'
        : options.unsupportedToolClaim === true
            ? '上一条输出声称完成了工具操作，但本轮没有对应的真实工具执行证据。'
            : options.unsupportedProfileClaim === true
                ? '上一条输出对个人档案写入状态的描述缺少成功写入证据。'
                : options.unsupportedWebClaim === true || options.lowEvidenceOverclaim === true || options.blockedResearchClaim === true
                    ? '上一条输出对联网研究结果的表述超出了本轮可用证据。'
                    : options.planOnlyResponse === true
                        ? '上一条输出只有行动计划，没有回答用户的问题。'
                        : options.emptyResponse === true
                            ? '上一条输出为空，未形成可发送的答复。'
                            : '上一条输出未通过最终回复校验，需要基于原始上下文重新直接回答。'
    const completionAudit = options.hasActualToolResults === true && options.hasTaskCompletionEvidence === false
        ? '虽然可能已有部分工具结果，但任务验证器尚未确认全部成功标准完成；可以描述已经取得的具体结果，不能扩大表述为任务完成、修复成功、部署成功或全部处理完毕。'
        : ''
    return `${issue}上一条异常输出本身不可信，不能把其中声称的工具调用或结果当作事实。${toolAudit}${visualAudit}${webAudit}${profileAudit}${completionAudit}${protocolAudit}${analysisAudit}请重新基于原始上下文直接回答用户的问题。不要输出 Thinking、Analysis、思考过程、工具规划或下一步计划；不要输出任何 function_calls、invoke、tool_name、tool_calls、参数 JSON 或其他内部工具协议；不要声称执行了尚未执行的工具。如果缺少完成请求所需的真实结果，请明确说明目前无法确认，不能猜测。`
}
