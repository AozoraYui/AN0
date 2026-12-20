import { pluginLogger as logger } from './plugin_logger.js'
import https from 'https'
import http from 'http'
import fs from 'node:fs'
import path from 'node:path'
import net from 'node:net'
import dns from 'node:dns/promises'
import zlib from 'node:zlib'
import { HttpsProxyAgent } from 'https-proxy-agent'
import { Config, expandPrompt } from './config.js'
import { hydrateCachedForwardMessage } from './outbound_message.js'
import { formatSpeakerAwareHistoryTurn, SPEAKER_ATTRIBUTION_RULE } from './speaker_context.js'
import { findCachedBotAvatar, isQQOfficialBot } from './platform_compat.js'

const AI_ERROR_PATTERNS = [
    'AI Studio 过滤了你的请求内容',
    '无法生成回复',
    '内容安全策略',
    'content filter',
    'safety filter',
    'blocked by safety',
    'I cannot generate',
    'I am unable to',
    'I\'m unable to',
]

export function isAIErrorResponse(text) {
    if (!text || typeof text !== 'string' || !text.trim()) return false
    const lowerText = text.toLowerCase()
    return AI_ERROR_PATTERNS.some(pattern => lowerText.includes(pattern.toLowerCase()))
}

export const sleep = (ms) => new Promise(r => setTimeout(r, ms))

export function mergeAbortSignals(...signals) {
    const activeSignals = signals.filter(Boolean)
    if (activeSignals.length === 0) return undefined
    if (activeSignals.length === 1) return activeSignals[0]
    const controller = new AbortController()
    const abort = (signal) => {
        if (!controller.signal.aborted) controller.abort(signal.reason)
    }
    for (const signal of activeSignals) {
        if (signal.aborted) {
            abort(signal)
            break
        }
        signal.addEventListener('abort', () => abort(signal), { once: true })
    }
    return controller.signal
}

export function createTimeoutSignal(timeoutMs, parentSignal) {
    const timeout = Number(timeoutMs)
    if (!Number.isFinite(timeout) || timeout <= 0) return parentSignal
    return mergeAbortSignals(parentSignal, AbortSignal.timeout(timeout))
}

export function isAbortError(error, signal) {
    if (signal?.aborted && signal.reason?.name !== 'TimeoutError') return true
    return error?.code === 'AGENT_CANCELLED' || error?.name === 'AbortError'
}

export function throwIfAborted(signal) {
    if (!signal?.aborted) return
    const error = new Error('请求已取消')
    error.code = 'AGENT_CANCELLED'
    throw error
}

export async function readResponseBodyTextLimited(response, maxBytes = DEFAULT_MAX_RESPONSE_BYTES) {
    const limit = Math.max(1024, Number(maxBytes) || DEFAULT_MAX_RESPONSE_BYTES)
    const declaredLength = Number(response?.headers?.get?.('content-length'))
    if (Number.isFinite(declaredLength) && declaredLength > limit) {
        throw new Error(`响应体超过 ${limit} 字节上限`)
    }

    if (!response?.body?.getReader) {
        const text = await response.text()
        if (Buffer.byteLength(text, 'utf8') > limit) throw new Error(`响应体超过 ${limit} 字节上限`)
        return text
    }

    const reader = response.body.getReader()
    const chunks = []
    let totalBytes = 0
    try {
        while (true) {
            const { done, value } = await reader.read()
            if (done) break
            const chunk = Buffer.from(value)
            totalBytes += chunk.length
            if (totalBytes > limit) {
                await reader.cancel().catch(() => {})
                throw new Error(`响应体超过 ${limit} 字节上限`)
            }
            chunks.push(chunk)
        }
        return Buffer.concat(chunks).toString('utf8')
    } finally {
        reader.releaseLock?.()
    }
}

export async function setMsgEmojiLike(e, emojiID) {
    if (e.isPrivate || isQQOfficialBot(e)) return
    if (!e || !e.bot || !e.message_id || emojiID === undefined || emojiID === null) {
        logger.warn(`[AI-Plugin] [setMsgEmojiLike] 调用失败：缺少必要参数`)
        return
    }
    try {
        await e.bot.sendApi('set_msg_emoji_like', {
            message_id: e.message_id,
            emoji_id: emojiID,
            set: true
        })
    } catch (emojiErr) {
        // 忽略错误
    }
}

const LOCAL_PROXY_PORTS = [7897, 7890, 7891, 10809, 1080]
const DEFAULT_MAX_RESPONSE_BYTES = 20 * 1024 * 1024
let autoProxyCache = { url: '', expiresAt: 0 }
let lastAutoProxyLog = { url: '', at: 0 }

function isPrivateIpv4(value) {
    const parts = String(value || '').split('.').map(Number)
    if (parts.length !== 4 || parts.some(part => !Number.isInteger(part) || part < 0 || part > 255)) return false
    const [a, b] = parts
    return a === 0 || a === 10 || a === 127 || (a === 100 && b >= 64 && b <= 127)
        || (a === 169 && b === 254) || (a === 172 && b >= 16 && b <= 31)
        || (a === 192 && b === 168) || (a === 198 && (b === 18 || b === 19))
        || a >= 224
}

function ipv4FromTwoGroups(high, low) {
    return `${(high >> 8) & 0xff}.${high & 0xff}.${(low >> 8) & 0xff}.${low & 0xff}`
}

