import { formatLogUrl, sanitizeLogText } from './plugin_logger.js'

export const MAX_MOBILE_PROCESS_STEPS = 48
const MAX_TITLE_CHARS = 180
const MAX_SUMMARY_CHARS = 320
const MAX_DETAIL_CHARS = 800
const MAX_ARGS_PREVIEW_CHARS = 600
const MAX_RESULT_PREVIEW_CHARS = 320

const ALLOWED_KINDS = new Set([
    'memory',
    'vision',
    'plan',
    'tool',
    'observer',
    'generation',
    'correction',
    'draw',
    'failover',
    'notice'
])

const ALLOWED_STATUSES = new Set([
    'running',
    'waiting_approval',
    'completed',
    'failed',
    'rejected',
    'timeout',
    'skipped',
    'info'
])

const ALLOWED_APPROVAL_STATUSES = new Set([
    'pending',
    'approved',
    'rejected',
    'timeout',
    'cancelled'
])

const ALLOWED_RISKS = new Set(['low', 'medium', 'high'])

function cleanText(value, maxChars) {
    if (value === null || value === undefined) return ''
    const raw = String(value).replace(/\r\n/g, '\n').replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g, '').trim()
    if (!raw) return ''
    const sanitized = sanitizeLogText(raw)
    if (sanitized.length <= maxChars) return sanitized
    return `${sanitized.slice(0, Math.max(1, maxChars - 1))}…`
}

function cleanSingleLine(value, maxChars) {
    return cleanText(String(value ?? '').replace(/\s+/g, ' '), maxChars)
}

function sanitizeNonNegativeInt(value) {
    if (value === null || value === undefined || value === '' || typeof value === 'boolean') return null
    const n = Number(value)
    return Number.isFinite(n) && n >= 0 && n <= Number.MAX_SAFE_INTEGER ? Math.trunc(n) : null
}

function sanitizeStepId(value, fallback) {
    const raw = typeof value === 'string' ? value.trim() : ''
    if (raw && raw.length <= 64 && /^[A-Za-z0-9_.:-]+$/.test(raw)) return raw
    return fallback
}

function formatStageLabel(stage = '') {
    const raw = String(stage || '').trim()
    if (!raw) return '模型调用'
    if (raw === 'mobile_chat') return '最终回复'
    if (raw === 'mobile_draw_only') return '仅绘图'
    if (raw === 'mobile_final_answer_correction') return '回复纠正'
    if (raw === 'mobile_tool_discovery' || raw === 'mobile_tool_discovery_fallback') return '工具发现'
    if (raw === 'mobile_tool_plan') return '第 1 轮规划'
    const planRound = /^mobile_tool_plan_r(\d+)$/.exec(raw)
    if (planRound) return `第 ${planRound[1]} 轮规划`
    const obsRound = /^mobile_agent_observer_r(\d+)$/.exec(raw)
    if (obsRound) return `第 ${obsRound[1]} 轮观察`
    if (raw.includes('safety')) return '内容安全审核'
    return raw.slice(0, 40)
}

