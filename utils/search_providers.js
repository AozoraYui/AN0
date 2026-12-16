import { createTimeoutSignal, fetchWithProxy, isAbortError, readResponseBodyTextLimited, throwIfAborted } from './common.js'

const DEFAULT_PROVIDER_TIMEOUT_MS = 25000
const MAX_PROVIDER_RESPONSE_BYTES = 2 * 1024 * 1024
const MAX_RESULT_CONTENT_CHARS = 4000
const DEEPSEEK_ORIGINAL_QUESTION_MAX_CHARS = 128

const PROVIDERS = {
    tavily: {
        name: 'Tavily',
        apiKeyEnv: 'TAVILY_API_KEY',
        keyless: true
    },
    exa: {
        name: 'Exa',
        apiKeyEnv: 'EXA_API_KEY',
        keyless: false
    },
    firecrawl: {
        name: 'Firecrawl',
        apiKeyEnv: 'FIRECRAWL_API_KEY',
        keyless: false
    },
    searxng: {
        name: 'SearXNG',
        apiKeyEnv: 'SEARXNG_API_KEY',
        keyless: true,
        requiresBaseUrl: true
    },
    deepseek: {
        name: 'DeepSeek Search',
        apiKeyEnv: 'DEEPSEEK_API_KEY',
        keyless: false,
        defaultBaseUrl: 'https://api.deepseek.com/v1/tools'
    },
    bocha: {
        name: '博查',
        apiKeyEnv: 'BOCHA_API_KEY',
        keyless: false,
        defaultBaseUrl: 'https://api.bochaai.com/v1/web-search'
    },
    zhipu: {
        name: '智谱搜索',
        apiKeyEnv: 'ZHIPU_API_KEY',
        keyless: false,
        defaultBaseUrl: 'https://open.bigmodel.cn/api/paas/v4/web_search'
    }
}

function asText(value = '') {
    return String(value ?? '').trim()
}

function positiveInteger(value, fallback, min = 1, max = 50) {
    const number = Number(value)
    if (!Number.isFinite(number)) return fallback
    return Math.min(max, Math.max(min, Math.floor(number)))
}

function normalizeProviderId(value = '') {
    return asText(value).toLowerCase().replace(/[^a-z0-9_-]/g, '')
}

function resolveApiKey(config = {}) {
    const direct = asText(config.api_key)
    if (direct) return direct
    const envName = asText(config.api_key_env)
    if (envName && asText(process.env[envName])) return asText(process.env[envName])
    const defaultEnv = PROVIDERS[config.provider]?.apiKeyEnv
    if (defaultEnv && asText(process.env[defaultEnv])) return asText(process.env[defaultEnv])
    return ''
}

function normalizeBaseUrl(value = '', fallback = '') {
    const raw = asText(value) || asText(fallback)
    if (!raw) return ''
    try {
        const parsed = new URL(raw)
        if (!['http:', 'https:'].includes(parsed.protocol)) return ''
        return parsed.toString().replace(/\/+$/, '')
    } catch {
        return ''
    }
}

function isLoopbackBaseUrl(rawUrl = '') {
    try {
        const host = new URL(rawUrl).hostname.toLowerCase()
        return host === 'localhost' || host === '127.0.0.1' || host === '::1' || host === '[::1]'
    } catch {
        return false
    }
}

export function normalizeSearchProviderMode(value = 'api_first') {
    const mode = asText(value).toLowerCase()
    return ['api_first', 'hybrid', 'html_only', 'api_only'].includes(mode) ? mode : 'api_first'
}