function parseIpv6Groups(value) {
    const raw = String(value || '').trim().toLowerCase().replace(/^\[|\]$/g, '').split('%')[0]
    if (!raw || !net.isIPv6(raw)) return null
    let normalized = raw
    const lastColon = normalized.lastIndexOf(':')
    if (lastColon >= 0 && normalized.slice(lastColon + 1).includes('.')) {
        const ipv4Part = normalized.slice(lastColon + 1)
        if (!net.isIPv4(ipv4Part)) return null
        const octets = ipv4Part.split('.').map(Number)
        const hi = ((octets[0] << 8) | octets[1]).toString(16)
        const lo = ((octets[2] << 8) | octets[3]).toString(16)
        normalized = `${normalized.slice(0, lastColon + 1)}${hi}:${lo}`
    }
    const halves = normalized.split('::')
    if (halves.length > 2) return null
    const left = halves[0] ? halves[0].split(':') : []
    const right = halves.length === 2 && halves[1] ? halves[1].split(':') : []
    if (halves.length === 1 && left.length !== 8) return null
    if (halves.length === 2 && left.length + right.length > 7) return null
    const missing = halves.length === 2 ? 8 - (left.length + right.length) : 0
    const rawGroups = [...left, ...Array(missing).fill('0'), ...right]
    if (rawGroups.length !== 8) return null
    const groups = rawGroups.map(part => (/^[0-9a-f]{1,4}$/.test(part) ? parseInt(part, 16) : NaN))
    return groups.some(Number.isNaN) ? null : groups
}

// 内嵌 IPv4 的 IPv6 表示应交给同一套 IPv4 规则，不让两类地址判定分叉。
function embeddedIpv4(g) {
    if (g.slice(0, 5).every(v => v === 0) && (g[5] === 0xffff || g[5] === 0)) return ipv4FromTwoGroups(g[6], g[7])
    if (g.slice(0, 4).every(v => v === 0) && g[4] === 0xffff && g[5] === 0) return ipv4FromTwoGroups(g[6], g[7])
    if (g[0] === 0x0064 && g[1] === 0xff9b && g.slice(2, 6).every(v => v === 0)) return ipv4FromTwoGroups(g[6], g[7])
    if (g[0] === 0x2002) return ipv4FromTwoGroups(g[1], g[2]) // 6to4
    if (g[0] === 0x2001 && g[1] === 0) return ipv4FromTwoGroups(g[6] ^ 0xffff, g[7] ^ 0xffff) // Teredo
    return ''
}

export function isPrivateIp(value) {
    const ip = String(value || '').trim().toLowerCase().replace(/^\[|\]$/g, '').split('%')[0]
    if (net.isIPv4(ip)) return isPrivateIpv4(ip)
    const g = parseIpv6Groups(ip)
    if (!g) return false
    const ipv4 = embeddedIpv4(g)
    if (ipv4) return isPrivateIpv4(ipv4)
    if (g[0] === 0x0064 && g[1] === 0xff9b && g[2] === 1) return true
    // Unique local fc00::/7, link-local fe80::/10, site-local fec0::/10, multicast ff00::/8
    if ((g[0] & 0xfe00) === 0xfc00) return true
    if ((g[0] & 0xffc0) === 0xfe80) return true
    if ((g[0] & 0xffc0) === 0xfec0) return true
    if ((g[0] & 0xff00) === 0xff00) return true
    // Discard 100::/64 and documentation 2001:db8::/32
    if (g[0] === 0x0100 && g[1] === 0 && g[2] === 0 && g[3] === 0) return true
    if (g[0] === 0x2001 && g[1] === 0x0db8) return true
    return false
}

function isCloudMetadataIpv4(ip) {
    return ip.startsWith('169.254.') || ip === '100.100.100.200'
}

export function isCloudMetadataIp(value) {
    const ip = String(value || '').trim().toLowerCase().replace(/^\[|\]$/g, '').split('%')[0]
    if (net.isIPv4(ip)) return isCloudMetadataIpv4(ip)
    const g = parseIpv6Groups(ip)
    if (!g) return false
    const ipv4 = embeddedIpv4(g)
    if (ipv4) return isCloudMetadataIpv4(ipv4)
    // 本地 NAT64 前缀的 IPv4 嵌入布局不固定，禁止整段。
    if (g[0] === 0x0064 && g[1] === 0xff9b && g[2] === 1) return true
    // IPv6 link-local fe80::/10
    if ((g[0] & 0xffc0) === 0xfe80) return true
    // AWS IPv6 IMDS fd00:ec2::254
    if (g[0] === 0xfd00 && g[1] === 0x0ec2 && g[2] === 0 && g[3] === 0 && g[4] === 0 && g[5] === 0 && g[6] === 0 && g[7] === 0x0254) return true
    return false
}

export function isCloudMetadataHostname(hostname) {
    const host = String(hostname || '').toLowerCase().replace(/^\[|\]$/g, '').replace(/\.$/, '')
    if (!host) return false
    if (host === 'metadata'
        || host === 'metadata.google.internal'
        || host === 'metadata.goog'
        || host === 'instance-data.ec2.internal'
        || host === 'metadata.azure.internal'
        || host.endsWith('.metadata.google.internal')) {
        return true
    }
    return isCloudMetadataIp(host)
}

function isPrivateHostname(hostname) {
    const host = String(hostname || '').toLowerCase().replace(/^\[|\]$/g, '').replace(/\.$/, '')
    return host === 'localhost' || host.endsWith('.localhost') || host.endsWith('.local')
        || isCloudMetadataHostname(host)
        || isPrivateIp(host)
}

function normalizeConfiguredPrivateOrigin(value) {
    try {
        const parsed = new URL(String(value || '').trim())
        if (!['http:', 'https:'].includes(parsed.protocol)) return ''
        if (parsed.hostname.includes('*') || !isPrivateHostname(parsed.hostname) || isCloudMetadataHostname(parsed.hostname)) return ''
        if (parsed.username || parsed.password || parsed.pathname !== '/' || parsed.search || parsed.hash) return ''
        return parsed.origin.toLowerCase()
    } catch {
        return ''
    }
}

