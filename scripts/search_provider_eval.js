import assert from 'node:assert/strict'

globalThis.logger = { debug() {}, info() {}, warn() {}, error() {} }

const {
    executeSearchProvider,
    normalizeSearchProviderConfigs,
    normalizeSearchProviderMode
} = await import('../utils/search_providers.js')

function response(data, options = {}) {
    return {
        ok: options.ok !== false,
        status: options.status || 200,
        headers: {
            get(name) {
                return String(name).toLowerCase() === 'retry-after' ? options.retryAfter || null : null
            }
        },
        async text() {
            return JSON.stringify(data)
        }
    }
}

const configs = normalizeSearchProviderConfigs({
    search_providers: [
        { provider: 'tavily', api_key: 'tavily-key', max_results: 6 },
        { provider: 'exa', api_key: 'exa-key', timeout_ms: 12000 },
        { provider: 'firecrawl', api_key_env: 'AI_PLUGIN_UNSET_FIRECRAWL_KEY' },
        { provider: 'unknown', api_key: 'ignored' }
    ]
})
assert.deepEqual(configs.map(item => item.provider), ['tavily', 'exa', 'firecrawl'])
assert.equal(configs[0].maxResults, 6)
assert.equal(configs[1].timeoutMs, 12000)
assert.equal(configs[2].configured, false)
assert.equal(normalizeSearchProviderMode('hybrid'), 'hybrid')
assert.equal(normalizeSearchProviderMode('invalid'), 'api_first')

let tavilyRequest = null
const tavilyResults = await executeSearchProvider(configs[0], '测试查询', 8, {
    async fetchImpl(url, options) {
        tavilyRequest = { url, options }
        return response({
            results: [
                { title: 'Tavily 结果', url: 'https://example.com/tavily', content: 'Tavily 返回的正文内容', published_date: '2026-10-20' },
                { title: '重复结果', url: 'https://example.com/tavily', content: '重复内容' }
            ]
        })
    }
})
assert.equal(tavilyRequest.url, 'https://api.tavily.com/search')
assert.equal(tavilyRequest.options.headers.Authorization, 'Bearer tavily-key')
assert.equal(tavilyResults.length, 1)
assert.equal(tavilyResults[0].source, 'Tavily')
assert.match(tavilyResults[0].snippet, /正文内容/)
assert.equal(Number.isFinite(tavilyResults[0].publishedAt), true)

const keylessConfig = normalizeSearchProviderConfigs({ search_providers: ['tavily'] })[0]
let keylessHeaders = null
await executeSearchProvider(keylessConfig, '无密钥查询', 3, {
    async fetchImpl(url, options) {
        keylessHeaders = options.headers
        return response({ results: [] })
    }
})
assert.equal(keylessHeaders['X-Tavily-Access-Mode'], 'keyless')
assert.equal(keylessHeaders.Authorization, undefined)

const exaResults = await executeSearchProvider(configs[1], 'Exa 查询', 5, {
    async fetchImpl(url, options) {
        assert.equal(url, 'https://api.exa.ai/search')
        assert.equal(options.headers['x-api-key'], 'exa-key')
        return response({
            results: [{ title: 'Exa 结果', url: 'https://example.com/exa', text: '', highlights: ['重点一', '重点二'] }]
        })
    }
})
assert.equal(exaResults[0].providerContent, '重点一\n重点二')

const firecrawlConfig = { ...configs[2], configured: true, apiKey: 'firecrawl-key' }
const firecrawlResults = await executeSearchProvider(firecrawlConfig, 'Firecrawl 查询', 5, {
    async fetchImpl(url, options) {
        assert.equal(url, 'https://api.firecrawl.dev/v2/search')
        assert.equal(options.headers.Authorization, 'Bearer firecrawl-key')
        return response({
            data: {
                web: [{ title: 'Firecrawl 结果', url: 'https://example.com/firecrawl', description: '抓取摘要' }]
            }
        })
    }
})
assert.equal(firecrawlResults[0].snippet, '抓取摘要')

