export function normalizeAgentPlan(plan = {}) {
    const rawKind = String(plan.task_kind || '').trim().toLowerCase()
    const taskKind = /^(?:multi[_\s-]?step|多步)$/.test(rawKind) ? 'multi_step' : 'single_step'
    const rawCriteria = Array.isArray(plan.success_criteria)
        ? plan.success_criteria
        : (plan.success_criteria ? [plan.success_criteria] : [])
    const successCriteria = rawCriteria
        .map(item => String(item || '').trim())
        .filter(Boolean)
        .slice(0, 6)
    const followupValue = String(plan.requires_followup_check ?? '').trim().toLowerCase()
    const requiresFollowupCheck = plan.requires_followup_check === true
        || ['true', 'yes', '1', '是', '需要'].includes(followupValue)
        || taskKind === 'multi_step'
    return { taskKind, successCriteria, requiresFollowupCheck }
}

export function decideAgentContinuation(options = {}) {
    const completionStatus = String(options.completionStatus || '').trim().toLowerCase()
    if (completionStatus === 'waiting') return { shouldContinue: false, reason: '等待用户确认或补充信息' }
    if (completionStatus === 'blocked') return { shouldContinue: false, reason: '观察器判断任务已阻塞' }

    const observerRequestsContinuation = completionStatus === 'continue'
    const planRequestsContinuation = options.planRequiresFollowup === true
    const heuristicRequestsContinuation = options.heuristicRequestsContinuation === true
    const executedCount = Math.max(0, Number(options.executedCount) || 0)
    const observationCount = Math.max(0, Number(options.observationCount) || 0)

    if (observerRequestsContinuation) {
        return {
            shouldContinue: true,
            reason: executedCount > 0 ? '观察器判断还需补充工具结果' : '工具失败但观察器建议调整方案重试'
        }
    }
    if (completionStatus === 'ready' && !planRequestsContinuation) {
        return { shouldContinue: false, reason: '观察器判断现有结果已足够' }
    }
    if (observationCount === 0) {
        return { shouldContinue: false, reason: '本轮没有可供继续规划的工具观察' }
    }
    if (planRequestsContinuation) return { shouldContinue: true, reason: '原始计划要求执行后验证目标是否完成' }
    if (heuristicRequestsContinuation) return { shouldContinue: true, reason: '任务文本和工具结果显示可能需要后续步骤' }
    return { shouldContinue: false, reason: '没有继续调用工具的充分依据' }
}

const RISK_RANK = { low: 0, medium: 1, high: 2 }

const SMARTCTL_NO_ARG_LONG = new Set([
    '--scan', '--scan-open', '--info', '--health', '--capabilities', '--attributes',
    '--all', '--xall', '--json', '--version', '--help', '--identify', '--devstat'
])
const SMARTCTL_VALUE_LONG = new Set([
    '--log', '--device', '--nocheck', '--format', '--quietmode',
    '--vendorattribute', '--get', '--json', '--tolerance'
])
const SMARTCTL_READ_LONG = new Set([
    '--scan', '--scan-open', '--info', '--health', '--capabilities', '--attributes',
    '--all', '--xall', '--version', '--help', '--identify', '--devstat', '--log', '--get'
])
const SMARTCTL_NO_ARG_SHORT = new Set(['a', 'A', 'c', 'H', 'i', 'I', 'j', 'V', 'x', 'h'])
const SMARTCTL_VALUE_SHORT = new Set(['d', 'l', 'n', 'f', 'q', 'v', 'g', 'T'])
const SMARTCTL_READ_SHORT = new Set(['a', 'A', 'c', 'H', 'i', 'I', 'V', 'x', 'h', 'l', 'g'])
const NVME_READ_SUBCOMMANDS = new Set([
    'list', 'list-subsys', 'id-ctrl', 'id-ns', 'smart-log', 'smart-log-add',
    'error-log', 'fw-log', 'show-regs', 'version'
])
const SENSORS_NO_ARG_FLAGS = new Set([
    '-f', '--fahrenheit', '-A', '--no-adapter', '-u', '-j', '-v', '--version', '-h', '--help', '--bus-list'
])