export function getConfiguredPrivateNetworkOrigins(origins = Config.WEB_FETCH_ALLOWED_PRIVATE_ORIGINS) {
    const values = Array.isArray(origins) ? origins : String(origins || '').split(',')
    return [...new Set(values.map(normalizeConfiguredPrivateOrigin).filter(Boolean))]
}

export function isConfiguredPrivateNetworkUrl(targetUrl, origins = Config.WEB_FETCH_ALLOWED_PRIVATE_ORIGINS) {
    try {
        const parsed = new URL(targetUrl)
        if (parsed.username || parsed.password) return false
        if (isCloudMetadataHostname(parsed.hostname)) return false
        if (!isPrivateHostname(parsed.hostname)) return false
        return getConfiguredPrivateNetworkOrigins(origins).includes(parsed.origin.toLowerCase())
    } catch {
        return false
    }
}

export function classifyWebFetchTarget(targetUrl, options = {}) {
    try {
        const parsed = new URL(String(targetUrl || '').trim())
        if (!['http:', 'https:'].includes(parsed.protocol)) {
            return { valid: false, origin: '', isPrivate: false, isCloudMetadata: false, isConfiguredAllowed: false, hasCredentials: false }
        }
        const hasCredentials = Boolean(parsed.username || parsed.password)
        const isCloudMetadata = isCloudMetadataHostname(parsed.hostname)
        const isPrivate = isPrivateHostname(parsed.hostname)
        const isConfiguredAllowed = !hasCredentials && !isCloudMetadata && isPrivate
            && isConfiguredPrivateNetworkUrl(parsed, options.privateNetworkOrigins)
        return {
            valid: true,
            origin: parsed.origin.toLowerCase(),
            hostname: parsed.hostname.toLowerCase(),
            isPrivate,
            isCloudMetadata,
            isConfiguredAllowed,
            hasCredentials
        }
    } catch {
        return { valid: false, origin: '', isPrivate: false, isCloudMetadata: false, isConfiguredAllowed: false, hasCredentials: false }
    }
}

function normalizeResolvedAddresses(records = []) {
    const list = Array.isArray(records) ? records : [records]
    return list
        .map(item => {
            if (typeof item === 'string') {
                const family = net.isIP(item)
                return family ? { address: item, family } : null
            }
            const address = String(item?.address || '').trim()
            const family = item?.family === 4 || item?.family === 6 ? item.family : net.isIP(address)
            return address && family ? { address, family } : null
        })
        .filter(Boolean)
}

function blockedNetworkTarget(message) {
    return Object.assign(new Error(message), { code: 'NETWORK_POLICY_BLOCKED' })
}

export async function resolvePublicUrl(targetUrl, options = {}) {
    const parsed = new URL(targetUrl)
    if (!['http:', 'https:'].includes(parsed.protocol)) throw blockedNetworkTarget(`不支持的网络协议: ${parsed.protocol}`)
    if (options.rejectUrlCredentials && (parsed.username || parsed.password)) {
        throw blockedNetworkTarget('不接受包含用户名或密码的 URL')
    }
    if (isCloudMetadataHostname(parsed.hostname)) {
        throw blockedNetworkTarget('为避免 SSRF，已阻止访问云元数据或链路本地地址')
    }
    const allowPrivate = options.allowPrivateNetwork === true
        || (options.allowConfiguredPrivateNetwork === true && isConfiguredPrivateNetworkUrl(parsed, options.privateNetworkOrigins))
        || (Array.isArray(options.approvedPrivateOrigins) && isConfiguredPrivateNetworkUrl(parsed, options.approvedPrivateOrigins))
    if (!allowPrivate && isPrivateHostname(parsed.hostname)) {
        throw blockedNetworkTarget('为避免 SSRF，已阻止访问本机或内网地址（如需长期放行，可在 models_config.yaml 的 web_fetch_allowed_private_origins 中添加精确 origin）')
    }
    const bareHost = parsed.hostname.replace(/^\[|\]$/g, '')
    const literalFamily = net.isIP(bareHost)
    if (literalFamily) return { url: parsed, addresses: [{ address: bareHost, family: literalFamily }] }

    // 精确授权也要检查 DNS 结果。直连时复用已校验的地址，不再做第二次解析。
    const lookupFn = typeof options.dnsLookup === 'function' ? options.dnsLookup : dns.lookup
    let records
    try {
        records = normalizeResolvedAddresses(await lookupFn(bareHost, { all: true, verbatim: true }))
    } catch {
        throw new Error('无法解析目标域名，已阻止网络请求')
    }
    if (records.length === 0) throw new Error('无法解析目标域名，已阻止网络请求')
    if (records.some(item => isCloudMetadataIp(item.address))) throw blockedNetworkTarget('为避免 SSRF，已阻止访问解析到云元数据或链路本地地址的域名')
    if (!allowPrivate && records.some(item => isPrivateIp(item.address))) throw blockedNetworkTarget('为避免 SSRF，已阻止访问解析到本机或内网地址的域名')
    return { url: parsed, addresses: records }
}

export async function assertPublicUrl(targetUrl, options = {}) {
    const { url } = await resolvePublicUrl(targetUrl, options)
    return url
}

function createPinnedLookup(addresses, forcedFamily) {
    return (hostname, lookupOptions, callback) => {
        let opts = lookupOptions
        let cb = callback
        if (typeof opts === 'function') {
            cb = opts
            opts = {}
        }
        const requestedFamily = opts?.family === 4 || opts?.family === 6
            ? opts.family
            : (forcedFamily === 4 || forcedFamily === 6 ? forcedFamily : 0)
        const matching = requestedFamily
            ? addresses.filter(item => item.family === requestedFamily)
            : addresses
        if (matching.length === 0) {
            const err = new Error(`未找到匹配 IPv${requestedFamily} 的已校验公网地址: ${hostname}`)
            err.code = 'ENOTFOUND'
            cb(err)
            return
        }
        if (opts?.all) {
            cb(null, matching.map(item => ({ address: item.address, family: item.family })))
            return
        }
        cb(null, matching[0].address, matching[0].family)
    }
}