export function normalizeSearchProviderConfigs(rawConfig = {}) {
    const source = rawConfig?.search_providers ?? rawConfig?.searchProviders ?? []
    const entries = Array.isArray(source) ? source : []
    const seen = new Set()
    const providers = []

    for (const entry of entries) {
        const raw = typeof entry === 'string' ? { provider: entry } : entry
        if (!raw || typeof raw !== 'object' || raw.enabled === false) continue
        const provider = normalizeProviderId(raw.provider || raw.id || raw.name)
        const definition = PROVIDERS[provider]
        if (!definition || seen.has(provider)) continue
        seen.add(provider)
        const apiKey = resolveApiKey({ ...raw, provider })
        const baseUrl = normalizeBaseUrl(raw.base_url ?? raw.baseUrl ?? raw.url, definition.defaultBaseUrl)
        const configured = definition.requiresBaseUrl
            ? Boolean(baseUrl)
            : (Boolean(apiKey) || definition.keyless === true)
        providers.push({
            provider,
            name: definition.name,
            apiKey,
            baseUrl,
            searchEngine: asText(raw.search_engine ?? raw.searchEngine),
            configured,
            keyless: definition.keyless === true && !apiKey,
            timeoutMs: positiveInteger(raw.timeout_ms ?? raw.timeoutMs, DEFAULT_PROVIDER_TIMEOUT_MS, 1000, 60000),
            maxResults: positiveInteger(raw.max_results ?? raw.maxResults, 8, 1, 20)
        })
    }
    return providers
}

function normalizePublished(value) {
    if (value === undefined || value === null || value === '') return undefined
    const timestamp = typeof value === 'number' ? value : Date.parse(String(value))
    return Number.isFinite(timestamp) ? timestamp : undefined
}

function truncateContent(value = '') {
    const text = asText(value)
    return text.length > MAX_RESULT_CONTENT_CHARS ? text.slice(0, MAX_RESULT_CONTENT_CHARS) : text
}

