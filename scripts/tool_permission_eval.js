const capturedLogs = []
globalThis.logger = Object.fromEntries(['info', 'warn', 'error', 'debug'].map(level => [level, (...args) => capturedLogs.push(`${level} ${args.map(String).join(' ')}`)]))
globalThis.Config = globalThis.Config || {}
const { toolRegistry } = await import('../tools/index.js')
const { filterToolCallsByIntent } = await import('../utils/tool_intent.js')

const failures = []
let passed = 0

function check(name, condition, detail = '') {
    if (condition) {
        passed++
        console.log(`PASS ${name}`)
        return
    }
    failures.push({ name, detail })
    console.error(`FAIL ${name}${detail ? `: ${detail}` : ''}`)
}

const masterArgs = {
    system_info: {},
    file_send: { path: '/tmp/not-used-by-permission-test' },
    file_download: {},
    group_file_list: {},
    group_file_download: {},
    group_send_message: { message: '权限测试' },
    group_leave: { target: '权限测试群' },
    shell_exec: { command: 'true' },
    config_manage: { action: 'read', path: '/tmp/not-used-by-permission-test.yml' },
    workspace_list: { path: '/tmp/not-used-by-permission-test' },
    workspace_survey: { path: '/tmp/not-used-by-permission-test' },
    workspace_search: { path: '/tmp/not-used-by-permission-test', query: 'x', mode: 'filename' },
    workspace_read: { path: '/tmp/not-used-by-permission-test' },
    workspace_patch: { path: '/tmp/not-used-by-permission-test', old_text: 'x', new_text: 'y' },
    workspace_verify: { path: '/tmp/not-used-by-permission-test' },
    shell_session: { action: 'status' },
    web_fetch: { url: 'https://example.com' },
    qq_user_lookup: { user_id: '114514' }
}

const masterTools = toolRegistry.getToolNames().filter(name => toolRegistry.get(name)?.permission === 'master')
check('主人专用工具清单完整', masterTools.length === Object.keys(masterArgs).length, `${masterTools.length} registered vs ${Object.keys(masterArgs).length} fixtures`)
check('非主人候选过滤移除主人专用工具', toolRegistry.getToolsForActor([...masterTools, 'weather'], false).join(',') === 'weather')
check('主人候选保留主人专用工具', toolRegistry.getToolsForActor(masterTools, true).length === masterTools.length)

for (const name of masterTools) {
    const result = await toolRegistry.execute(name, masterArgs[name], false, { userId: 'not-master' })
    check(`非主人执行 ${name} 被硬拦截`, result?.success === false && /权限不足/.test(String(result.error || '')), JSON.stringify(result))
}

check('公开工具不标记为主人专用', ['web_search', 'weather', 'draw_image', 'memory_search', 'group_chat_context'].every(name => toolRegistry.get(name)?.permission !== 'master'))

const outOfScope = await toolRegistry.execute('weather', {}, true, {
    userId: 'master-user',
    enforceToolScope: true,
    authorizedToolNames: ['workspace_read']
})
check('服务端执行层拒绝越出本轮授权范围的工具', outOfScope?.success === false && /授权范围/.test(String(outOfScope.error || '')), JSON.stringify(outOfScope))

const mobileAdminRead = await toolRegistry.execute('system_info', {}, false, {
    userId: 'mobile-admin', platform: 'mobile_client', enforceToolScope: true,
    authorizedToolNames: ['system_info'], authorizedMasterToolNames: ['system_info']
})
check('移动管理员白名单可调用只读系统信息工具', mobileAdminRead?.success === true, JSON.stringify(mobileAdminRead))

const forgedAdminScope = await toolRegistry.execute('system_info', {}, false, {
    userId: 'mobile-user', platform: 'mobile_client', enforceToolScope: true,
    authorizedToolNames: ['weather'], authorizedMasterToolNames: ['system_info']
})
check('移动管理员特权不能越出当前工具授权范围', forgedAdminScope?.success === false && /授权范围/.test(String(forgedAdminScope.error || '')), JSON.stringify(forgedAdminScope))