function stripCrossOriginRedirectHeaders(headers = {}) {
    return Object.fromEntries(
        Object.entries(headers || {}).filter(([name]) => !/^(authorization|proxy-authorization|cookie|referer)$/i.test(name))
    )
}

function stripRedirectBodyHeaders(headers = {}) {
    return Object.fromEntries(
        Object.entries(headers || {}).filter(([name]) => !/^(content-length|content-type|transfer-encoding)$/i.test(name))
    )
}

function normalizeProxyUrl(value = '') {
    const raw = String(value || '').trim()
    if (!raw) return ''
    try {
        const parsed = new URL(raw.includes('://') ? raw : `http://${raw}`)
        if (!['http:', 'https:'].includes(parsed.protocol)) return ''
        return parsed.toString()
    } catch {
        return ''
    }
}

function canConnect(host, port, timeout = 180) {
    return new Promise(resolve => {
        const socket = net.createConnection({ host, port })
        const finish = result => {
            socket.destroy()
            resolve(result)
        }
        socket.setTimeout(timeout)
        socket.once('connect', () => finish(true))
        socket.once('timeout', () => finish(false))
        socket.once('error', () => finish(false))
    })
}

export function createHeadersLike(headers = {}) {
    if (headers && typeof headers.get === 'function') return headers
    const source = headers && typeof headers === 'object' ? headers : {}
    const normalized = {}
    for (const [name, value] of Object.entries(source)) {
        normalized[String(name).toLowerCase()] = Array.isArray(value) ? value.join(', ') : String(value)
    }
    return {
        ...source,
        ...normalized,
        get(name) {
            const key = String(name || '').toLowerCase()
            return Object.prototype.hasOwnProperty.call(normalized, key) ? normalized[key] : null
        },
        has(name) {
            return Object.prototype.hasOwnProperty.call(normalized, String(name || '').toLowerCase())
        }
    }
}

export function getProxyCandidates(options = {}) {
    const values = [
        options.proxyUrl,
        Config.USE_PROXY ? Config.PROXY_URL : '',
        process.env.HTTPS_PROXY,
        process.env.HTTP_PROXY,
        process.env.ALL_PROXY,
        process.env.https_proxy,
        process.env.http_proxy,
        process.env.all_proxy
    ]
    if (options.autoDetectProxy === true) {
        values.push(Config.PROXY_URL)
        values.push(...LOCAL_PROXY_PORTS.map(port => `http://127.0.0.1:${port}`))
    }
    return [...new Set(values.map(normalizeProxyUrl).filter(Boolean))]
}

export async function resolveProxyUrl(options = {}) {
    const explicitCandidates = getProxyCandidates({ ...options, autoDetectProxy: false })
    if (explicitCandidates.length > 0) return explicitCandidates[0]
    if (options.autoDetectProxy !== true) return ''
    const candidates = getProxyCandidates(options)
    if (candidates.length === 0) return ''
    if (options.autoDetectProxy === true && autoProxyCache.expiresAt > Date.now() && candidates.includes(autoProxyCache.url)) {
        return autoProxyCache.url
    }
    for (const candidate of candidates) {
        try {
            const parsed = new URL(candidate)
            const port = Number(parsed.port) || (parsed.protocol === 'https:' ? 443 : 80)
            if (await canConnect(parsed.hostname, port)) {
                if (options.autoDetectProxy === true) {
                    autoProxyCache = { url: candidate, expiresAt: Date.now() + 60_000 }
                }
                return candidate
            }
        } catch { /* 尝试下一个候选代理 */ }
    }
    return ''
}

const TRANSPORT_UNREACHABLE_CLASS = {
    code: 'network_unreachable',
    summary: '目标网络或主机不可达',
    systemCodes: ['ENETUNREACH', 'EHOSTUNREACH', 'ENETDOWN', 'EHOSTDOWN']
}

const TRANSPORT_FAILURE_CLASSES = [
    {
        code: 'dns_failed',
        summary: '域名解析失败',
        systemCodes: ['ENOTFOUND', 'EAI_AGAIN', 'EAI_FAIL', 'EAI_NONAME', 'EAI_NODATA']
    },
    {
        code: 'connection_refused',
        summary: '目标服务拒绝连接',
        systemCodes: ['ECONNREFUSED']
    },
    {
        code: 'connection_timeout',
        summary: '连接或响应超时',
        systemCodes: ['ETIMEDOUT', 'UND_ERR_CONNECT_TIMEOUT']
    },
    {
        code: 'tls_cert_invalid',
        summary: 'TLS 证书校验失败',
        systemCodes: [
            'CERT_HAS_EXPIRED', 'CERT_NOT_YET_VALID', 'CERT_REVOKED', 'CERT_UNTRUSTED', 'CERT_REJECTED',
            'CERT_SIGNATURE_FAILURE', 'DEPTH_ZERO_SELF_SIGNED_CERT', 'SELF_SIGNED_CERT_IN_CHAIN',
            'UNABLE_TO_GET_ISSUER_CERT', 'UNABLE_TO_GET_ISSUER_CERT_LOCALLY', 'UNABLE_TO_VERIFY_LEAF_SIGNATURE',
            'UNABLE_TO_DECRYPT_CERT_SIGNATURE', 'CERT_CHAIN_TOO_LONG', 'INVALID_CA', 'HOSTNAME_MISMATCH',
            'ERR_TLS_CERT_ALTNAME_INVALID'
        ]
    },
    {
        code: 'connection_interrupted',
        summary: '连接被意外中断',
        systemCodes: ['ECONNRESET', 'ECONNABORTED', 'EPIPE', 'UND_ERR_SOCKET']
    },
    TRANSPORT_UNREACHABLE_CLASS
]