function normalizeResults(providerName, items = []) {
    const results = []
    const seen = new Set()
    for (const item of Array.isArray(items) ? items : []) {
        const url = asText(item?.url || item?.link)
        if (!/^https?:\/\//i.test(url) || seen.has(url)) continue
        seen.add(url)
        const summary = truncateContent(item?.summary)
        const content = truncateContent(summary || item?.content || item?.text || item?.markdown || item?.description || item?.snippet)
        const snippet = truncateContent(item?.snippet || item?.description || content)
        const result = {
            title: asText(item?.title || item?.name || url),
            url,
            snippet: summary || snippet || '无摘要',
            source: providerName,
            providerContent: content
        }
        const published = normalizePublished(
            item?.publishedDate ?? item?.published_date ?? item?.published ?? item?.datePublished ?? item?.date ?? item?.publish_date
        )
        if (published !== undefined) result.publishedAt = published
        results.push(result)
    }
    return results
}

async function readProviderResponse(response, providerName) {
    const retryAfterRaw = response?.headers?.get?.('retry-after')
    const retryAfterSeconds = Number(retryAfterRaw)
    const retryAfterDate = Number.isFinite(retryAfterSeconds) ? NaN : Date.parse(String(retryAfterRaw || ''))
    const retryAfterMs = Number.isFinite(retryAfterSeconds)
        ? retryAfterSeconds * 1000
        : (Number.isFinite(retryAfterDate) ? Math.max(0, retryAfterDate - Date.now()) : 0)
    if (!response?.ok) {
        const body = await response.text().catch(() => '')
        const error = new Error(`${providerName} HTTP ${response?.status || 'unknown'}: ${body.slice(0, 300)}`)
        error.status = Number(response?.status) || 0
        error.retryAfterMs = Number.isFinite(retryAfterMs) && retryAfterMs > 0 ? retryAfterMs : 0
        throw error
    }
    const text = await readResponseBodyTextLimited(response, MAX_PROVIDER_RESPONSE_BYTES)
    try {
        return JSON.parse(text)
    } catch {
        throw new Error(`${providerName} 返回了无法解析的 JSON`)
    }
}

async function executeTavily(config, query, count, options) {
    const headers = {
        'Content-Type': 'application/json',
        'Accept': 'application/json'
    }
    if (config.apiKey) headers.Authorization = `Bearer ${config.apiKey}`
    else headers['X-Tavily-Access-Mode'] = 'keyless'
    const response = await options.fetchImpl('https://api.tavily.com/search', {
        method: 'POST',
        headers,
        body: JSON.stringify({
            query,
            search_depth: 'basic',
            chunks_per_source: 3,
            max_results: Math.min(count, config.maxResults),
            include_answer: false,
            include_raw_content: false
        }),
        signal: createTimeoutSignal(config.timeoutMs, options.signal),
        timeout: config.timeoutMs,
        autoDetectProxy: true,
        maxResponseBytes: MAX_PROVIDER_RESPONSE_BYTES
    })
    const data = await readProviderResponse(response, 'Tavily')
    return normalizeResults(config.name, data?.results)
}

async function executeExa(config, query, count, options) {
    if (!config.apiKey) throw new Error('Exa 缺少 API Key')
    const response = await options.fetchImpl('https://api.exa.ai/search', {
        method: 'POST',
        headers: {
            'Content-Type': 'application/json',
            'Accept': 'application/json',
            'x-api-key': config.apiKey
        },
        body: JSON.stringify({
            query,
            numResults: Math.min(count, config.maxResults),
            contents: {
                text: { maxCharacters: MAX_RESULT_CONTENT_CHARS },
                highlights: { numSentences: 3 }
            }
        }),
        signal: createTimeoutSignal(config.timeoutMs, options.signal),
        timeout: config.timeoutMs,
        autoDetectProxy: true,
        maxResponseBytes: MAX_PROVIDER_RESPONSE_BYTES
    })
    const data = await readProviderResponse(response, 'Exa')
    const results = normalizeResults(config.name, data?.results)
    for (const result of results) {
        const source = data?.results?.find(item => item?.url === result.url)
        const highlights = Array.isArray(source?.highlights) ? source.highlights.filter(Boolean).join('\n') : ''
        if (!result.providerContent && highlights) {
            result.providerContent = truncateContent(highlights)
            result.snippet = result.providerContent
        }
    }
    return results
}

async function executeFirecrawl(config, query, count, options) {
    if (!config.apiKey) throw new Error('Firecrawl 缺少 API Key')
    const response = await options.fetchImpl('https://api.firecrawl.dev/v2/search', {
        method: 'POST',
        headers: {
            'Content-Type': 'application/json',
            'Accept': 'application/json',
            'Authorization': `Bearer ${config.apiKey}`
        },
        body: JSON.stringify({
            query,
            limit: Math.min(count, config.maxResults),
            sources: ['web'],
            scrapeOptions: {
                formats: ['markdown'],
                onlyMainContent: true
            }
        }),
        signal: createTimeoutSignal(config.timeoutMs, options.signal),
        timeout: config.timeoutMs,
        autoDetectProxy: true,
        maxResponseBytes: MAX_PROVIDER_RESPONSE_BYTES
    })
    const data = await readProviderResponse(response, 'Firecrawl')
    const items = Array.isArray(data?.data?.web)
        ? data.data.web
        : (Array.isArray(data?.data) ? data.data : data?.web)
    return normalizeResults(config.name, items)
}

async function executeSearxng(config, query, count, options) {
    if (!config.baseUrl) throw new Error('SearXNG 缺少 base_url')
    const endpoint = new URL(config.baseUrl.endsWith('/search') ? config.baseUrl : `${config.baseUrl}/search`)
    endpoint.searchParams.set('q', query)
    endpoint.searchParams.set('format', 'json')
    const headers = { 'Accept': 'application/json' }
    if (config.apiKey) headers.Authorization = `Bearer ${config.apiKey}`
    const loopback = isLoopbackBaseUrl(endpoint.toString())
    const response = await options.fetchImpl(endpoint.toString(), {
        method: 'GET',
        headers,
        signal: createTimeoutSignal(config.timeoutMs, options.signal),
        timeout: config.timeoutMs,
        disableProxy: loopback,
        allowPrivateNetwork: loopback,
        allowConfiguredPrivateNetwork: true,
        autoDetectProxy: !loopback,
        maxResponseBytes: MAX_PROVIDER_RESPONSE_BYTES
    })
    const data = await readProviderResponse(response, 'SearXNG')
    return normalizeResults(config.name, (Array.isArray(data?.results) ? data.results : []).slice(0, Math.min(count, config.maxResults)))
}

async function executeDeepSeekSearch(config, query, count, options) {
    if (!config.apiKey) throw new Error('DeepSeek Search 缺少 API Key')
    const base = config.baseUrl || PROVIDERS.deepseek.defaultBaseUrl
    const endpoint = base.endsWith('/search') ? base : `${base}/search`
    const oriQuestion = asText(options.originalQuestion).replace(/\s+/g, ' ').slice(0, DEEPSEEK_ORIGINAL_QUESTION_MAX_CHARS)
    const body = {
        query,
        count: Math.min(count, config.maxResults),
        need_content: false,
        ...(oriQuestion ? { ori_question: oriQuestion } : {})
    }
    const response = await options.fetchImpl(endpoint, {
        method: 'POST',
        redirect: 'manual',
        headers: {
            'Content-Type': 'application/json',
            'Accept': 'application/json',
            'Authorization': `Bearer ${config.apiKey}`
        },
        body: JSON.stringify(body),
        signal: createTimeoutSignal(config.timeoutMs, options.signal),
        timeout: config.timeoutMs,
        autoDetectProxy: false,
        maxResponseBytes: MAX_PROVIDER_RESPONSE_BYTES
    })
    if (response?.status >= 300 && response?.status < 400) {
        throw new Error(`DeepSeek Search 拒绝重定向响应 (HTTP ${response.status})`)
    }
    const data = await readProviderResponse(response, 'DeepSeek Search')
    return normalizeResults(config.name, data?.results)
}

async function executeBocha(config, query, count, options) {
    if (!config.apiKey) throw new Error('博查搜索缺少 API Key')
    const endpoint = config.baseUrl || PROVIDERS.bocha.defaultBaseUrl
    const response = await options.fetchImpl(endpoint, {
        method: 'POST',
        headers: {
            'Content-Type': 'application/json',
            'Accept': 'application/json',
            'Authorization': `Bearer ${config.apiKey}`
        },
        body: JSON.stringify({
            query,
            summary: true,
            count: Math.min(count, config.maxResults)
        }),
        signal: createTimeoutSignal(config.timeoutMs, options.signal),
        timeout: config.timeoutMs,
        autoDetectProxy: false,
        maxResponseBytes: MAX_PROVIDER_RESPONSE_BYTES
    })
    const data = await readProviderResponse(response, '博查')
    const items = data?.data?.webPages?.value || data?.webPages?.value || data?.results || []
    return normalizeResults(config.name, items)
}

async function executeZhipu(config, query, count, options) {
    if (!config.apiKey) throw new Error('智谱搜索缺少 API Key')
    const endpoint = config.baseUrl || PROVIDERS.zhipu.defaultBaseUrl
    const response = await options.fetchImpl(endpoint, {
        method: 'POST',
        headers: {
            'Content-Type': 'application/json',
            'Accept': 'application/json',
            'Authorization': `Bearer ${config.apiKey}`
        },
        body: JSON.stringify({
            search_engine: config.searchEngine || 'search_std',
            search_query: query,
            count: Math.min(count, config.maxResults)
        }),
        signal: createTimeoutSignal(config.timeoutMs, options.signal),
        timeout: config.timeoutMs,
        autoDetectProxy: false,
        maxResponseBytes: MAX_PROVIDER_RESPONSE_BYTES
    })
    const data = await readProviderResponse(response, '智谱搜索')
    const items = (Array.isArray(data?.search_result) ? data.search_result : []).map(item => ({
        title: item?.title,
        url: item?.link || item?.url,
        snippet: item?.content || item?.snippet,
        published_date: item?.publish_date
    }))
    return normalizeResults(config.name, items)
}

export async function executeSearchProvider(config = {}, query = '', count = 8, options = {}) {
    throwIfAborted(options.signal)
    const value = asText(query)
    if (!value) return []
    if (!config.configured) throw new Error(`${config.name || config.provider} 未配置凭据或地址`)
    const fetchImpl = options.fetchImpl || fetchWithProxy
    const requestOptions = { ...options, fetchImpl }
    if (config.provider === 'tavily') return executeTavily(config, value, count, requestOptions)
    if (config.provider === 'exa') return executeExa(config, value, count, requestOptions)
    if (config.provider === 'firecrawl') return executeFirecrawl(config, value, count, requestOptions)
    if (config.provider === 'searxng') return executeSearxng(config, value, count, requestOptions)
    if (config.provider === 'deepseek') return executeDeepSeekSearch(config, value, count, requestOptions)
    if (config.provider === 'bocha') return executeBocha(config, value, count, requestOptions)
    if (config.provider === 'zhipu') return executeZhipu(config, value, count, requestOptions)
    throw new Error(`不支持的搜索 provider: ${config.provider}`)
}

export function isSearchProviderAbort(error, signal) {
    return error?.code === 'AGENT_CANCELLED' || isAbortError(error, signal)
}

export { PROVIDERS as SEARCH_PROVIDER_DEFINITIONS }