const { MOBILE_ADMIN_DELEGATED_TOOLS, isDelegatedMobileAdminTool } = await import('../utils/tool_scope.js')
const expectedDelegatedTools = [
    'web_fetch', 'system_info', 'config_manage',
    'workspace_list', 'workspace_survey', 'workspace_search', 'workspace_read', 'workspace_patch', 'workspace_verify',
    'shell_exec', 'shell_session'
]
check('移动端管理员委派清单包含全部 11 个非 QQ 主人工具', expectedDelegatedTools.length === MOBILE_ADMIN_DELEGATED_TOOLS.length && expectedDelegatedTools.every(name => MOBILE_ADMIN_DELEGATED_TOOLS.includes(name)), MOBILE_ADMIN_DELEGATED_TOOLS.join(','))
check('非移动端平台不能触发移动端管理员委派', !isDelegatedMobileAdminTool('shell_exec', { platform: 'qq', authorizedMasterToolNames: ['shell_exec'] }))
check('未列入 authorizedMasterToolNames 时不能触发移动端管理员委派', !isDelegatedMobileAdminTool('shell_exec', { platform: 'mobile_client', authorizedMasterToolNames: ['system_info'] }))

const forbiddenMobileMasterTools = ['group_send_message', 'group_leave', 'group_file_list', 'group_file_download', 'qq_user_lookup', 'file_send', 'file_download']
for (const blockedName of forbiddenMobileMasterTools) {
    const forged = await toolRegistry.execute(blockedName, masterArgs[blockedName], false, {
        userId: 'mobile-admin', platform: 'mobile_client', enforceToolScope: true,
        authorizedToolNames: [blockedName], authorizedMasterToolNames: [blockedName]
    })
    check(`移动端管理员委派始终拒绝白名单外的 ${blockedName}`, forged?.success === false && /权限不足/.test(String(forged.error || '')), JSON.stringify(forged))
}

const shellExecDisabled = await toolRegistry.execute('shell_exec', { command: 'echo ok' }, false, {
    userId: 'mobile-admin', platform: 'mobile_client', enforceToolScope: true,
    authorizedToolNames: ['shell_exec'], authorizedMasterToolNames: ['shell_exec'],
    client: { enableShellExec: false }
})
check('移动端管理员在 enableShellExec 关闭时无法执行 shell_exec', shellExecDisabled?.success === true && shellExecDisabled?.data?.ok === false && /未启用/.test(String(shellExecDisabled.data.error || '')), JSON.stringify(shellExecDisabled))

const shellExecMissingClient = await toolRegistry.execute('shell_exec', { command: 'echo ok' }, false, {
    userId: 'mobile-admin', platform: 'mobile_client', enforceToolScope: true,
    authorizedToolNames: ['shell_exec'], authorizedMasterToolNames: ['shell_exec']
})
check('移动端管理员缺少 client 时 shell_exec 默认 fail-closed', shellExecMissingClient?.success === true && shellExecMissingClient?.data?.ok === false && /未启用/.test(String(shellExecMissingClient.data.error || '')), JSON.stringify(shellExecMissingClient))

const shellExecEnabled = await toolRegistry.execute('shell_exec', { command: 'echo mobile_shell_ok' }, false, {
    userId: 'mobile-admin', platform: 'mobile_client', enforceToolScope: true,
    authorizedToolNames: ['shell_exec'], authorizedMasterToolNames: ['shell_exec'],
    client: { enableShellExec: true }
})
check('移动端管理员在 enableShellExec 开启时可执行低风险 shell_exec', shellExecEnabled?.success === true && shellExecEnabled?.data?.ok === true && /mobile_shell_ok/.test(String(shellExecEnabled.data.stdout || '')), JSON.stringify(shellExecEnabled))

const shellSessionDeniedWithoutDelegation = await toolRegistry.execute('shell_session', { action: 'status' }, false, {
    userId: 'mobile-user', platform: 'mobile_client', enforceToolScope: true,
    authorizedToolNames: ['shell_session'], authorizedMasterToolNames: [],
    client: { enableShellSession: true }
})
check('未委派的移动账号调用 shell_session 被拒绝', shellSessionDeniedWithoutDelegation?.success === false && /权限不足/.test(String(shellSessionDeniedWithoutDelegation.error || '')), JSON.stringify(shellSessionDeniedWithoutDelegation))