function innermostErrorCause(error) {
    let current = error
    for (let hop = 0; hop < 4 && current && typeof current === 'object' && current.cause !== undefined; hop++) {
        current = current.cause
    }
    return current
}

function extractSystemErrorCode(error) {
    if (!error || typeof error !== 'object') return ''
    return typeof error.code === 'string' && error.code ? error.code : ''
}

export function classifyTransportFailure(error) {
    const innermost = innermostErrorCause(error)
    const isAggregate = innermost instanceof AggregateError && Array.isArray(innermost.errors) && innermost.errors.length > 0
    const attempts = isAggregate ? innermost.errors.map(innermostErrorCause) : [innermost]
    const systemCodes = attempts.map(extractSystemErrorCode)
    const matchedClasses = new Set(systemCodes.map(code =>
        TRANSPORT_FAILURE_CLASSES.find(entry => code && entry.systemCodes.includes(code))
    ))
    // 双栈环境下（例如 IPv6 ENETUNREACH + IPv4 ECONNREFUSED），剔除无路由噪音保留真实错误类别
    if (matchedClasses.size === 2) matchedClasses.delete(TRANSPORT_UNREACHABLE_CLASS)
    const [only] = matchedClasses
    const failure = matchedClasses.size === 1 && only
        ? only
        : (/超时|timed? ?out/i.test(String(innermost?.message || error?.message || ''))
            ? { code: 'connection_timeout', summary: '连接或响应超时' }
            : { code: 'network_error', summary: '网络请求失败' })
    const uniqueSystemCodes = [...new Set(systemCodes.filter(Boolean))]
    const systemCode = uniqueSystemCodes.length === 1 ? uniqueSystemCodes[0] : ''
    const detailParts = isAggregate
        ? attempts.slice(0, 4).map(item => String(item?.message || item || '')).filter(Boolean)
        : [String(innermost?.message || error?.message || error || '')]
    const overflow = isAggregate && attempts.length > 4 ? `; 另有 ${attempts.length - 4} 次尝试` : ''
    const rawDetail = `${detailParts.join('; ')}${overflow}`.slice(0, 360)
    const message = `${failure.summary}${systemCode ? ` (${systemCode})` : ''}${rawDetail ? `: ${rawDetail}` : ''}`
    return {
        code: failure.code,
        systemCode,
        summary: failure.summary,
        message
    }
}

