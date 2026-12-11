import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __filename = fileURLToPath(import.meta.url)
const __dirname = path.dirname(__filename)
const PLUGIN_DIR = path.resolve(__dirname, '..')

const COMMON_PATH_ALIASES = [
    { keywords: ['日志', 'log', '控制台日志'], paths: [path.join(process.cwd(), 'log.txt'), path.resolve(process.cwd(), '..', 'log.txt')] },
    { keywords: ['插件目录', '当前插件', 'ai-plugin', 'AI-Plugin'], paths: [path.join(process.cwd(), 'plugins', 'AI-Plugin'), PLUGIN_DIR, process.cwd()], mobileSafe: true },
    { keywords: ['配置', '配置文件', 'config'], paths: [path.join(process.cwd(), 'plugins', 'AI-Plugin', 'config'), path.join(process.cwd(), 'config')] },
    { keywords: ['模型配置', 'models_config'], paths: [path.join(process.cwd(), 'plugins', 'AI-Plugin', 'config', 'models_config.yaml'), path.join(process.cwd(), 'config', 'models_config.yaml')] },
    { keywords: ['云崽data', 'yunzai data', 'data目录'], paths: [path.join(process.cwd(), 'data'), '/root/Yunzai/data'] },
]

const SENSITIVE_DIR_SEGMENTS = new Set(['.ssh', '.gnupg', '.aws', '.kube', '.docker'])
const SENSITIVE_FILENAMES = new Set([
    '.npmrc', '.netrc', '.pypirc',
    'id_rsa', 'id_dsa', 'id_ecdsa', 'id_ed25519',
    'authorized_keys', 'known_hosts'
])
const SAFE_ENV_TEMPLATE_NAMES = new Set(['.env.example', '.env.sample', '.env.template', '.env.dist'])
const SENSITIVE_EXTENSIONS = new Set(['.pem', '.key', '.p12', '.pfx', '.jks', '.keystore', '.kdbx'])
const SENSITIVE_SYSTEM_PREFIXES = ['/etc/shadow', '/etc/gshadow', '/etc/sudoers', '/etc/sudoers.d', '/proc', '/sys']
const SENSITIVE_PLUGIN_CONFIG_PATTERNS = [
    /^models_config\.(?:ya?ml|json)(?:\..+)?$/i,
    /^mobile_ws(?:_config)?\.ya?ml(?:\..+)?$/i,
    /^access_control\.ya?ml(?:\..+)?$/i
]
const SENSITIVE_PLUGIN_DATA_DIRS = new Set(['mobile_client', 'mobile_client_db', 'database', 'exports', 'chroma_db'])
const SENSITIVE_PLUGIN_DATA_DIR_PATTERNS = [/^\.?chroma_db(?:\.corrupt\..+|\.lock)?$/i]

function isSensitivePluginDataDir(name = '') {
    const value = String(name || '').toLowerCase()
    return SENSITIVE_PLUGIN_DATA_DIRS.has(value)
        || SENSITIVE_PLUGIN_DATA_DIR_PATTERNS.some(pattern => pattern.test(value))
}

export const WORKSPACE_SENSITIVE_RG_EXCLUDES = Object.freeze([
    '!config/models_config.yaml*',
    '!config/models_config.yml*',
    '!config/models_config.json*',
    '!config/mobile_ws*.yaml*',
    '!config/mobile_ws*.yml*',
    '!config/access_control.yaml*',
    '!config/access_control.yml*',
    '!**/data/mobile_client/**',
    '!**/data/mobile_client_db/**',
    '!**/data/database/**',
    '!**/data/exports/**',
    '!**/data/chroma_db/**',
    '!**/data/chroma_db*/**',
    '!**/data/.chroma_db.lock',
    '!**/.env',
    '!**/.env.*',
    '!**/*.pem',
    '!**/*.key',
    '!**/*.p12',
    '!**/*.pfx',
    '!**/*.jks',
    '!**/*.keystore',
    '!**/*.kdbx',
    '!**/.ssh/**',
    '!**/.gnupg/**',
    '!**/.aws/**',
    '!**/.kube/**'
])

