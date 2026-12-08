export const MOBILE_ADMIN_READ_ONLY_TOOLS = Object.freeze([
    'web_fetch', 'system_info', 'workspace_list', 'workspace_search', 'workspace_read'
])

export const MOBILE_ADMIN_DELEGATED_TOOLS = Object.freeze([
    'web_fetch',
    'system_info',
    'config_manage',
    'workspace_list',
    'workspace_survey',
    'workspace_search',
    'workspace_read',
    'workspace_patch',
    'workspace_verify',
    'shell_exec',
    'shell_session'
])

export function isDelegatedMobileAdminTool(toolName = '', context = {}) {
    const name = String(toolName || '').trim()
    if (!name || context?.platform !== 'mobile_client') return false
    if (!MOBILE_ADMIN_DELEGATED_TOOLS.includes(name)) return false
    const authorizedMasterTools = normalizeAuthorizedToolNames(context?.authorizedMasterToolNames)
    return authorizedMasterTools.includes(name)
}

export function normalizeAuthorizedToolNames(value = []) {
    const names = Array.isArray(value) ? value : []
    return [...new Set(names.map(name => String(name || '').trim()).filter(Boolean))]
}

export function checkToolAuthorizationScope(toolName = '', options = {}) {
    if (options.enforceToolScope !== true) return { allowed: true }

    const name = String(toolName || '').trim()
    const authorized = new Set(normalizeAuthorizedToolNames(options.authorizedToolNames))
    if (authorized.size === 0) {
        return {
            allowed: false,
            error: `工具 ${name || 'unknown'} 没有本轮服务端授权范围，已阻止执行。`
        }
    }
    if (!authorized.has(name)) {
        return {
            allowed: false,
            error: `工具 ${name || 'unknown'} 不在本轮用户请求授权范围内，已阻止执行。`
        }
    }
    return { allowed: true }
}