export async function fetchWithProxy(url, options = {}) {
    const signal = options.signal
    const createAbortError = () => {
        const timedOut = signal?.reason?.name === 'TimeoutError'
        const error = new Error(timedOut ? '请求超时' : '请求已取消')
        error.code = timedOut ? 'ETIMEDOUT' : 'AGENT_CANCELLED'
        return error
    }
    if (signal?.aborted) throw createAbortError()
    const proxyUrl = options.disableProxy === true ? '' : await resolveProxyUrl(options)
    if (signal?.aborted) throw createAbortError()
    const agent = proxyUrl ? new HttpsProxyAgent(proxyUrl) : null
    const requestTimeout = options.timeout || 600000
    const maxRedirects = Math.max(0, Math.min(10, Number(options.maxRedirects ?? 5) || 0))
    const maxResponseBytes = Math.max(1024, Number(options.maxResponseBytes) || DEFAULT_MAX_RESPONSE_BYTES)
    const truncateOnMaxBytes = options.truncateOnMaxBytes === true
    const request = (
        targetUrl,
        redirectCount = 0,
        currentHeaders = { ...(options.headers || {}) },
        currentMethod = options.method || 'GET',
        currentBody = options.body
    ) => new Promise((resolve, reject) => {
        resolvePublicUrl(targetUrl, options).then(({ url: urlObj, addresses }) => {
        if (signal?.aborted) {
            reject(createAbortError())
            return
        }
        const httpModule = urlObj.protocol === 'https:' ? https : http
        const forcedFamily = options.family === 4 || options.family === 6 ? options.family : undefined
        const effectiveAgent = isPrivateHostname(urlObj.hostname) || addresses.some(item => isPrivateIp(item.address)) ? null : agent
        const requestOptions = {
            hostname: urlObj.hostname.replace(/^\[|\]$/g, ''),
            port: urlObj.port || (urlObj.protocol === 'https:' ? 443 : 80),
            path: urlObj.pathname + urlObj.search,
            method: currentMethod,
            headers: currentHeaders,
            agent: effectiveAgent,
            family: forcedFamily,
            lookup: (!effectiveAgent && Array.isArray(addresses) && addresses.length > 0)
                ? createPinnedLookup(addresses, forcedFamily)
                : undefined,
            timeout: requestTimeout
        }
        const req = httpModule.request(requestOptions, (res) => {
            const cleanupAbort = () => {
                if (signal && abortHandler) signal.removeEventListener('abort', abortHandler)
            }
            const location = res.headers.location
            if (location && res.statusCode >= 300 && res.statusCode < 400 && options.redirect !== 'manual' && redirectCount < maxRedirects) {
                res.resume()
                cleanupAbort()
                const nextUrlObj = new URL(location, targetUrl)
                let nextHeaders = { ...currentHeaders }
                let nextMethod = currentMethod
                let nextBody = currentBody
                if (nextUrlObj.origin !== urlObj.origin) {
                    nextHeaders = stripCrossOriginRedirectHeaders(nextHeaders)
                }
                const upperMethod = String(currentMethod || 'GET').toUpperCase()
                if ((res.statusCode === 303 && upperMethod !== 'GET' && upperMethod !== 'HEAD') || ((res.statusCode === 301 || res.statusCode === 302) && upperMethod === 'POST')) {
                    nextMethod = 'GET'
                    nextBody = undefined
                    nextHeaders = stripRedirectBodyHeaders(nextHeaders)
                }
                resolve(request(nextUrlObj.toString(), redirectCount + 1, nextHeaders, nextMethod, nextBody))
                return
            }
            const chunks = []
            let totalBytes = 0
            let rawBytes = 0
            const declaredLength = Number(res.headers['content-length'])
            if (Number.isFinite(declaredLength) && declaredLength > maxResponseBytes) {
                res.resume()
                cleanupAbort()
                reject(new Error(`响应体超过 ${maxResponseBytes} 字节上限`))
                return
            }
            const encodings = String(res.headers['content-encoding'] || '')
                .split(',')
                .map(part => part.trim().toLowerCase())
                .filter(part => part && part !== 'identity')
            let bodyStream = res
            const decoders = []
            for (let idx = encodings.length - 1; idx >= 0; idx--) {
                const enc = encodings[idx]
                let decoder = null
                if (enc === 'gzip' || enc === 'x-gzip') decoder = zlib.createGunzip({ maxOutputLength: maxResponseBytes + 1 })
                else if (enc === 'deflate') decoder = zlib.createInflate({ maxOutputLength: maxResponseBytes + 1 })
                else if (enc === 'br') decoder = zlib.createBrotliDecompress({ maxOutputLength: maxResponseBytes + 1 })
                else break
                decoders.push(decoder)
                bodyStream = bodyStream.pipe(decoder)
            }
            let settled = false
            let truncatedByBytes = false
            const finishStream = (truncated = false) => {
                if (settled) return
                settled = true
                truncatedByBytes = truncated
                cleanupAbort()
                if (truncated) {
                    for (const decoder of decoders) decoder.destroy()
                    res.destroy()
                    req.destroy()
                }
                const buffer = Buffer.concat(chunks)
                const data = buffer.toString()
                const responseHeaders = { ...res.headers }
                if (decoders.length > 0 || truncated) {
                    delete responseHeaders['content-encoding']
                    delete responseHeaders['content-length']
                }
                const jsonResponse = () => {
                    try {
                        return Promise.resolve(JSON.parse(data))
                    } catch (e) {
                        return Promise.reject(new Error(`Invalid JSON: ${data}`))
                    }
                }
                resolve({
                    ok: res.statusCode >= 200 && res.statusCode < 300,
                    status: res.statusCode,
                    url: targetUrl,
                    truncated: truncatedByBytes,
                    headers: createHeadersLike(responseHeaders),
                    text: () => Promise.resolve(data),
                    json: jsonResponse,
                    arrayBuffer: () => Promise.resolve(buffer)
                })
            }
            const failStream = (err) => {
                if (settled) return
                settled = true
                cleanupAbort()
                for (const decoder of decoders) decoder.destroy()
                res.destroy()
                req.destroy()
                reject(err)
            }
            if (decoders.length > 0) {
                res.on('data', chunk => {
                    rawBytes += chunk.length
                    if (rawBytes > maxResponseBytes) {
                        if (truncateOnMaxBytes && chunks.length > 0) {
                            finishStream(true)
                        } else {
                            failStream(new Error(`响应体超过 ${maxResponseBytes} 字节上限`))
                        }
                    }
                })
            }
            res.on('error', err => failStream(err))
            for (const decoder of decoders) {
                decoder.on('error', err => {
                    if (err?.code === 'ERR_BUFFER_TOO_LARGE' || /maxOutputLength/i.test(String(err?.message || ''))) {
                        if (truncateOnMaxBytes && chunks.length > 0) {
                            finishStream(true)
                            return
                        }
                        failStream(new Error(`响应体超过 ${maxResponseBytes} 字节上限`))
                        return
                    }
                    failStream(err)
                })
            }
            bodyStream.on('data', chunk => {
                if (settled) return
                const remaining = maxResponseBytes - totalBytes
                if (chunk.length > remaining) {
                    if (truncateOnMaxBytes) {
                        if (remaining > 0) chunks.push(chunk.subarray(0, remaining))
                        totalBytes = maxResponseBytes
                        finishStream(true)
                        return
                    }
                    failStream(new Error(`响应体超过 ${maxResponseBytes} 字节上限`))
                    return
                }
                totalBytes += chunk.length
                chunks.push(chunk)
            })
            bodyStream.on('end', () => finishStream(false))
            activeFailStream = failStream
        })
        let activeFailStream = null
        const abortHandler = () => {
            const err = createAbortError()
            if (activeFailStream) activeFailStream(err)
            else req.destroy(err)
        }
        if (signal) signal.addEventListener('abort', abortHandler, { once: true })
        req.on('error', error => {
            if (signal && abortHandler) signal.removeEventListener('abort', abortHandler)
            if (activeFailStream) activeFailStream(error)
            else reject(error)
        })
        req.on('timeout', () => {
            const err = new Error('请求超时')
            if (activeFailStream) activeFailStream(err)
            else {
                req.destroy(err)
                reject(err)
            }
        })
        if (currentBody) req.write(currentBody)
        req.end()
        }).catch(reject)
    })
    if (proxyUrl && options.autoDetectProxy === true && (lastAutoProxyLog.url !== proxyUrl || Date.now() - lastAutoProxyLog.at > 60_000)) {
        logger.info(`[AI-Plugin] 网络请求自动使用本地代理: ${new URL(proxyUrl).origin}`)
        lastAutoProxyLog = { url: proxyUrl, at: Date.now() }
    }
    return request(url)
}