await assert.rejects(
    () => executeSearchProvider(configs[0], '限流查询', 5, {
        async fetchImpl() {
            return response({ error: 'rate limited' }, { ok: false, status: 429, retryAfter: '3' })
        }
    }),
    error => error.status === 429 && error.retryAfterMs === 3000
)


// 扩展 provider: searxng / deepseek / bocha / zhipu
const extraConfigs = normalizeSearchProviderConfigs({
    search_providers: [
        { provider: 'searxng', base_url: 'http://127.0.0.1:8888/' },
        { provider: 'deepseek', api_key: 'ds-key', max_results: 5 },
        { provider: 'bocha', api_key: 'bocha-key' },
        { provider: 'zhipu', api_key: 'zhipu-key', search_engine: 'search_pro' }
    ]
})
assert.deepEqual(extraConfigs.map(item => item.provider), ['searxng', 'deepseek', 'bocha', 'zhipu'])
assert.equal(extraConfigs[0].configured, true)

let searxReq = null
const searxResults = await executeSearchProvider(extraConfigs[0], '本地测试', 5, {
    async fetchImpl(url, options) {
        searxReq = { url, options }
        return response({
            results: [{ title: 'SearXNG 标题', url: 'https://example.com/sx', content: 'SearXNG 摘要', publishedDate: '2026-12-16' }]
        })
    }
})
assert.match(searxReq.url, /^http:\/\/127\.0\.0\.1:8888\/search\?q=.*&format=json$/)
assert.equal(searxReq.options.disableProxy, true)
assert.equal(searxResults.length, 1)
assert.equal(searxResults[0].source, 'SearXNG')

let dsReq = null
const dsResults = await executeSearchProvider(extraConfigs[1], '澎湃OS4', 5, {
    originalQuestion: '请帮我查一下小米13 Pro 澎湃OS4 推送计划',
    async fetchImpl(url, options) {
        dsReq = { url, options }
        return response({
            results: [{
                title: 'IT之家报道',
                url: 'https://www.ithome.com/1/026/898.htm',
                snippet: '短摘要',
                summary: '# 详细摘要内容',
                date: '2026-11-12T16:00:00+00:00'
            }]
        })
    }
})
assert.equal(dsReq.url, 'https://api.deepseek.com/v1/tools/search')
assert.equal(dsReq.options.redirect, 'manual')
assert.equal(JSON.parse(dsReq.options.body).ori_question, '请帮我查一下小米13 Pro 澎湃OS4 推送计划')
assert.equal(dsResults[0].snippet, '# 详细摘要内容')
assert.equal(Number.isFinite(dsResults[0].publishedAt), true)

await assert.rejects(
    () => executeSearchProvider(extraConfigs[1], 'redirect test', 5, {
        async fetchImpl() {
            return response({}, { ok: false, status: 302 })
        }
    }),
    /拒绝重定向/
)

const bochaResults = await executeSearchProvider(extraConfigs[2], '金价', 5, {
    async fetchImpl(url) {
        assert.equal(url, 'https://api.bochaai.com/v1/web-search')
        return response({
            data: { webPages: { value: [{ name: '金投网', url: 'https://m.cngold.org/a', summary: '今日金价摘要', datePublished: '2026-12-16' }] } }
        })
    }
})
assert.equal(bochaResults[0].title, '金投网')

const zhipuResults = await executeSearchProvider(extraConfigs[3], '金价', 5, {
    async fetchImpl(url, options) {
        assert.equal(url, 'https://open.bigmodel.cn/api/paas/v4/web_search')
        assert.equal(JSON.parse(options.body).search_engine, 'search_pro')
        return response({
            search_result: [{ title: '智谱结果', link: 'https://example.com/zp', content: '智谱摘要', publish_date: '2026-12-16' }]
        })
    }
})
assert.equal(zhipuResults[0].url, 'https://example.com/zp')

console.log('Search provider eval: passed')