const lastResolvedPaths = new Map()

function getContextKey(context = {}) {
    if (context.userId) return context.groupId ? `${context.groupId}:${context.userId}` : String(context.userId)
    return 'global'
}

function getLastResolvedPath(context = {}) {
    return lastResolvedPaths.get(getContextKey(context)) || null
}

function setLastResolvedPath(context = {}, filePath) {
    if (filePath) lastResolvedPaths.set(getContextKey(context), filePath)
}

function parseExtraWorkspaceRoots(rawValue = '') {
    const raw = String(rawValue || '').trim()
    if (!raw) return []
    const delimiter = raw.includes(path.delimiter) && !raw.includes(',') ? path.delimiter : ','
    return raw.split(delimiter).map(item => item.trim()).filter(Boolean)
}

export function isPathWithinRoot(targetPath, rootPath) {
    if (!targetPath || !rootPath) return false
    const rel = path.relative(rootPath, targetPath)
    return rel === '' || (!rel.startsWith('..') && !path.isAbsolute(rel))
}

export function getAllowedWorkspaceRoots(options = {}) {
    const customRoots = Array.isArray(options.allowedRoots) && options.allowedRoots.length > 0
        ? options.allowedRoots
        : [PLUGIN_DIR, process.cwd(), ...parseExtraWorkspaceRoots(process.env.AI_PLUGIN_WORKSPACE_ALLOWED_ROOTS)]
    const resolved = []
    for (const candidate of customRoots) {
        if (!candidate || typeof candidate !== 'string') continue
        try {
            const real = fs.realpathSync(path.resolve(candidate))
            if (!resolved.includes(real)) resolved.push(real)
        } catch {
            // 跳过不存在的根目录候选
        }
    }
    return resolved
}

export function isSensitiveWorkspacePath(filePath) {
    if (!filePath || typeof filePath !== 'string') return false
    const normalized = path.resolve(filePath).replace(/\\/g, '/')
    const lower = normalized.toLowerCase()
    for (const prefix of SENSITIVE_SYSTEM_PREFIXES) {
        if (lower === prefix || lower.startsWith(`${prefix}/`)) return true
    }

    const segments = lower.split('/').filter(Boolean)
    if (segments.some(seg => SENSITIVE_DIR_SEGMENTS.has(seg))) return true

    const baseName = segments[segments.length - 1] || ''
    if (SENSITIVE_FILENAMES.has(baseName)) return true
    if ((baseName === '.env' || baseName.startsWith('.env.')) && !SAFE_ENV_TEMPLATE_NAMES.has(baseName)) return true
    if (SENSITIVE_EXTENSIONS.has(path.extname(baseName))) return true

    // 识别插件运行期敏感配置与数据库目录（不拦截 config_template 示例模板）
    const parentName = segments.length >= 2 ? segments[segments.length - 2] : ''
    if (parentName === 'config' && SENSITIVE_PLUGIN_CONFIG_PATTERNS.some(pattern => pattern.test(baseName))) {
        return true
    }
    for (let index = 0; index < segments.length - 1; index++) {
        if (segments[index] === 'data' && isSensitivePluginDataDir(segments[index + 1])) {
            return true
        }
    }
    if (parentName === 'data' && isSensitivePluginDataDir(baseName)) {
        return true
    }

    return false
}

export function resolvePathInput(inputPath, context = {}) {
    if (!inputPath || typeof inputPath !== 'string') return inputPath
    const raw = inputPath.trim()
    if (!raw) return raw
    const lastResolvedPath = getLastResolvedPath(context)
    const isMobile = context?.platform === 'mobile_client'

    if (path.isAbsolute(raw)) return raw
    if (lastResolvedPath && /(上次|刚才|之前|那个|这个|它)/.test(raw)) return lastResolvedPath

    const matchedAlias = COMMON_PATH_ALIASES.find(alias =>
        (!isMobile || alias.mobileSafe === true) && alias.keywords.some(keyword => raw.includes(keyword))
    )
    if (matchedAlias) {
        const existingPath = matchedAlias.paths.find(candidate => fs.existsSync(candidate))
        if (existingPath) return existingPath
        if (matchedAlias.paths.length > 0) return matchedAlias.paths[0]
    }

    if (lastResolvedPath) {
        const baseDir = fs.existsSync(lastResolvedPath) && fs.statSync(lastResolvedPath).isDirectory()
            ? lastResolvedPath
            : path.dirname(lastResolvedPath)
        const fromLast = path.resolve(baseDir, raw)
        if (fs.existsSync(fromLast)) return fromLast
    }

    return path.resolve(process.cwd(), raw)
}