export async function urlToBuffer(url, options = {}) {
    const normalizedUrl = String(url || '').replace(/&amp;/gi, '&').trim()
    const res = await fetchWithProxy(normalizedUrl, {
        headers: {
            'User-Agent': 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131 Safari/537.36',
            Accept: 'image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8'
        },
        signal: options.signal
    })
    if (!res.ok) {
        let source = '未知地址'
        try {
            const parsed = new URL(normalizedUrl)
            source = `${parsed.hostname}${parsed.pathname}`
        } catch {}
        throw new Error(`获取图片失败: HTTP ${res.status} (${source})`)
    }
    return await res.arrayBuffer()
}

export function getImageMimeType(buffer) {
    const header = buffer.subarray(0, 4).toString('hex')
    if (header.startsWith('89504e47')) return 'image/png'
    if (header.startsWith('ffd8')) return 'image/jpeg'
    if (header.startsWith('47494638')) return 'image/gif'
    if (header.startsWith('52494646')) return 'image/webp'
    return null
}

export function getTodayDateStr() {
    const parts = new Intl.DateTimeFormat('en-CA', {
        timeZone: 'Asia/Shanghai',
        year: 'numeric',
        month: '2-digit',
        day: '2-digit'
    }).formatToParts(new Date())
    const values = Object.fromEntries(parts.filter(part => part.type !== 'literal').map(part => [part.type, part.value]))
    return `${values.year}-${values.month}-${values.day}`
}

export function getBeijingTime() {
    const beijingStr = new Date().toLocaleString('en-US', { timeZone: 'Asia/Shanghai' })
    return new Date(beijingStr)
}

const BEIJING_WEEKDAYS = Object.freeze(['星期日', '星期一', '星期二', '星期三', '星期四', '星期五', '星期六'])

function resolveBeijingTimeOfDayLabel(hour) {
    if (hour <= 4) return '凌晨'
    if (hour <= 8) return '早上'
    if (hour <= 10) return '上午'
    if (hour <= 12) return '中午'
    if (hour <= 17) return '下午'
    if (hour <= 21) return '晚上'
    return '深夜'
}

export function getBeijingTimeStr(date = new Date()) {
    const target = date instanceof Date ? date : new Date(date)
    const effective = Number.isNaN(target.getTime()) ? new Date() : target
    const parts = new Intl.DateTimeFormat('en-CA', {
        timeZone: 'Asia/Shanghai',
        year: 'numeric',
        month: '2-digit',
        day: '2-digit',
        hour: '2-digit',
        minute: '2-digit',
        second: '2-digit',
        hourCycle: 'h23'
    }).formatToParts(effective)
    const values = Object.fromEntries(parts.filter(part => part.type !== 'literal').map(part => [part.type, part.value]))
    const weekdayIdx = new Date(Date.UTC(Number(values.year), Number(values.month) - 1, Number(values.day))).getUTCDay()
    const weekday = BEIJING_WEEKDAYS[weekdayIdx] || ''
    const period = resolveBeijingTimeOfDayLabel(Number(values.hour))
    return `${values.year}-${values.month}-${values.day} ${values.hour}:${values.minute}:${values.second} ${weekday} ${period} (北京时间)`
}

export function formatDBTimestampToBeijing(value) {
    if (!value) return '未知时间'
    const raw = String(value).trim()
    const normalized = raw.includes('T') ? raw : raw.replace(' ', 'T')
    const hasZone = /(?:Z|[+-]\d{2}:?\d{2})$/i.test(normalized)
    const date = new Date(hasZone ? normalized : `${normalized}Z`)
    if (Number.isNaN(date.getTime())) return raw
    const beijingStr = date.toLocaleString('sv-SE', { timeZone: 'Asia/Shanghai', hour12: false })
    return `${beijingStr.replace('T', ' ')} (北京时间)`
}

export function getDBTimestamp() {
    const now = new Date()
    const year = now.getUTCFullYear()
    const month = String(now.getUTCMonth() + 1).padStart(2, '0')
    const day = String(now.getUTCDate()).padStart(2, '0')
    const hours = String(now.getUTCHours()).padStart(2, '0')
    const minutes = String(now.getUTCMinutes()).padStart(2, '0')
    const seconds = String(now.getUTCSeconds()).padStart(2, '0')
    return `${year}-${month}-${day} ${hours}:${minutes}:${seconds}`
}

export async function generateDailySummary(client, userId, dateDir, dayHistory, modelGroupKey = 'flash') {
    if (dayHistory.length === 0) return ""

    const dayLines = []
    const aiName = Config.AI_NAME
    for (const turn of dayHistory) {
        const line = formatSpeakerAwareHistoryTurn(turn, { aiName, defaultUserId: userId })
        if (line) dayLines.push(line)
    }
    const dayContent = dayLines.length > 0 ? `${SPEAKER_ATTRIBUTION_RULE}\n${dayLines.join('\n')}\n` : ''

    if (!dayContent.trim()) return ""

    // 从数据库获取摘要缓存
    const dbSummary = await global.AIPluginConversationManager.db.getSummaryCache(userId, dateDir)
    if (dbSummary) {
        return dbSummary.content
    }

    logger.info(`[AI-Plugin] 正在为 ${dateDir} 生成新摘要...`)
    const template = Config.Prompts?.daily_summary
        || `请将以下这段发生在【{date}】的对话概括为一个简短的摘要（{summary_max_length}字以内）。\n重点记录：用户做了什么、讨论了什么话题、用户的情绪或重要偏好。\n直接输出摘要内容，不要加"好的"等客套话。请使用纯文本，严禁使用 Markdown 格式（如 **粗体**、# 标题等）。\n\n对话内容：`
    const summaryPrompt = expandPrompt(template, { date: dateDir, summary_max_length: Config.SUMMARY_MAX_LENGTH })
        + `\n${dayContent}`

    const payload = { "contents": [{ "role": "user", "parts": [{ "text": summaryPrompt }] }] }
    const result = await client.makeRequest('chat', payload, modelGroupKey, Config.CHECKPOINT_MAX_LENGTH)

    if (result.success && !isAIErrorResponse(result.data)) {
        const summaryText = result.data.trim()
        await global.AIPluginConversationManager.db.saveSummaryCache(userId, summaryText, dateDir)
        return summaryText
    } else {
        const reason = isAIErrorResponse(result.data) ? 'AI 安全过滤拦截' : (result.error || '未知错误')
        logger.warn(`[AI-Plugin] ${dateDir} 摘要生成失败: ${reason}`)
        return `【${dateDir} 原始片段】: ${dayContent.slice(0, Config.FALLBACK_DAILY_SUMMARY_MAX_LENGTH)}...`
    }
}