function extractShortHostPath(rawUrl = '') {
    const formatted = formatLogUrl(String(rawUrl || '').trim())
    if (!formatted) return ''
    return formatted.replace(/^https?:\/\//i, '')
}

function formatArgsPreview(toolName, args = {}) {
    if (!args || typeof args !== 'object') return ''
    const safeObj = {}
    for (const [k, v] of Object.entries(args)) {
        if (v === undefined || v === null || v === '') continue
        if (k === 'url' && typeof v === 'string') {
            safeObj[k] = formatLogUrl(v)
        } else if (typeof v === 'string') {
            safeObj[k] = cleanText(v, 300)
        } else if (Array.isArray(v)) {
            safeObj[k] = v.slice(0, 8).map(item => (typeof item === 'string' ? cleanText(item, 180) : item))
        } else {
            safeObj[k] = v
        }
    }
    if (Object.keys(safeObj).length === 0) return ''
    try {
        return cleanText(JSON.stringify(safeObj, null, 2), MAX_ARGS_PREVIEW_CHARS)
    } catch {
        return ''
    }
}

export function buildMobileToolStepPresentation(toolName = '', args = {}, status = 'running', { autoFetch = false } = {}) {
    const name = String(toolName || 'tool').trim()
    const isActive = status === 'running'
    const isWaiting = status === 'waiting_approval'
    const isRejected = status === 'rejected'
    const isTimeout = status === 'timeout'
    const isFailed = status === 'failed'
    const isSkipped = status === 'skipped'

    const verb = (active, done) => {
        if (isWaiting) return `等待批准 · ${active}`
        if (isActive) return `正在${active}`
        if (isRejected) return `已拒绝 · ${active}`
        if (isTimeout) return `审批超时 · ${active}`
        if (isFailed) return `${active}失败`
        if (isSkipped) return `已跳过 · ${active}`
        return `已${done}`
    }

    let title = `${verb(`调用 ${name}`, `调用 ${name}`)}`
    if (name === 'web_search') {
        const queries = Array.isArray(args?.queries)
            ? args.queries.map(q => cleanSingleLine(q, 80)).filter(Boolean)
            : (args?.query ? [cleanSingleLine(args.query, 80)].filter(Boolean) : [])
        const target = queries.length > 1
            ? `“${queries[0]}”等 ${queries.length} 组关键词`
            : (queries[0] ? `“${queries[0]}”` : '网页信息')
        title = `${verb('搜索', '搜索')} ${target}`
    } else if (name === 'web_fetch') {
        const hostPath = extractShortHostPath(args?.url || '')
        const suffix = autoFetch ? '（自动阅读）' : (Number(args?.offset) > 0 ? ` (offset=${Math.floor(Number(args.offset))})` : '')
        const target = hostPath || '网页正文'
        title = `${verb('抓取', '抓取')} ${target}${suffix}`
    } else if (name === 'weather') {
        const loc = cleanSingleLine(args?.location || args?.city || args?.query || '', 48)
        title = `${verb('查询天气', '查询天气')}${loc ? ` · ${loc}` : ''}`
    } else if (name === 'memory_search') {
        const q = cleanSingleLine(args?.query || '', 72)
        title = `${verb('检索记忆', '检索记忆')}${q ? ` “${q}”` : ''}`
    } else if (name === 'user_profile_update') {
        title = `${verb('更新个人档案', '更新个人档案')}`
    } else if (name === 'draw_image') {
        const promptPreview = cleanSingleLine(args?.prompt || '', 72)
        title = `${verb('生成图片', '生成图片')}${promptPreview ? ` · ${promptPreview}` : ''}`
    } else if (name === 'system_info') {
        title = `${verb('读取服务器信息', '读取服务器信息')}`
    } else if (name === 'shell_exec') {
        const cmd = cleanSingleLine(args?.command || '', 96)
        title = `${verb('运行命令', '运行')} ${cmd || 'shell_exec'}`
    } else if (name === 'shell_session') {
        const action = cleanSingleLine(args?.action || 'status', 24)
        const input = cleanSingleLine(args?.input || '', 72)
        title = `${verb('操作终端会话', '操作终端会话')} [${action}]${input ? ` ${input}` : ''}`
    } else if (name === 'workspace_list' || name === 'workspace_survey') {
        const target = cleanSingleLine(args?.path || '.', 80)
        title = `${verb('浏览目录', '浏览目录')} ${target}`
    } else if (name === 'workspace_search') {
        const q = cleanSingleLine(args?.query || args?.pattern || '', 72)
        const target = cleanSingleLine(args?.path || '', 48)
        title = `${verb('搜索代码', '在工作区搜索')}${target ? ` ${target}` : ''}${q ? ` “${q}”` : ''}`
    } else if (name === 'workspace_read') {
        const target = cleanSingleLine(args?.path || '', 88)
        const range = Number(args?.start_line) > 0 ? `:${Math.floor(Number(args.start_line))}` : ''
        title = `${verb('读取文件', '读取')} ${target || '工作区文件'}${range}`
    } else if (name === 'workspace_patch') {
        const target = cleanSingleLine(args?.path || '', 88)
        title = `${verb('修改文件', '修改')} ${target || '工作区文件'}`
    } else if (name === 'workspace_verify') {
        const target = cleanSingleLine(args?.path || args?.command || '.', 88)
        title = `${verb('校验代码', '校验')} ${target}`
    } else if (name === 'config_manage') {
        const action = cleanSingleLine(args?.action || args?.operation || 'read', 24)
        const target = cleanSingleLine(args?.path || args?.key_path || '', 72)
        title = `${verb('管理配置', '管理配置')} [${action}]${target ? ` ${target}` : ''}`
    }

    return {
        title: cleanSingleLine(title, MAX_TITLE_CHARS),
        argsPreview: formatArgsPreview(name, args)
    }
}

export function buildMobileToolResultSummary(toolName = '', execution = {}) {
    const name = String(toolName || '')
    const result = execution?.result || {}
    const data = result?.data && typeof result.data === 'object' ? result.data : {}
    const protocol = execution?.protocol || {}

    if (protocol?.facts?.userRejected === true) {
        const decision = protocol.facts.approvalDecision
        if (decision === 'timeout') return '管理员 180s 未响应，操作未执行'
        return '管理员已拒绝该操作'
    }
    if (result?.success === false || protocol?.ok === false) {
        const err = cleanSingleLine(result?.error || protocol?.error || '执行失败', 160)
        return err || '执行失败'
    }
    if (name === 'web_search') {
        const list = Array.isArray(data) ? data : (Array.isArray(data.results) ? data.results : [])
        const targets = Array.isArray(data.targets) ? data.targets : []
        const total = list.length || targets.reduce((sum, t) => sum + (Array.isArray(t?.results) ? t.results.length : 0), 0)
        return total > 0 ? `返回 ${total} 条结果` : '未命中直接结果'
    }
    if (name === 'web_fetch') {
        const chars = Number(data?.returnedChars || data?.content?.length || execution?.formattedResult?.length || 0)
        const method = data?.fetchMethod ? ` · ${data.fetchMethod}` : ''
        return chars > 0 ? `已提取 ${chars} 字${method}` : '已抓取正文'
    }
    if (name === 'shell_exec' || name === 'shell_session') {
        const code = data?.exitCode ?? data?.code
        const chars = String(data?.stdout || data?.output || '').length
        const exitLabel = code !== undefined && code !== null ? `exit=${code}` : ''
        const outLabel = chars > 0 ? `${chars} 字输出` : ''
        return [exitLabel, outLabel].filter(Boolean).join(' · ') || '命令执行完成'
    }
    if (name === 'draw_image') {
        return '图片已生成'
    }
    if (name === 'user_profile_update') {
        return '个人档案已更新'
    }
    const summary = cleanSingleLine(protocol?.summary || data?.summary || '', 160)
    if (summary) return summary
    const formattedLen = String(execution?.formattedResult || '').trim().length
    return formattedLen > 0 ? `返回 ${formattedLen} 字` : '执行完成'
}

export function buildMobileFailoverStep(event = {}) {
    const stageLabel = formatStageLabel(event.stage)
    const fromLabel = [event.fromProvider, event.fromModel].filter(Boolean).join('/') || '当前模型'
    const toLabel = [event.toProvider, event.toModel].filter(Boolean).join('/') || '下一候选'
    const reason = cleanSingleLine(event.reason || (event.httpStatus ? `HTTP ${event.httpStatus}` : '模型切换'), 100)
    const statusTag = event.httpStatus ? `HTTP ${event.httpStatus}` : ''
    const reasonSummary = statusTag && !reason.includes(statusTag) ? `${statusTag} · ${reason}` : reason
    return {
        kind: 'failover',
        status: 'info',
        title: `模型切换（${stageLabel}）· ${fromLabel} → ${toLabel}`,
        summary: reasonSummary,
        detail: cleanText(
            `阶段：${stageLabel}\n原候选：${fromLabel}\n目标候选：${toLabel}\n原因：${reasonSummary}${event.scope === 'provider' ? '\n策略：供应商级异常，优先跨供应商降级' : ''}`,
            MAX_DETAIL_CHARS
        ),
        elapsed_ms: sanitizeNonNegativeInt(event.elapsedMs)
    }
}


export function formatMobileMemoryHitsDetail(hits = []) {
    if (!Array.isArray(hits) || hits.length === 0) return ''
    const lines = []
    for (let i = 0; i < hits.length && lines.length < 6; i++) {
        const hit = hits[i]
        if (!hit || typeof hit !== 'object') continue
        const label = cleanSingleLine(hit.label || hit.metadata?.source || '记忆', 36)
        const rawTime = String(hit.metadata?.date_str || hit.metadata?.created_at || '').trim()
        const dateTag = rawTime ? rawTime.slice(0, 16) : ''
        const snippet = cleanSingleLine(hit.text || '', 96)
        const head = [label, dateTag].filter(Boolean).join(' · ')
        lines.push(`${lines.length + 1}. [${head}] ${snippet}`)
    }
    return cleanText(lines.join('\n'), MAX_DETAIL_CHARS)
}

export function formatCorrectionCategoriesLabel(categories = []) {
    const labelMap = {
        empty: '空回复',
        plan_only: '仅返回行动计划',
        tool_protocol: '内部工具协议泄露',
        internal_analysis: '内部思考草稿泄露',
        unsupported_tool_claim: '未经工具佐证的执行宣称',
        unsupported_profile_claim: '未写入个人档案却声称已更新',
        web_evidence: '联网证据核验不充分'
    }
    const labels = (Array.isArray(categories) ? categories : [])
        .map(cat => labelMap[cat] || String(cat || '').trim())
        .filter(Boolean)
    return labels.join('、') || '输出校验未通过'
}

export function formatMobileModelGroupLabel(group = '') {
    const raw = String(group || '').trim().toLowerCase()
    if (!raw) return '默认模型组'
    if (raw === 'flash') return 'Flash'
    if (raw === 'pro') return 'Pro'
    if (raw === 'ultra') return 'Ultra'
    return raw.slice(0, 32)
}

export function sanitizeMobileProcessSteps(rawSteps = []) {
    if (!Array.isArray(rawSteps) || rawSteps.length === 0) return []
    const cleaned = []
    for (let index = 0; index < rawSteps.length && cleaned.length < MAX_MOBILE_PROCESS_STEPS; index++) {
        const item = rawSteps[index]
        if (!item || typeof item !== 'object') continue
        const kind = ALLOWED_KINDS.has(item.kind) ? item.kind : 'notice'
        const status = ALLOWED_STATUSES.has(item.status) ? item.status : 'info'
        const title = cleanSingleLine(item.title || '', MAX_TITLE_CHARS)
        if (!title) continue
        const id = sanitizeStepId(item.id, `step_${cleaned.length + 1}`)
        const round = sanitizeNonNegativeInt(item.round)
        const tool = typeof item.tool === 'string' && item.tool.trim()
            ? cleanSingleLine(item.tool.trim(), 48)
            : ''
        const summary = cleanSingleLine(item.summary || '', MAX_SUMMARY_CHARS)
        const detail = cleanText(item.detail || '', MAX_DETAIL_CHARS)
        const argsPreview = cleanText(item.args_preview ?? item.argsPreview ?? '', MAX_ARGS_PREVIEW_CHARS)
        const resultPreview = cleanText(item.result_preview ?? item.resultPreview ?? '', MAX_RESULT_PREVIEW_CHARS)
        const elapsedMs = sanitizeNonNegativeInt(item.elapsed_ms ?? item.elapsedMs)
        const approvalStatusRaw = String(item.approval_status ?? item.approvalStatus ?? '').trim().toLowerCase()
        const approvalStatus = ALLOWED_APPROVAL_STATUSES.has(approvalStatusRaw) ? approvalStatusRaw : ''
        const approvalRiskRaw = String(item.approval_risk ?? item.approvalRisk ?? '').trim().toLowerCase()
        const approvalRisk = ALLOWED_RISKS.has(approvalRiskRaw) ? approvalRiskRaw : ''
        const approvalWaitMs = sanitizeNonNegativeInt(item.approval_wait_ms ?? item.approvalWaitMs)
        const approvalId = typeof (item.approval_id ?? item.approvalId) === 'string'
            ? cleanSingleLine(item.approval_id ?? item.approvalId, 64)
            : ''
        const tsMs = sanitizeNonNegativeInt(item.ts_ms ?? item.tsMs)

        cleaned.push({
            id,
            kind,
            status,
            ...(round !== null && round > 0 ? { round } : {}),
            ...(tool ? { tool } : {}),
            title,
            ...(summary ? { summary } : {}),
            ...(detail ? { detail } : {}),
            ...(argsPreview ? { args_preview: argsPreview } : {}),
            ...(resultPreview ? { result_preview: resultPreview } : {}),
            ...(elapsedMs !== null ? { elapsed_ms: elapsedMs } : {}),
            ...(approvalStatus ? { approval_status: approvalStatus } : {}),
            ...(approvalRisk ? { approval_risk: approvalRisk } : {}),
            ...(approvalWaitMs !== null ? { approval_wait_ms: approvalWaitMs } : {}),
            ...(approvalId ? { approval_id: approvalId } : {}),
            ...(tsMs !== null ? { ts_ms: tsMs } : {})
        })
    }
    return cleaned
}

export function createMobileProcessTracer({ onStep } = {}) {
    const steps = []
    const stepIndexById = new Map()
    let seq = 0

    const upsert = rawStep => {
        if (!rawStep || typeof rawStep !== 'object') return null
        const id = sanitizeStepId(rawStep.id, `p_${++seq}`)
        const normalized = sanitizeMobileProcessSteps([{ ...rawStep, id, ts_ms: rawStep.ts_ms ?? Date.now() }])[0]
        if (!normalized) return null

        const existingIndex = stepIndexById.get(normalized.id)
        let action = 'append'
        if (existingIndex !== undefined) {
            steps[existingIndex] = { ...steps[existingIndex], ...normalized }
            action = 'update'
        } else {
            if (steps.length >= MAX_MOBILE_PROCESS_STEPS) {
                return null
            }
            stepIndexById.set(normalized.id, steps.length)
            steps.push(normalized)
        }
        const savedStep = steps[stepIndexById.get(normalized.id)]
        if (typeof onStep === 'function') {
            try { onStep(savedStep, action) } catch { /* ignore sink errors */ }
        }
        return savedStep
    }

    return {
        upsert,
        snapshot() {
            return sanitizeMobileProcessSteps(steps)
        },
        size() {
            return steps.length
        }
    }
}