const shellSessionDisabled = await toolRegistry.execute('shell_session', { action: 'status' }, false, {
    userId: 'mobile-admin', platform: 'mobile_client', enforceToolScope: true,
    authorizedToolNames: ['shell_session'], authorizedMasterToolNames: ['shell_session'],
    client: { enableShellSession: false }
})
check('移动端管理员在 enableShellSession 关闭时无法执行 shell_session', shellSessionDisabled?.success === true && shellSessionDisabled?.data?.ok === false && /未启用/.test(String(shellSessionDisabled.data.error || '')), JSON.stringify(shellSessionDisabled))

const mobileProfileCrossUser = await toolRegistry.execute('user_profile_update', { user_id: 'other-user', source_text: '越权测试' }, true, {
    userId: 'mobile_self', platform: 'mobile_client', enforceToolScope: true,
    authorizedToolNames: ['user_profile_update']
})
check('移动端 user_profile_update 禁止跨用户修改他人档案', mobileProfileCrossUser?.success === true && mobileProfileCrossUser?.data?.ok === false && /只能更新自己/.test(String(mobileProfileCrossUser.data.error || '')), JSON.stringify(mobileProfileCrossUser))

const verifyBlockedOnChat = filterToolCallsByIntent([
    { name: 'workspace_verify', args: { path: 'utils/mobile_ws.js' } }
], '今天午饭吃什么好呢', {
    allowModelPlannedLowRisk: true,
    enforceToolScope: true,
    authorizedToolNames: ['workspace_verify']
})
check('闲聊场景不允许自动放行 workspace_verify', verifyBlockedOnChat.tools.length === 0 && verifyBlockedOnChat.blocked[0]?.name === 'workspace_verify')

const verifyAllowedOnCheck = filterToolCallsByIntent([
    { name: 'workspace_verify', args: { path: 'utils/mobile_ws.js' } }
], '帮我检查一下 utils/mobile_ws.js 的语法', {
    allowModelPlannedLowRisk: true,
    enforceToolScope: true,
    authorizedToolNames: ['workspace_verify']
})
check('明确校验意图允许 workspace_verify', verifyAllowedOnCheck.tools[0]?.name === 'workspace_verify' && verifyAllowedOnCheck.blocked.length === 0)

const routeLogStart = capturedLogs.length
const routed = await toolRegistry.analyzeToolIntent('查一下东京天气', {
    webSearchIntentModels: [],
    async makeRequest() {
        return { success: true, platform: 'fixture/model', data: JSON.stringify({
            intent: '查询天气', tools: [{ name: 'weather', args: { city: 'SECRET_TOOL_ARGUMENT' } }]
        }) }
    }
}, ['weather'], [], '', [], { requestId: 'mobile-tool-log-test', stage: 'mobile_tool_intent' })
const routeLogs = capturedLogs.slice(routeLogStart).join('\n')
check('工具路由日志携带请求 trace', routeLogs.includes('[request=mobile-tool-log-test/mobile_tool_intent]'))
check('工具路由日志不输出模型原始参数值', routed.tools[0]?.name === 'weather' && !routeLogs.includes('SECRET_TOOL_ARGUMENT'))

const contextualRead = filterToolCallsByIntent([
    { name: 'memory_search', args: { query: '相关历史线索' } }
], '那还能补充其他相关线索吗？', {
    allowModelPlannedLowRisk: true,
    enforceToolScope: true,
    authorizedToolNames: ['memory_search']
})
check('已授权候选中的只读工具允许自然语言路由', contextualRead.tools[0]?.name === 'memory_search' && contextualRead.blocked.length === 0)
const unrequestedSideEffect = filterToolCallsByIntent([
    { name: 'group_send_message', args: { message: 'hello' } }
], '那还能补充其他相关线索吗？', { allowModelPlannedLowRisk: true })
check('只读候选兜底不能放行未明确请求的副作用工具', unrequestedSideEffect.tools.length === 0 && unrequestedSideEffect.blocked[0]?.name === 'group_send_message')

if (failures.length > 0) {
    console.error(`Tool permission eval: ${passed} passed, ${failures.length} failed`)
    process.exitCode = 1
} else {
    console.log(`Tool permission eval: ${passed} passed, 0 failed`)
}