export function normalizeFuzzyFileName(value) {
    return String(value || '')
        .normalize('NFKC')
        .toLowerCase()
        .replace(/(?:有没有|是否|名字|名称|接近|相近|类似|相关|找一下|找找|看一下|看下|看看|查一下|查找|搜索|搜一下|一个|这个|那个|刚才|上面|前面|名为|名字叫|叫做|叫|插件|源码|源文件|脚本|文件|目录|的)+/g, '')
        .replace(/\.(?:tar\.gz|[a-z0-9]{1,8})$/i, '')
        .replace(/[\s_.\-–—()（）\[\]【】'"“”‘’]+/g, '')
}

function getFuzzySearchRoots() {
    const candidates = [
        process.cwd(),
        path.resolve(process.cwd(), '..'),
        path.join(process.cwd(), 'plugins'),
        path.join(process.cwd(), 'resources'),
        path.join(process.cwd(), 'temp'),
        path.join(process.cwd(), 'data')
    ]
    return [...new Set(candidates.map(candidate => path.resolve(candidate)))].filter(candidate => fs.existsSync(candidate))
}

export function findFuzzyPathInRuntimeRoots(inputPath) {
    if (!inputPath || typeof inputPath !== 'string') return null

    const query = path.basename(inputPath.trim()).toLowerCase().replace(/(目录|文件)$/, '')
    const normalizedQuery = normalizeFuzzyFileName(query)
    if (!query) return null

    const ignoredDirs = new Set(['node_modules', '.git', 'data/chroma_db'])
    const maxDepth = 5
    const maxVisited = 3000
    let visited = 0
    let exactMatch = null
    let fuzzyMatch = null
    let fuzzyScore = Number.POSITIVE_INFINITY

    const considerFuzzyMatch = (fullPath, name) => {
        const normalizedName = normalizeFuzzyFileName(name)
        if (!normalizedQuery || !normalizedName.includes(normalizedQuery)) return
        const score = normalizedName.length - normalizedQuery.length
        if (!fuzzyMatch || score < fuzzyScore) {
            fuzzyMatch = fullPath
            fuzzyScore = score
        }
    }

    function walk(dir, depth = 0) {
        if (visited >= maxVisited || depth > maxDepth || exactMatch) return
        let entries
        try { entries = fs.readdirSync(dir, { withFileTypes: true }) } catch { return }

        for (const entry of entries) {
            if (visited >= maxVisited || exactMatch) return
            const fullPath = path.join(dir, entry.name)
            const name = entry.name.toLowerCase()
            if (entry.isFile()) {
                visited++
                if (name === query) { exactMatch = fullPath; return }
                considerFuzzyMatch(fullPath, name)
            } else if (entry.isDirectory()) {
                if (ignoredDirs.has(entry.name) || /^chroma_db(?:\.corrupt\..+)?$/i.test(entry.name)) continue
                visited++
                if (name === query) { exactMatch = fullPath; return }
                considerFuzzyMatch(fullPath, name)
                walk(fullPath, depth + 1)
            }
        }
    }

    for (const rootPath of getFuzzySearchRoots()) {
        try {
            const stat = fs.statSync(rootPath)
            if (stat.isFile()) {
                const name = path.basename(rootPath).toLowerCase()
                if (name === query) return rootPath
                considerFuzzyMatch(rootPath, name)
            } else if (stat.isDirectory()) {
                walk(rootPath)
            }
        } catch { /* ignore transient entry */ }
        if (exactMatch) return exactMatch
    }

    return exactMatch || fuzzyMatch
}

export function checkPathAllowed(filePath, options = {}) {
    if (!filePath || typeof filePath !== 'string') return { allowed: false, reason: '未提供有效路径' }
    let realPath
    try {
        realPath = fs.realpathSync(filePath)
    } catch (err) {
        return { allowed: false, reason: `无法解析真实路径: ${err.message}` }
    }
    if (options.enforceWorkspaceRoots === true) {
        const allowedRoots = getAllowedWorkspaceRoots(options)
        if (!allowedRoots.some(root => isPathWithinRoot(realPath, root))) {
            return { allowed: false, reason: '为保护系统安全，目标路径超出允许的工作区目录范围' }
        }
    }
    if (options.blockSensitive === true && isSensitiveWorkspacePath(realPath)) {
        return { allowed: false, reason: '为保护凭据与用户隐私，禁止访问敏感配置文件、密钥或用户数据目录' }
    }
    return {
        allowed: true,
        realPath,
        pathPolicy: options.enforceWorkspaceRoots ? '工作区边界与敏感路径校验' : '主人权限与真实路径校验'
    }
}

function resolveRealTargetForWrite(initialTarget, maxSymlinkHops = 12) {
    let targetPath = path.resolve(initialTarget)
    for (let hop = 0; hop < maxSymlinkHops; hop++) {
        if (fs.existsSync(targetPath)) {
            const realPath = fs.realpathSync(targetPath)
            const realRoot = fs.statSync(realPath).isDirectory() ? realPath : path.dirname(realPath)
            return { realPath, realRoot }
        }
        // 从叶节点向上检查：若路径本身或任意祖先是悬空软链，展开其目标并重新拼接尾部路径
        let probe = targetPath
        let expandedSymlink = false
        while (true) {
            try {
                const lstat = fs.lstatSync(probe)
                if (lstat.isSymbolicLink()) {
                    const linkTarget = fs.readlinkSync(probe)
                    const resolvedLink = path.resolve(path.dirname(probe), linkTarget)
                    const tail = path.relative(probe, targetPath)
                    targetPath = tail ? path.resolve(resolvedLink, tail) : resolvedLink
                    expandedSymlink = true
                    break
                }
                // 找到已存在且非软链的真实祖先目录
                const realParent = fs.realpathSync(probe)
                const relativeTail = path.relative(probe, targetPath)
                return { realPath: path.resolve(realParent, relativeTail), realRoot: realParent }
            } catch {
                const parent = path.dirname(probe)
                if (parent === probe) throw new Error('无法定位已存在的父目录')
                probe = parent
            }
        }
        if (expandedSymlink) continue
    }
    throw new Error('软链接层数过多')
}

export function checkPathAllowedForWrite(filePath, options = {}) {
    const targetPath = path.resolve(String(filePath || ''))
    if (!targetPath || targetPath === '.') return { allowed: false, reason: '未提供有效目标路径' }

    let resolvedTarget
    try { resolvedTarget = resolveRealTargetForWrite(targetPath) } catch (err) {
        return { allowed: false, reason: `无法解析目标父目录: ${err.message}` }
    }
    const { realPath, realRoot: realParent } = resolvedTarget

    if (options.enforceWorkspaceRoots === true) {
        const allowedRoots = getAllowedWorkspaceRoots(options)
        if (!allowedRoots.some(root => isPathWithinRoot(realPath, root))) {
            return { allowed: false, reason: '为保护系统安全，写入目标超出允许的工作区目录范围' }
        }
    }
    if (options.blockSensitive === true && isSensitiveWorkspacePath(realPath)) {
        return { allowed: false, reason: '为保护凭据与用户隐私，禁止写入敏感配置文件、密钥或用户数据目录' }
    }

    return {
        allowed: true,
        realPath,
        realRoot: realParent,
        pathPolicy: options.enforceWorkspaceRoots ? '工作区写入边界与敏感路径校验' : '主人权限与真实父目录校验'
    }
}

export function rememberResolvedPath(context = {}, filePath) {
    setLastResolvedPath(context, filePath)
}