export async function getAvatarUrl(qq) {
    const id = String(qq ?? '').trim()
    if (!id) return ''
    if (/^\d{5,15}$/.test(id)) return `https://q1.qlogo.cn/g?b=qq&nk=${encodeURIComponent(id)}&s=640`
    // QQ 官方机器人使用 OpenID，不能拼成 QQ 头像地址；优先复用事件缓存的成员头像。
    return findCachedBotAvatar(id)
}

export async function takeSourceMsg(e, { img } = {}) {
    let source = null
    const replySeg = e.message?.find(m => m.type === 'reply')
    const replyMessageId = replySeg?.data?.id || replySeg?.data?.message_id || replySeg?.id || ''
    if (typeof e.getReply === 'function') {
        source = await e.getReply()
        logger.info(`[AI-Plugin] takeSourceMsg: getReply() -> ${!!source}, msgCount=${source?.message?.length}`)
    }
    else if (e.source) {
        if (e.group?.getChatHistory) {
            source = (await e.group.getChatHistory(e.source.seq, 1))?.pop()
            logger.info(`[AI-Plugin] takeSourceMsg: getChatHistory(seq=${e.source.seq}) -> ${!!source}, msgCount=${source?.message?.length}`)
        }
        else if (e.friend?.getChatHistory) {
            source = (await e.friend.getChatHistory(e.source.time, 1))?.pop()
            logger.info(`[AI-Plugin] takeSourceMsg: friend.getChatHistory -> ${!!source}`)
        }
    }
    if (!source) {
        if (replyMessageId && e.group?.getChatHistory) {
            source = (await e.group.getChatHistory(replyMessageId, 1))?.pop()
            logger.info(`[AI-Plugin] takeSourceMsg: replySeg fallback(id=${replyMessageId}) -> ${!!source}, msgCount=${source?.message?.length}`)
        } else {
            logger.info(`[AI-Plugin] takeSourceMsg: all methods failed, replySeg=${!!replySeg}, replySegId=${replyMessageId || undefined}, hasGroup=${!!e.group?.getChatHistory}`)
        }
    }
    if (!source) return false
    const messageScope = e.group_id
        ? String(e.group_id)
        : (e.user_id ? `private:${e.user_id}` : '')
    source = await hydrateCachedForwardMessage(source, messageScope, replyMessageId, {
        botUserId: e.self_id || e.bot?.uin || e.bot?.self_id || (typeof Bot !== 'undefined' ? Bot.uin : '')
    })
    if (img) {
        const imgArr = source.message?.filter(s => s.type === "image" && s.url).map(s => s.url) || []
        return imgArr.length > 0 ? imgArr : false
    }
    return source
}

export function normalizeModelGroup(value, fallback = 'flash') {
    const raw = String(value || '').trim().toLowerCase()
    if (raw === 'flash' || raw === 'f') return 'flash'
    if (raw === 'pro' || raw === 'p') return 'pro'
    if (raw === 'ultra' || raw === 'u') return 'ultra'
    const fb = String(fallback || '').trim().toLowerCase()
    if (fb === 'pro' || fb === 'p') return 'pro'
    if (fb === 'ultra' || fb === 'u') return 'ultra'
    return 'flash'
}

export function hasExplicitModelGroup(prefix) {
    if (!prefix) return false
    const p = String(prefix).toLowerCase().replace(/[vnw]/g, '')
    return ['flash', 'f', 'pro', 'p', 'ultra', 'u'].includes(p)
}

export function resolveModelGroup(prefix, fallback = Config.DEFAULT_MODEL_GROUP) {
    const defaultGroup = normalizeModelGroup(fallback, 'flash')
    if (!prefix) return defaultGroup
    // 剥离 chat 临时 flag（v/n/w），保留 f 作为 Flash 模型组前缀。
    const p = String(prefix).toLowerCase().replace(/[vnw]/g, '')
    if (!p) return defaultGroup
    return normalizeModelGroup(p, defaultGroup)
}

export function resolveModelDisplay(modelGroupKey) {
    if (modelGroupKey === 'pro') return 'Pro'
    if (modelGroupKey === 'ultra') return 'Ultra'
    return 'Flash'
}

export function parseModelGroup(e) {
    let modelGroupKey = normalizeModelGroup(Config.DEFAULT_MODEL_GROUP, 'flash')
    let cleanedMsg = e.msg

    const match = e.msg.match(/^#([a-zA-Z0-9]*)(.*)/)

    if (match) {
        const prefix = match[1].toLowerCase()
        const commandAndArgs = match[2]

        modelGroupKey = resolveModelGroup(prefix, Config.DEFAULT_MODEL_GROUP)

        if (hasExplicitModelGroup(prefix)) {
            cleanedMsg = `#${commandAndArgs}`
        }
    }

    return { modelGroupKey, cleanedMsg }
}

// 确保目录存在（如果不存在则递归创建）
export function ensureDir(dirPath) {
    if (!fs.existsSync(dirPath)) {
        fs.mkdirSync(dirPath, { recursive: true })
    }
}