function tokenizeSimpleShellSegment(segment = '') {
    const text = String(segment || '').trim()
    if (!text || /[\r\n\0`$<>&|;]/.test(text)) return null
    const tokens = []
    let current = ''
    let quote = ''
    for (let i = 0; i < text.length; i++) {
        const ch = text[i]
        if (quote) {
            if (ch === '\\' && quote === '"') return null
            if (ch === quote) {
                quote = ''
            } else {
                current += ch
            }
            continue
        }
        if (ch === '\\') return null
        if (ch === '"' || ch === "'") {
            quote = ch
            continue
        }
        if (/\s/.test(ch)) {
            if (current) {
                tokens.push(current)
                current = ''
            }
            continue
        }
        current += ch
    }
    if (quote) return null
    if (current) tokens.push(current)
    return tokens.length > 0 ? tokens : null
}

function isSafeDevPath(value = '') {
    return /^\/dev\/[A-Za-z0-9._\/-]+$/.test(value) && !value.includes('..')
}

function isReadOnlyHardwareDiagnosticSegment(segment = '') {
    const tokens = tokenizeSimpleShellSegment(segment)
    if (!tokens || tokens.length === 0) return false
    let index = 0
    while (index < tokens.length) {
        const token = tokens[index]
        if (token === 'sudo') {
            index += 1
            if (tokens[index] === '-n') index += 1
            if (tokens[index] === '--') index += 1
            continue
        }
        if (token === 'env') {
            index += 1
            while (index < tokens.length && /^(?:LC_ALL|LANG|TZ)=[A-Za-z0-9._\/@:+-]+$/.test(tokens[index])) {
                index += 1
            }
            continue
        }
        if (/^(?:LC_ALL|LANG|TZ)=[A-Za-z0-9._\/@:+-]+$/.test(token)) {
            index += 1
            continue
        }
        break
    }
    if (index >= tokens.length) return false
    const command = tokens[index].replace(/^(?:\/usr)?\/s?bin\//, '').toLowerCase()
    const args = tokens.slice(index + 1)

    if (command === 'sensors') {
        for (const arg of args) {
            if (arg === '-s' || arg === '--set') return false
            if (arg.startsWith('-')) {
                if (!SENSORS_NO_ARG_FLAGS.has(arg)) return false
            } else if (!/^[A-Za-z0-9_.*-]+$/.test(arg)) {
                return false
            }
        }
        return true
    }

    if (command === 'nvme') {
        if (args.length === 0) return false
        const sub = args[0].toLowerCase()
        if (!NVME_READ_SUBCOMMANDS.has(sub)) return false
        for (let i = 1; i < args.length; i++) {
            const arg = args[i]
            if (arg === '-b' || arg === '--raw-binary' || arg === '--output-file' || arg.startsWith('--output-file=')) {
                return false
            }
            if (arg === '-H' || arg === '--human-readable' || arg === '-v' || arg === '--verbose'
                || arg === '-x' || arg === '--retain-async-event' || arg === '-h' || arg === '--help') {
                continue
            }
            if (arg === '-o' || arg === '--output-format') {
                const val = args[++i]
                if (!val || !/^(?:normal|json)$/i.test(val)) return false
                continue
            }
            if (arg.startsWith('--output-format=')) {
                const val = arg.slice('--output-format='.length)
                if (!/^(?:normal|json)$/i.test(val)) return false
                continue
            }
            if (arg === '-n' || arg === '--namespace-id' || arg === '-e' || arg === '--log-entries') {
                const val = args[++i]
                if (!val || !/^(?:0x[0-9a-f]+|\d+)$/i.test(val)) return false
                continue
            }
            if (/^--(?:namespace-id|log-entries)=(?:0x[0-9a-f]+|\d+)$/i.test(arg)) {
                continue
            }
            if (arg.startsWith('-')) return false
            if (!isSafeDevPath(arg)) return false
        }
        return true
    }

    if (command === 'smartctl') {
        if (args.length === 0) return false
        let hasReadFlag = false
        for (let i = 0; i < args.length; i++) {
            const arg = args[i]
            if (arg.startsWith('--')) {
                const eqIndex = arg.indexOf('=')
                if (eqIndex > 0) {
                    const flag = arg.slice(0, eqIndex)
                    const val = arg.slice(eqIndex + 1)
                    if (!SMARTCTL_VALUE_LONG.has(flag) || !val || !/^[A-Za-z0-9_,.:+-]+$/.test(val)) return false
                    if (SMARTCTL_READ_LONG.has(flag)) hasReadFlag = true
                } else if (SMARTCTL_NO_ARG_LONG.has(arg)) {
                    if (SMARTCTL_READ_LONG.has(arg)) hasReadFlag = true
                } else if (SMARTCTL_VALUE_LONG.has(arg)) {
                    const val = args[++i]
                    if (!val || !/^[A-Za-z0-9_,.:+-]+$/.test(val)) return false
                    if (SMARTCTL_READ_LONG.has(arg)) hasReadFlag = true
                } else {
                    return false
                }
                continue
            }
            if (arg.startsWith('-') && arg.length > 1) {
                const flags = arg.slice(1)
                for (let j = 0; j < flags.length; j++) {
                    const ch = flags[j]
                    if (SMARTCTL_NO_ARG_SHORT.has(ch)) {
                        if (SMARTCTL_READ_SHORT.has(ch)) hasReadFlag = true
                    } else if (SMARTCTL_VALUE_SHORT.has(ch)) {
                        const inlineVal = flags.slice(j + 1)
                        const val = inlineVal || args[++i]
                        if (!val || !/^[A-Za-z0-9_,.:+-]+$/.test(val)) return false
                        if (SMARTCTL_READ_SHORT.has(ch)) hasReadFlag = true
                        break
                    } else {
                        return false
                    }
                }
                continue
            }
            if (!isSafeDevPath(arg)) return false
        }
        return hasReadFlag
    }

    return false
}

function classifyShellCommandRisk(command = '') {
    const value = String(command || '').trim()
    if (!value) return 'high'
    const riskValue = value.replace(
        /(^|[;&|]\s*)((?:(?:sudo|command|nohup)\s+)*(?:env\s+(?:\w+=\S+\s+)*)?)(?:\/[A-Za-z0-9._+-]+)+\/(?=[A-Za-z0-9._+-]+(?:\s|$))/g,
        '$1$2'
    )
    const dynamicShellPatterns = [
        /(?:^|[;&|]\s*)(?:(?:sudo|command|nohup)\s+)*(?:env\s+(?:\w+=\S+\s+)*)?(?:bash|sh|zsh|dash|fish|ksh)\s+(?:-[^\s]*c\b|[^;&|\s]+(?:\s|$))/i,
        /(?:^|[;&|]\s*)(?:(?:sudo|command|nohup)\s+)*(?:env\s+(?:\w+=\S+\s+)*)?(?:python(?:\d+(?:\.\d+)*)?|node|ruby|perl|php)\s+-(?:c|e)\b/i,
        /(?:^|[;&|]\s*)(?:(?:sudo|env)\s+)*(?:eval|source|\.)\s+/i,
        /\|\s*(?:(?:sudo|env)\s+)*(?:bash|sh|zsh|dash|fish|ksh)(?:\s|$)/i,
        /\|\s*(?:(?:sudo|env)\s+)*(?:python(?:\d+(?:\.\d+)*)?|node|ruby|perl|php)\s+-(?:c|e)\b/i,
        /(?:^|[;&|]\s*)xargs\b[^;&|]*(?:bash|sh|zsh|dash|fish|ksh)\b/i,
        /\$\(|`|<\(|>\(/,
        /(?:^|[;&|]\s*)\$\{?[A-Za-z_][A-Za-z0-9_]*\}?\b/
    ]
    if (dynamicShellPatterns.some(pattern => pattern.test(riskValue))) return 'high'
    if (/(?:^|[;&|]\s*)(?:(?:sudo|env)\s+)*(?:rm|rmdir|shred|mkfs|fdisk|parted|dd|reboot|shutdown|poweroff|halt|kill|pkill|killall)\b/i.test(riskValue)) return 'high'
    if (/(?:^|\s)(?:git\s+(?:reset\s+--hard|clean\s+-|push\s+--force)|chmod\s+-R|chown\s+-R)\b/i.test(riskValue)) return 'high'
    if (/(?:>>?|\b(?:mv|cp|touch|mkdir|install|tee|truncate|sed\s+-i|perl\s+-i|git\s+(?:pull|merge|rebase|checkout|switch|commit|push)|npm\s+(?:install|update)|pnpm\s+(?:install|update)|yarn\s+(?:install|upgrade)|systemctl\s+(?:start|stop|restart|enable|disable))\b)/i.test(riskValue)) return 'medium'

    const segments = riskValue
        .split(/(?:&&|\|\||[;|])/)
        .map(item => item.trim())
        .filter(Boolean)
    const readOnly = /^(?:(?:sudo|env)\s+)*(?:(?:\/usr)?\/bin\/)?(?:pwd|ls|find|rg|grep|cat|head|tail|less|more|stat|file|wc|du|df|free|uname|hostname|hostnamectl|whoami|id|echo|printf|which|whereis|type|realpath|readlink|date|uptime|fastfetch|neofetch|inxi|lscpu|lspci|lsusb|lsblk|blkid|loginctl|timedatectl|locale|localectl|ps|pgrep|ip|ss|netstat|lsof|jq|yq|awk|sed\b(?!.*\s-i)|git\s+(?:status|log|diff|show|branch|rev-parse|remote|ls-files|grep)|npm\s+(?:list|view)|pnpm\s+list|yarn\s+list)\b/i
    return segments.length > 0 && segments.every(segment => readOnly.test(segment) || isReadOnlyHardwareDiagnosticSegment(segment)) ? 'low' : 'medium'
}

export function classifyToolCallRisk(call = {}) {
    const name = String(call?.name || '')
    const args = call?.args || {}
    if (name === 'shell_exec') return classifyShellCommandRisk(args.command)
    if (name === 'shell_session') {
        const action = String(args.action || '').toLowerCase()
        if (action === 'send' && args.enter !== false) return classifyShellCommandRisk(args.input)
        return ['restart', 'close', 'interrupt'].includes(action) ? 'medium' : 'low'
    }
    if (name === 'config_manage') return args.action === 'update' ? 'medium' : 'low'
    if (name === 'workspace_patch') return 'medium'
    if (['workspace_list', 'workspace_survey', 'workspace_search', 'workspace_read', 'workspace_verify'].includes(name)) return 'low'
    if (['group_leave', 'group_kick', 'group_whole_mute', 'group_mute'].includes(name)) return 'high'
    if (name === 'group_request_handle') return 'medium'
    if (['group_send_message', 'group_set_card', 'group_set_title', 'group_essence', 'file_send', 'file_download', 'group_file_download', 'user_profile_update'].includes(name)) return 'medium'
    return 'low'
}

export function classifyAgentRisk(toolCalls = []) {
    return (toolCalls || []).reduce((highest, call) => {
        const current = classifyToolCallRisk(call)
        return RISK_RANK[current] > RISK_RANK[highest] ? current : highest
    }, 'low')
}

export function summarizeDeterministicAgentRound(observations = [], plan = {}) {
    if (!Array.isArray(observations) || observations.length === 0) return null
    const protocolDecision = deterministicToolDecision(observations.map(item => item?.protocol).filter(Boolean))
    if (protocolDecision) return protocolDecision
    const explicitTaskKind = String(plan?.task_kind || '').trim().toLowerCase()
    const planMetadata = normalizeAgentPlan(plan)
    const completeReadOnlyShellRound = observations.every(item => item?.tool === 'shell_exec'
        && item?.status === 'ok'
        && item?.protocol?.ok === true
        && classifyToolCallRisk({ name: item.tool, args: item.args }) === 'low'
        && item?.data?.success === true
        && item?.data?.code === 0
        && item?.data?.timedOut !== true
        && item?.data?.paging?.hasMore !== true
        && Boolean(String(item?.data?.stdout || item?.data?.stderr || '').trim()))
    if (observations.length === 1
        && /^(?:single[_\s-]?step|单步)$/.test(explicitTaskKind)
        && !planMetadata.requiresFollowupCheck
        && completeReadOnlyShellRound) {
        return {
            summary: '单步只读 Shell 查询已成功，完整输出已提供，且计划未要求额外复核。',
            lastObservation: observations.map(item => item.protocol?.summary || `${item.tool} 调用成功`).join('；').slice(0, 1600),
            completionStatus: 'ready',
            nextHint: ''
        }
    }
    if (!observations.every(item => item?.tool === 'config_manage')) return null

    const failed = observations.find(item => item.status !== 'ok' || item.data?.ok === false)
    if (failed) {
        const reason = failed.data?.error || failed.text || '结构化配置操作失败'
        return {
            summary: '结构化配置任务未完成。',
            lastObservation: String(reason).slice(0, 1600),
            completionStatus: failed.data?.recoverable === true ? 'continue' : 'blocked',
            nextHint: failed.data?.recoverable === true ? '根据错误修正配置路径或参数后重试。' : ''
        }
    }

    const unverifiedUpdate = observations.find(item => item.args?.action === 'update' && item.data?.verified !== true)
    if (unverifiedUpdate) {
        return {
            summary: '配置已尝试更新，但确定性校验尚未通过。',
            lastObservation: '配置工具没有返回 verified=true。',
            completionStatus: 'continue',
            nextHint: '调用 config_manage 的 validate/get 操作确认目标值和文件语法。'
        }
    }

    const changed = observations.some(item => item.data?.changed === true)
    return {
        summary: changed ? '结构化配置操作已完成并通过重新解析校验。' : '结构化配置读取或校验已完成。',
        lastObservation: observations.map(item => item.data?.summary || `${item.args?.action || '操作'}成功`).join('；').slice(0, 1600),
        completionStatus: 'ready',
        nextHint: ''
    }
}
import { deterministicToolDecision } from './tool_result.js'
