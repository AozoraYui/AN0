const SEARCH_REDIRECT_RULES = [
    ['baidu.com', /^\/link/i],
    ['so.com', /^\/link/i],
    ['sogou.com', /^\/link/i],
    ['bing.com', /^\/ck\/a/i],
    ['google.com', /^\/url/i]
]

const SEARCH_PAGE_RULES = [
    ['baidu.com', /^\/(?:s|search|ns)(?:\/|$)/i],
    ['bing.com', /^\/(?:search|images)(?:\/|$)/i],
    ['so.com', /^\/(?:s|search|ns)(?:\/|$)/i],
    ['ai.so.com', /^\/search(?:\/|$)/i],
    ['image.so.com', /^\/i/i],
    ['sogou.com', /^\/(?:web|news)(?:\/|$)/i],
    ['google.com', /^\/search/i],
    ['yahoo.com', /^\/search(?:\/|$)/i],
    ['duckduckgo.com', /^\/(?:html|search)(?:\/|$)/i],
    ['qq.com', /^\/page\/real\/search_news(?:\/|$)/i]
]

const ERROR_PAGE_PATTERNS = [
    /waerrpage/i,
    /^\/(?:404|403|500|502|503|error|errors|error[-_]?page)(?:\.(?:html?|php|aspx?|jsp))?\/?$/i,
    /(?:^|\/)(?:404|403|500|error[-_]?page|captcha|challenge-platform)(?:\.(?:html?|php|aspx?|jsp))?(?:\/|$|\?)/i,
    /^\/(?:cdn-cgi\/challenge-platform|captcha|verify(?:\.(?:html?|php))?)\/?(?:\?|$)/i
]

const TERMINAL_WEB_BLOCK_PATTERNS = [
    /(?:SSRF|本机或内网|内网地址|私有(?:局域网|网络|IP)|localhost|私有地址|本地地址|局域网地址)[\s\S]{0,80}(?:阻止|拦截|禁止|拒绝|无法访问|不能访问|不允许)/i,
    /(?:阻止|拦截|禁止|拒绝|无法访问|不能访问|不允许)[\s\S]{0,80}(?:SSRF|本机或内网|内网地址|私有(?:局域网|网络|IP)|localhost|私有地址|本地地址|局域网地址)/i
]

const ERROR_CONTENT_PATTERNS = [
    /(?:页面不存在|内容不存在|访问异常|访问过于频繁|请完成验证|安全验证|验证码|升级后访问|系统繁忙|请求错误|禁止访问|access denied|page not found|just a moment|enable javascript and cookies)/i,
    /(?:waerrpage|error[_ -]?page|captcha|challenge-platform)/i
]

export function hasExplicitTerminalWebBlockResponse(text = '') {
    return TERMINAL_WEB_BLOCK_PATTERNS.some(pattern => pattern.test(String(text || '')))
}

const AUTHORITATIVE_DOMAIN_SUFFIXES = [
    '.gov',
    '.gov.cn',
    '.edu',
    '.edu.cn',
    '.mil',
    '.mil.cn'
]

const KNOWN_OFFICIAL_DOMAINS = new Set([
    'mi.com',
    'xiaomi.com',
    'apple.com',
    'microsoft.com',
    'windows.com',
    'google.com',
    'android.com',
    'openai.com',
    'huawei.com',
    'honor.com',
    'tencent.com',
    'qq.com'
])

const OFFICIAL_QUERY_DOMAIN_HINTS = [
    { pattern: /(?:小米|红米|澎湃|hyperos|miui)/i, domains: ['mi.com', 'xiaomi.com'] },
    { pattern: /(?:华为|鸿蒙|harmonyos)/i, domains: ['huawei.com'] },
    { pattern: /(?:荣耀|magicos)/i, domains: ['honor.com'] },
    { pattern: /(?:苹果|iphone|ipad|ios|macos)/i, domains: ['apple.com'] },
    { pattern: /(?:微软|windows|xbox|office)/i, domains: ['microsoft.com', 'windows.com'] },
    { pattern: /(?:谷歌|google|安卓|android|pixel)/i, domains: ['google.com', 'android.com'] },
    { pattern: /(?:openai|chatgpt)/i, domains: ['openai.com'] },
    { pattern: /(?:腾讯|微信|qq|企鹅)/i, domains: ['tencent.com', 'qq.com'] }
]

const WEAK_LANDING_PATHS = new Set(['', '/', '/home', '/index', '/index.html', '/default.html'])
const WEAK_UTILITY_PATH_PATTERN = /^\/(?:about(?:\/index\.html)?|download(?:s)?|service|c\/service|help_center|category|categories|open(?:\/index\.html)?|shop|store|mall|mihome|search|login|signin|signup|register|contact)(?:\/|$)/i

function isWeakLandingOrUtilityPath(pathname = '') {
    const normalized = String(pathname || '').toLowerCase()
    return WEAK_LANDING_PATHS.has(normalized) || WEAK_UTILITY_PATH_PATTERN.test(normalized)
}

function normalizeHost(hostname = '') {
    return String(hostname || '').toLowerCase().replace(/^www\./, '')
}

export function isLikelyAuthoritativeWebDomain(domain = '') {
    const host = normalizeHost(domain)
    if (!host) return false
    return getWebSourceAuthority(host).tier === 'official'
}

export function getOfficialSearchDomains(query = '') {
    const value = String(query || '')
    const domains = []
    for (const hint of OFFICIAL_QUERY_DOMAIN_HINTS) {
        if (!hint.pattern.test(value)) continue
        for (const domain of hint.domains) {
            if (!domains.includes(domain)) domains.push(domain)
        }
    }
    return domains.slice(0, 3)
}

export function getWebSourceAuthority(domain = '') {
    const host = normalizeHost(domain)
    if (!host) return { tier: 'unknown', score: 0, reason: '缺少有效域名' }
    if (KNOWN_OFFICIAL_DOMAINS.has(host) || [...KNOWN_OFFICIAL_DOMAINS].some(root => host.endsWith(`.${root}`))) {
        return { tier: 'official', score: 100, reason: '已知厂商或产品官方域名' }
    }
    if (AUTHORITATIVE_DOMAIN_SUFFIXES.some(suffix => host === suffix.slice(1) || host.endsWith(suffix) || host.includes(`${suffix}.`))) {
        return { tier: 'official', score: 100, reason: '公共机构、教育或军事权威域名' }
    }
    if (host.split('.').some(part => /^(?:official|gov|government|edu|university|museum)$/i.test(part))) {
        return { tier: 'claimed_official', score: 55, reason: '域名包含疑似官方标识，但未能确认所属机构' }
    }
    if (/(?:^|\.)(?:news|finance|tech|media|sohu|sina|toutiao|weibo|zhihu)\./i.test(host)) {
        return { tier: 'media', score: 25, reason: '媒体或内容平台域名，需回溯原始来源' }
    }
    return { tier: 'unknown', score: 10, reason: '未识别为权威或原始发布域名' }
}

export function buildWebResearchRequirements(instruction = '') {
    const value = String(instruction || '').replace(/\s+/g, ' ').trim()
    const asksCompleteList = /(?:(?:全部|完整|所有|全量).{0,8}(?:名单|列表|清单)|(?:名单|列表|清单).{0,8}(?:全部|完整|所有|全量)|(?:列出|列一下|整理|汇总|给我|发给我|查一下|查下|查询|搜索|检索).{0,12}(?:(?:全部|完整|所有|全量|每个|每一款).{0,6})?(?:升级|适配|推送)?(?:机型|型号|条目|项目|步骤|文件|成员|名单|列表|清单)|(?:全部|完整|所有|全量|每个|每一款).{0,8}(?:升级|适配|推送)?(?:机型|型号).{0,8}(?:名单|列表|清单|列出|列一下|整理|给我|发给我|有哪些|都有哪些))/i.test(value)
    const asksRolloutList = /(?:(?:升级|适配|推送|更新).{0,10}(?:名单|列表|计划|批次|机型|时间表|时间|安排)|(?:名单|列表|计划|批次|机型|时间表|时间|安排).{0,10}(?:升级|适配|推送|更新))/i.test(value)
    const asksStableRelease = /(?:正式版|稳定版|正式推送|stable\s+(?:release|build|rollout))/i.test(value)
    const asksFreshness = /(?:最新|目前|现在|当前|截至|实时|近期|今天|今日|昨天|明天|最近)/i.test(value)
    const asksFactCheck = /(?:核实|核查|查证|查真|真假|是否真实|是否属实|有没有发生|是否发生|是否存在)/i.test(value)
    const asksHighCredibility = /(?:可信|可靠|权威|原始|高质量|准确|严谨)/i.test(value)
    const hasResearchAction = /(?:联网|上网|搜索|搜一下|搜下|搜查|查一下|查下|查询|检索|核实|核查|查证|查真|确认一下|核对一下|找一下|找找)/i.test(value)
    const hasSourceRequest = /(?:官方(?:文档|说明|公告|来源|链接)|正式(?:文档|说明|公告|来源)|原始来源|权威来源|出处|链接|依据|证据)/i.test(value)
    const hasCurrentFactTopic = /(?:限制|配额|额度|tpm|rpm|费率|价格|版本|政策|条款|公告|通报|计划|发布|升级|适配|名单|推送|api|接口|文档|说明|配置)/i.test(value)
    const asksCurrentFact = (asksFreshness || hasSourceRequest) && hasCurrentFactTopic
    const asksResearchBackedAnalysis = asksHighCredibility
        && (hasResearchAction || asksCurrentFact || hasSourceRequest || asksFactCheck)
    const asksOfficialSource = (/(?:官方|正式|公告|通报|发布|升级|适配|名单|推送)/i.test(value)
        && (hasResearchAction || asksCurrentFact || asksCompleteList))
        || asksRolloutList
    const requiresAuthoritativeSource = asksRolloutList || (
        /(?:官方|正式(?:发布|公告|来源)?|官方来源|官方名单|官方说明)/i.test(value)
        && (hasResearchAction || asksCurrentFact || asksCompleteList)
    ) || (asksCompleteList && /(?:升级|适配|名单|推送|公告|通报|版本)/i.test(value))
        || asksResearchBackedAnalysis
    const asksSourceBackedFact = /(?:发布|升级|适配|名单|推送|版本|价格|政策|公告|通报|计划|限制|配额|额度|tpm|rpm|费率|条款)/i.test(value)
        && (hasResearchAction || asksCurrentFact || asksCompleteList || asksFactCheck)
    const scopeTerms = extractResearchScopeTerms(value)
    const requiresFetch = asksCompleteList || asksOfficialSource || asksSourceBackedFact || asksCurrentFact || asksFactCheck
    return {
        scopeTerms,
        asksCompleteList,
        asksRolloutList,
        asksStableRelease,
        asksOfficialSource,
        requiresAuthoritativeSource,
        asksSourceBackedFact,
        asksFreshness,
        asksFactCheck,
        asksHighCredibility,
        requiresFetch,
        preserveScope: requiresFetch && (scopeTerms.length > 0 || asksCompleteList),
        requiresIndependentConfirmation: asksFactCheck || asksResearchBackedAnalysis
    }
}

export function hasInsufficientWebEvidenceForRequirements(state = {}, requirements = {}) {
    if (!requirements?.requiresFetch) return false
    if (Number(state.usableFetchCount) <= 0) return true
    const independentFetchedDomainCount = Number(
        state.independentFetchedDomainCount
        || (Array.isArray(state.fetchedSourceDomains) ? state.fetchedSourceDomains.length : 0)
    )
    if (requirements.requiresIndependentConfirmation && independentFetchedDomainCount < 2) return true
    if (requirements.requiresAuthoritativeSource || (requirements.asksOfficialSource && requirements.asksCompleteList && state.authoritativeSourceRequired === true)) {
        const authoritativeDomains = state.fetchedAuthoritativeDomains || state.fetchedOfficialDomains || []
        if (!Array.isArray(authoritativeDomains) || authoritativeDomains.length === 0) return true
    }
    if (requirements.asksCompleteList) {
        if (state.coverage !== 'complete') return true
        if (Number(state.coverageSources || 0) < 1) return true
    }
    if (requirements.asksStableRelease && Number(state.stableFetchCount || 0) < 1) return true
    return false
}

export function extractResearchScopeTerms(text = '') {
    const value = String(text || '')
    const terms = new Set()
    for (const match of value.matchAll(/[A-Za-z][A-Za-z0-9._-]*\d[A-Za-z0-9._-]*/g)) {
        terms.add(match[0].toLowerCase())
    }
    for (const match of value.matchAll(/\b(?:v|ver|version|第)\s*\d+(?:\.\d+){0,3}\b/gi)) {
        terms.add(match[0].replace(/\s+/g, '').toLowerCase())
    }
    for (const match of value.matchAll(/[“「『"]([^”」』"]{2,40})[”」』"]/g)) {
        const term = match[1].replace(/\s+/g, ' ').trim().toLowerCase()
        if (term) terms.add(term)
    }
    return [...terms].slice(0, 12)
}

function safeUrl(rawUrl = '') {
    try {
        return new URL(String(rawUrl || '').trim())
    } catch {
        return null
    }
}

function matchesRule(url, rules) {
    const host = normalizeHost(url?.hostname)
    const path = url?.pathname || '/'
    return rules.some(([domain, pattern]) => (host === domain || host.endsWith(`.${domain}`)) && pattern.test(path))
}

function compactText(value = '') {
    return String(value || '')
        .replace(/【网页[^】]*】/g, ' ')
        .replace(/【网页内容结束】/g, ' ')
        .replace(/\s+/g, ' ')
        .trim()
}

function stableUrlKey(rawUrl = '') {
    const url = safeUrl(rawUrl)
    if (!url) return ''
    url.hash = ''
    for (const key of [...url.searchParams.keys()]) {
        if (/^(?:utm_.+|from|source|spm|ref|refer|tracking|share|share_source|timestamp|signature|src|new|ver|appid)$/i.test(key)) {
            url.searchParams.delete(key)
        }
    }
    url.hostname = normalizeHost(url.hostname)
    if (url.pathname !== '/') url.pathname = url.pathname.replace(/\/+$/, '')
    return url.toString()
}

export function normalizeWebUrlKey(rawUrl = '') {
    return stableUrlKey(rawUrl)
}

export function scoreWebSourceCandidate(item = {}, query = '') {
    const url = item?.url || item?.pageUrl || ''
    const urlInfo = classifyWebUrl(url)
    if (!urlInfo.direct) return { score: -1000, tier: 'unusable', reasons: [urlInfo.reason] }
    const title = compactText(item?.title || '')
    const snippet = compactText(item?.snippet || '')
    const parsed = safeUrl(url)
    const normalizedQuery = compactText(query).toLowerCase()
    const haystack = (title + ' ' + snippet).toLowerCase()
    const authority = getWebSourceAuthority(urlInfo.domain)
    let score = 20
    const reasons = ['直接来源']
    const relevanceScore = Number(item?.relevanceScore)
    if (Number.isFinite(relevanceScore)) {
        score += Math.min(45, Math.max(0, relevanceScore))
        reasons.push('相关性' + Math.round(relevanceScore))
    }
    const engineHits = Number(item?.engineHits || 0)
    if (engineHits > 1) {
        score += Math.min(12, (engineHits - 1) * 4)
        reasons.push('多个搜索引擎同时命中' + engineHits + '次')
    }
    if (normalizedQuery && haystack.includes(normalizedQuery)) {
        score += 8
        reasons.push('标题或摘要覆盖完整查询')
    }
    if (snippet.length >= 80) score += 8
    else if (snippet.length >= 24) score += 3
    else reasons.push('摘要较短')
    const weakPath = Boolean(parsed && isWeakLandingOrUtilityPath(parsed.pathname))
    if (authority.tier === 'official') {
        score += weakPath ? 5 : 35
        reasons.push(weakPath ? '官方域名但属于首页或功能页' : '已识别为官方或公共权威域名')
    } else if (authority.tier === 'claimed_official') {
        score += weakPath ? 2 : 8
        reasons.push('域名带有疑似官方标识，仍需核验')
    } else if (authority.tier === 'media') {
        reasons.push('媒体或内容平台，仅作转述线索')
    }
    if (weakPath) {
        score -= 30
        reasons.push('站点首页或非正文功能页')
    } else if (parsed && /\/(?:article|news|post|detail|content|report|notice|announcement|blog|release|p|a|docs?)\b/i.test(parsed.pathname)) {
        score += 6
        reasons.push('疑似正文路径')
    }
    if (/(?:官方|公告|通报|通知|发布说明|完整名单|升级名单|适配名单)/i.test(title + ' ' + snippet)) {
        score += 6
        reasons.push('标题或摘要带研究任务信号')
    }
    const tier = weakPath
        ? 'landing'
        : (authority.tier === 'official'
            ? 'authoritative'
            : (authority.tier === 'media' ? 'media' : 'direct'))
    return { score, tier, authorityTier: authority.tier, authorityScore: authority.score, reasons }
}

export function classifyWebUrl(rawUrl = '') {
    const url = safeUrl(rawUrl)
    if (!url || !['http:', 'https:'].includes(url.protocol)) {
        return {
            category: 'invalid',
            domain: '',
            direct: false,
            autoFetchEligible: false,
            reason: 'URL 无效或不是 HTTP(S)'
        }
    }
    const domain = normalizeHost(url.hostname)
    if (ERROR_PAGE_PATTERNS.some(pattern => pattern.test(`${url.pathname}${url.search}`))) {
        return { category: 'error_page', domain, direct: false, autoFetchEligible: false, reason: 'URL 指向已知错误或验证页面' }
    }
    if (matchesRule(url, SEARCH_REDIRECT_RULES)) {
        return { category: 'search_redirect', domain, direct: false, autoFetchEligible: false, reason: '搜索引擎中转链接，不是原始来源' }
    }
    if (matchesRule(url, SEARCH_PAGE_RULES) || (/^\/(?:s|search|so)(?:\/?)$/i.test(url.pathname) && (url.searchParams.has('q') || url.searchParams.has('wd') || url.searchParams.has('keyword') || url.searchParams.has('query')))) {
        return { category: 'search_page', domain, direct: false, autoFetchEligible: false, reason: '搜索或图片结果页，不是正文来源' }
    }
    return { category: 'direct', domain, direct: true, autoFetchEligible: true, reason: '直接网页来源' }
}

function extractSiteRoot(domain = '') {
    const host = normalizeHost(domain)
    if (!host) return ''
    const parts = host.split('.').filter(Boolean)
    if (parts.length <= 2) return host
    const lastTwo = parts.slice(-2).join('.')
    if (/^(?:com|net|org|gov|edu|co|ac)\.(?:cn|hk|tw|uk|jp|au|sg)$/i.test(lastTwo) && parts.length >= 3) {
        return parts.slice(-3).join('.')
    }
    return lastTwo
}

function extractCandidateDomain(item = {}) {
    if (item?.domain) return extractSiteRoot(item.domain)
    const parsed = safeUrl(item?.url || item?.pageUrl || '')
    return parsed ? extractSiteRoot(parsed.hostname) : ''
}

function orderCandidatesByDomainDiversity(candidates = []) {
    const primary = []
    const secondary = []
    const seenDomains = new Set()
    for (const item of Array.isArray(candidates) ? candidates : []) {
        const domain = extractCandidateDomain(item)
        if (domain && !seenDomains.has(domain)) {
            seenDomains.add(domain)
            primary.push(item)
        } else {
            secondary.push(item)
        }
    }
    return [...primary, ...secondary]
}

export function selectDiverseAutoFetchCandidates(candidates = [], maxCount = 2, alreadyFetchedUrls = new Set()) {
    const limit = Math.max(0, Number(maxCount) || 0)
    if (limit === 0) return []
    const deduped = []
    const seenKeys = new Set()
    for (const item of Array.isArray(candidates) ? candidates : []) {
        const url = String(item?.url || '').trim()
        if (!url || classifyWebUrl(url).autoFetchEligible !== true) continue
        const key = normalizeWebUrlKey(url) || url
        if (alreadyFetchedUrls?.has?.(key) || seenKeys.has(key)) continue
        seenKeys.add(key)
        deduped.push({ ...item, url, _urlKey: key })
    }
    return orderCandidatesByDomainDiversity(deduped).slice(0, limit)
}

export function assessSearchResults(results = [], query = '') {
    const enriched = (Array.isArray(results) ? results : []).map(item => {
        const urlInfo = classifyWebUrl(item?.url || item?.pageUrl || '')
        const snippet = compactText(item?.snippet || '')
        const title = compactText(item?.title || '')
        const hasUsefulSnippet = snippet.length >= 24
        const usableEvidence = urlInfo.direct && hasUsefulSnippet
        const evidenceKey = usableEvidence ? stableUrlKey(item?.url || item?.pageUrl || '') : ''
        const sourceScore = scoreWebSourceCandidate({ ...item, title, snippet }, query)
        return {
            ...item,
            domain: urlInfo.domain,
            sourceCategory: urlInfo.category,
            directSource: urlInfo.direct,
            autoFetchEligible: urlInfo.autoFetchEligible,
            usableEvidence,
            sourceScore: sourceScore.score,
            sourceTier: sourceScore.tier,
            authorityTier: sourceScore.authorityTier,
            authorityScore: sourceScore.authorityScore,
            sourceReasons: sourceScore.reasons,
            qualityReason: usableEvidence ? '直接来源且搜索摘要包含有效文本' : (urlInfo.reason || '摘要过短'),
            evidenceKey
        }
    })
    const ranked = [...enriched].sort((left, right) => {
        if (right.sourceScore !== left.sourceScore) return right.sourceScore - left.sourceScore
        return Number(right.relevanceScore || 0) - Number(left.relevanceScore || 0)
    })
    const usable = ranked.filter(item => item.usableEvidence)
    const independentDomains = [...new Set(usable.map(item => item.domain).filter(Boolean))]
    const evidenceKeys = [...new Set(usable.map(item => item.evidenceKey).filter(Boolean))]
    const quality = independentDomains.length >= 3 && evidenceKeys.length >= 3
        ? 'high'
        : (independentDomains.length >= 2 && evidenceKeys.length >= 2 ? 'medium' : 'low')
    const directCandidates = ranked.filter(item => item.autoFetchEligible)
    const authorityRank = { official: 3, claimed_official: 2, media: 0, unknown: 0 }
    const effectiveAuthorityRank = item => {
        if (item.sourceTier === 'landing') return 0
        const hasRelevanceScore = item.relevanceScore !== undefined && item.relevanceScore !== null
        if (hasRelevanceScore && Number(item.relevanceScore) < 6) return 0
        return authorityRank[item.authorityTier] || 0
    }
    const sortedAutoFetchCandidates = directCandidates
        .filter(item => item.usableEvidence || (isLikelyAuthoritativeWebDomain(item.domain) && item.sourceTier !== 'landing'))
        .sort((left, right) => {
            const leftLanding = left.sourceTier === 'landing' ? 1 : 0
            const rightLanding = right.sourceTier === 'landing' ? 1 : 0
            if (leftLanding !== rightLanding) return leftLanding - rightLanding
            const authorityDifference = effectiveAuthorityRank(right) - effectiveAuthorityRank(left)
            if (authorityDifference !== 0) return authorityDifference
            if (right.sourceScore !== left.sourceScore) return right.sourceScore - left.sourceScore
            return Number(right.relevanceScore || 0) - Number(left.relevanceScore || 0)
        })
    const autoFetchCandidates = orderCandidatesByDomainDiversity(sortedAutoFetchCandidates)
    const autoFetchCandidate = autoFetchCandidates[0] || null
    return {
        results: ranked,
        quality,
        usableEvidenceCount: usable.length,
        independentSourceCount: independentDomains.length,
        independentDomains,
        evidenceKeys,
        autoFetchCandidate,
        autoFetchCandidates,
        directCandidates,
        authoritativeSourceCount: autoFetchCandidates.filter(item => item.authorityTier === 'official').length,
        mediaSourceCount: autoFetchCandidates.filter(item => item.authorityTier === 'media').length,
        recommendedSources: autoFetchCandidates.slice(0, 8).map(item => ({
            url: item.url,
            title: item.title,
            domain: item.domain,
            score: item.sourceScore,
            tier: item.sourceTier,
            authorityTier: item.authorityTier,
            reasons: item.sourceReasons
        })),
        // 搜索摘要只能用于发现来源，不能单独支撑人物/组织争议等敏感结论。
        sufficientForSensitiveClaims: false
    }
}

function detectReleaseStage(text = '') {
    const value = String(text || '')
    const betaSignal = /(?:Beta|内测|公测|测试版|预览版|开发者预览|developer\s+preview|release\s+candidate)/i.test(value)
    const stableSignal = /(?:正式版|稳定版|正式推送|stable\s+(?:release|build|rollout)|general\s+availability)/i.test(value)
    if (betaSignal && stableSignal) return 'mixed'
    if (betaSignal) return 'beta'
    if (stableSignal) return 'stable'
    return 'unknown'
}

export function assessFetchedContent(requestedUrl = '', content = '', options = {}) {
    const raw = String(content || '')
    // 只从工具生成的前缀读取来源；正文、URL 长度和翻页提示不计入证据字数。
    const prefix = raw.match(/^(?:\s*【网页客户端重定向】\s*\n请求地址: [^\n]+\n跳转来源: [^\n]+\n跳转目标: [^\n]+\n)*(?:\s*【网页内容[^】]*】(?:\n请求地址: [^\n]+\n最终地址: [^\n]+\n重定向: [是否])?)?/u)?.[0] || ''
    const finalUrlMatches = [...prefix.matchAll(/(?:最终地址|跳转目标)[：:]\s*(https?:\/\/[^\s]+)/gi)]
    const effectiveUrl = finalUrlMatches.at(-1)?.[1] || requestedUrl
    const urlInfo = classifyWebUrl(effectiveUrl)
    const body = raw.slice(prefix.length).trim()
    const text = compactText(body
        .replace(/^（(?:页内(?:未命中)?关键词|offset=)[^\n]*）/, '')
        .replace(/\n\.\.\.\((?:已截断|已到达正文末尾|更多命中已截断)[^\n]*\)/g, ''))
    const explicitFailure = /^【[^】]+失败】/.test(body)
    const securityBlocked = explicitFailure && TERMINAL_WEB_BLOCK_PATTERNS.some(pattern => pattern.test(body))
    const isStructured = /\((?:JSON|YAML|Gitea|GitHub)\b/i.test(prefix)
    const isDirectUserUrl = options.explicitUserUrl === true
    const errorContent = ERROR_CONTENT_PATTERNS.some(pattern => pattern.test(text))
        && !(text.length >= 900 && !/^(?:just a moment|attention required|access denied|请完成验证|安全验证|验证码|404|403|页面不存在)/i.test(text.slice(0, 120)))
        && !(/\((?:Gitea|GitHub)\b/i.test(prefix) && text.length >= 600)
    const minUsableChars = isStructured ? 30 : (isDirectUserUrl ? 40 : 180)
    let usableEvidence = true
    let quality = 'high'
    let reason = '已提取直接网页正文'

    let reasonCode = ''
    if (explicitFailure) {
        usableEvidence = false
        quality = 'none'
        const httpStatus = body.match(/\bHTTP (\d{3})\b/)?.[1]
        if (securityBlocked) {
            const metadata = /云元数据|链路本地/.test(body)
            reasonCode = metadata ? 'metadata_blocked' : 'ssrf_private_blocked'
            reason = metadata ? '云元数据或链路本地地址禁止访问' : '本机或内网地址未经授权，已被 SSRF 策略阻止'
        } else if (httpStatus) {
            reasonCode = `http_${httpStatus}`
            reason = `目标网页返回 HTTP ${httpStatus}`
        } else if (/反爬|人机验证|验证页/.test(body)) {
            reasonCode = 'bot_wall'
            reason = '目标网页要求验证，未提取到正文'
        } else if (/\[dns_failed\]|域名解析失败|ENOTFOUND|EAI_AGAIN/i.test(body)) {
            reasonCode = 'dns_failed'
            reason = '目标域名解析失败'
        } else if (/\[connection_refused\]|目标服务拒绝连接|ECONNREFUSED/i.test(body)) {
            reasonCode = 'connection_refused'
            reason = '目标服务器拒绝连接'
        } else if (/\[tls_cert_invalid\]|TLS\s*证书校验失败|CERT_|SELF_SIGNED|HOSTNAME_MISMATCH/i.test(body)) {
            reasonCode = 'tls_cert_invalid'
            reason = '目标服务器 TLS 证书校验失败'
        } else if (/\[connection_interrupted\]|连接被意外中断|ECONNRESET|socket hang up/i.test(body)) {
            reasonCode = 'connection_interrupted'
            reason = '与目标服务器的连接被中断'
        } else if (/\[network_unreachable\]|目标网络或主机不可达|ENETUNREACH|EHOSTUNREACH/i.test(body)) {
            reasonCode = 'network_unreachable'
            reason = '目标网络或主机不可达'
        } else if (/\[connection_timeout\]|超时|timed? ?out|ETIMEDOUT/i.test(body)) {
            reasonCode = 'timeout'
            reason = '请求目标网页超时'
        } else {
            reasonCode = 'fetch_failed'
            reason = '网页抓取明确失败'
        }
    } else if (!urlInfo.direct) {
        usableEvidence = false
        quality = 'none'
        reason = urlInfo.reason
    } else if (/^（offset=\d+\s*已超出正文总长度/.test(body)) {
        usableEvidence = false
        quality = 'none'
        reasonCode = 'offset_out_of_range'
        reason = '请求的 offset 已超出网页正文总长度，无更多内容'
    } else if (errorContent) {
        usableEvidence = false
        quality = 'none'
        reasonCode = 'error_page'
        reason = '页面正文疑似错误、验证或升级提示'
    } else if (text.length < minUsableChars) {
        usableEvidence = false
        quality = 'low'
        reasonCode = 'short_content'
        reason = `正文过短（${text.length} 字），不足以作为可靠证据`
    } else if (text.length < 600) {
        quality = 'medium'
        reason = isDirectUserUrl
            ? `已提取目标页面正文（${text.length} 字）`
            : `正文较短（${text.length} 字），只能作为有限证据`
    }

    const evidenceKey = usableEvidence ? stableUrlKey(effectiveUrl) : ''
    const truncated = /(?:已截断|内容过长已截断|超过.{0,12}字符上限)/i.test(raw)
    const hasCompleteListLanguage = /(?:完整名单|全部名单|完整列表|全部列表|名单如下|以下为[^。；\n]{0,20}(?:全部|完整)|完整的?[^。；\n]{0,20}(?:名单|列表))/i.test(text)
    const hasPartialListLanguage = /(?:首批|部分|其中|例如|代表|陆续|后续|第一批|第二批|部分机型|仅列出|不完整)/i.test(text)
    const negatesCompleteLanguage = /(?:并非|不是|不等于|不能视为|仅为|仅包含).{0,10}(?:完整|全部)/i.test(text)
    const embeddedListOnly = /(?:详见(?:下图|配图|图片|表格)|如下图|见图|图中|图片显示|表格如下)/i.test(text)
    const partialView = /^（页内(?:未命中)?关键词/.test(body) || body.includes('...(已到达正文末尾：')
    const coverage = partialView || truncated || negatesCompleteLanguage || embeddedListOnly
        ? 'partial'
        : (hasCompleteListLanguage && !hasPartialListLanguage ? 'complete' : (hasPartialListLanguage ? 'partial' : 'unknown'))
    const authority = getWebSourceAuthority(urlInfo.domain)
    const releaseStage = detectReleaseStage(text)
    const authoritativeDomain = authority.tier === 'official'
    const authoritySignals = [
        authority.tier === 'official' ? authority.reason : '',
        /(?:官方公告|官方通知|正式公告|发布说明)/i.test(text) ? '正文包含官方发布语义' : ''
    ].filter(Boolean)
    const contentQuality = quality
    const evidenceQuality = usableEvidence
        ? (authoritativeDomain && coverage !== 'partial' && contentQuality === 'high' ? 'high' : 'medium')
        : 'none'
    return {
        ok: usableEvidence,
        status: securityBlocked ? 'blocked' : undefined,
        recoverable: !usableEvidence && !securityBlocked,
        retryable: !usableEvidence && !securityBlocked,
        securityBlocked,
        terminal: securityBlocked,
        summary: usableEvidence ? `网页正文可用，证据质量=${evidenceQuality}` : `网页内容不可作为可靠证据：${reason}`,
        content: raw,
        quality: usableEvidence ? evidenceQuality : contentQuality,
        contentQuality,
        sourceAuthority: authority.tier,
        authorityScore: authority.score,
        usableEvidence,
        reason,
        reasonCode,
        requestedUrl,
        effectiveUrl,
        domain: urlInfo.domain,
        sourceCategory: urlInfo.category,
        contentChars: text.length,
        coverage,
        releaseStage,
        truncated,
        embeddedListOnly,
        authoritativeDomain,
        authoritySignals,
        evidenceKey,
        facts: {
            requestedUrl,
            effectiveUrl,
            domain: urlInfo.domain,
            sourceCategory: urlInfo.category,
            quality: usableEvidence ? evidenceQuality : contentQuality,
            contentQuality,
            sourceAuthority: authority.tier,
            authorityScore: authority.score,
            usableEvidence,
            contentChars: text.length,
            coverage,
            releaseStage,
            truncated,
            embeddedListOnly,
            authoritativeDomain,
            authoritySignals,
            securityBlocked,
            terminal: securityBlocked,
            reason,
            evidenceKey
        },
        next_hints: usableEvidence
            ? (authority.tier === 'official'
                ? []
                : ['当前来源不是可确认的官方原始来源；如任务要求官方或完整名单，继续寻找官方公告并交叉比对。'])
            : ['换用原始页面、直接来源或其他独立来源，不要把当前页面内容当作已核实事实。']
    }
}

export function updateWebEvidenceState(state = {}, toolName = '', data = {}) {
    const current = {
        evidenceKeys: [...new Set(state.evidenceKeys || [])],
        fetchedEvidenceKeys: [...new Set(state.fetchedEvidenceKeys || [])],
        domains: [...new Set(state.domains || [])],
        fetchedAuthoritativeDomains: [...new Set(state.fetchedAuthoritativeDomains || state.fetchedOfficialDomains || [])],
        fetchedOfficialDomains: [...new Set(state.fetchedOfficialDomains || state.fetchedAuthoritativeDomains || [])],
        fetchedSourceDomains: [...new Set(state.fetchedSourceDomains || [])],
        independentFetchedDomainCount: Math.max(0, Number(state.independentFetchedDomainCount) || 0),
        usableFetchCount: Math.max(0, Number(state.usableFetchCount) || 0),
        fetchedSourceCount: Math.max(0, Number(state.fetchedSourceCount) || 0),
        coverage: state.coverage || 'unknown',
        coverageSources: Math.max(0, Number(state.coverageSources) || 0),
        truncatedFetchCount: Math.max(0, Number(state.truncatedFetchCount) || 0),
        fetchedBetaEvidenceKeys: [...new Set(state.fetchedBetaEvidenceKeys || [])],
        fetchedStableEvidenceKeys: [...new Set(state.fetchedStableEvidenceKeys || [])],
        lowQualityCount: Math.max(0, Number(state.lowQualityCount) || 0),
        searchCount: Math.max(0, Number(state.searchCount) || 0),
        fetchCount: Math.max(0, Number(state.fetchCount) || 0),
        searchUnavailableCount: Math.max(0, Number(state.searchUnavailableCount) || 0),
        searchFailureCount: Math.max(0, Number(state.searchFailureCount) || 0),
        searchSuccessCount: Math.max(0, Number(state.searchSuccessCount) || 0),
        searchUnavailable: state.searchUnavailable === true,
        terminalFailure: state.terminalFailure === true,
        terminalFailureReason: String(state.terminalFailureReason || '')
    }
    const keys = new Set(current.evidenceKeys)
    const fetchedKeys = new Set(current.fetchedEvidenceKeys)
    const domains = new Set(current.domains)
    const fetchedAuthoritativeDomains = new Set(current.fetchedAuthoritativeDomains)
    const fetchedOfficialDomains = new Set(current.fetchedOfficialDomains)
    const fetchedSourceDomains = new Set(current.fetchedSourceDomains)
    if (toolName === 'web_search') {
        current.searchCount++
        if (data?.searchUnavailable === true) current.searchUnavailableCount++
        if (data?.transportFailure === true || data?.searchUnavailable === true) current.searchFailureCount++
        if (data?.searchUnavailable !== true && data?.transportFailure !== true) current.searchSuccessCount++
        current.searchUnavailable = data?.searchUnavailable === true
        for (const key of data?.evidenceKeys || []) if (key) keys.add(String(key))
        for (const domain of data?.independentDomains || []) if (domain) domains.add(String(domain))
        if (!data?.usableEvidenceCount) current.lowQualityCount++
    }
    if (toolName === 'web_fetch') {
        current.fetchCount++
        const facts = data?.facts || data || {}
        if (facts.securityBlocked === true || facts.terminal === true) {
            current.terminalFailure = true
            current.terminalFailureReason = String(facts.reason || data?.reason || '网页访问被安全策略阻止')
        }
        if (facts.usableEvidence === true) {
            if (facts.evidenceKey) {
                keys.add(String(facts.evidenceKey))
                fetchedKeys.add(String(facts.evidenceKey))
            }
            if (facts.evidenceKey && facts.releaseStage === 'beta') {
                current.fetchedBetaEvidenceKeys = [...new Set([...current.fetchedBetaEvidenceKeys, String(facts.evidenceKey)])]
            }
            if (facts.evidenceKey && ['stable', 'mixed'].includes(facts.releaseStage)) {
                current.fetchedStableEvidenceKeys = [...new Set([...current.fetchedStableEvidenceKeys, String(facts.evidenceKey)])]
            }
            if (facts.domain) domains.add(String(facts.domain))
            if (facts.domain) fetchedSourceDomains.add(String(facts.domain))
            if (facts.domain && (facts.authoritativeDomain === true || isLikelyAuthoritativeWebDomain(facts.domain))) {
                fetchedAuthoritativeDomains.add(String(facts.domain))
                fetchedOfficialDomains.add(String(facts.domain))
            }
            if (facts.coverage === 'complete') {
                current.coverage = 'complete'
                current.coverageSources++
            } else if (facts.coverage === 'partial' || facts.truncated === true) {
                if (current.coverage !== 'complete') current.coverage = 'partial'
                if (facts.truncated === true) current.truncatedFetchCount++
            }
        } else {
            current.lowQualityCount++
        }
    }
    current.evidenceKeys = [...keys].sort()
    current.fetchedEvidenceKeys = [...fetchedKeys].sort()
    current.domains = [...domains].sort()
    current.fetchedAuthoritativeDomains = [...fetchedAuthoritativeDomains].sort()
    current.fetchedOfficialDomains = [...fetchedOfficialDomains].sort()
    current.fetchedSourceDomains = [...fetchedSourceDomains].sort()
    current.independentFetchedDomainCount = current.fetchedSourceDomains.length
    current.usableFetchCount = current.fetchedEvidenceKeys.length
    current.fetchedSourceCount = current.fetchedEvidenceKeys.length
    current.betaFetchCount = current.fetchedBetaEvidenceKeys.length
    current.stableFetchCount = current.fetchedStableEvidenceKeys.length
    current.quality = current.fetchedAuthoritativeDomains.length > 0
        && current.usableFetchCount >= 1
        && current.coverage !== 'partial'
        ? 'high'
        : (current.usableFetchCount >= 1 ? 'medium' : 'low')
    current.sufficientForSensitiveClaims = current.usableFetchCount >= 2
        && current.independentFetchedDomainCount >= 2
    return current
}

export function buildWebEvidenceFingerprint(state = {}) {
    return JSON.stringify({
        evidenceKeys: [...new Set(state.evidenceKeys || [])].sort(),
        fetchedEvidenceKeys: [...new Set(state.fetchedEvidenceKeys || [])].sort(),
        domains: [...new Set(state.domains || [])].sort(),
        fetchedAuthoritativeDomains: [...new Set(state.fetchedAuthoritativeDomains || [])].sort(),
        fetchedSourceDomains: [...new Set(state.fetchedSourceDomains || [])].sort(),
        independentFetchedDomainCount: Number(state.independentFetchedDomainCount) || 0,
        coverage: state.coverage || 'unknown',
        coverageSources: Number(state.coverageSources) || 0,
        usableFetchCount: Math.max(0, Number(state.usableFetchCount) || 0),
        betaFetchCount: Math.max(0, Number(state.betaFetchCount) || 0),
        stableFetchCount: Math.max(0, Number(state.stableFetchCount) || 0),
        quality: state.quality || 'low',
        searchUnavailable: state.searchUnavailable === true
    })
}

export function isSensitivePersonResearch(text = '') {
    const value = String(text || '')
    const person = /(?:UP主|up主|博主|主播|作者|艺人|明星|网友|个人|本人|账号|用户|公司|组织|机构|官方)/i.test(value)
    const dispute = /(?:事件|争议|黑料|违法|违规|犯罪|卖血|诈骗|造假|抄袭|封禁|塌房|举报|指控|回应|来龙去脉|始末)/i.test(value)
    return person && dispute
}

function isPublicFactCheckRequest(text = '') {
    return /(?:是否发生|有没有发生|有沒有发生|真实|现实中|从未|根本没有|官方报道|央视|战争|空战|军事|武器|战果|冲突|事故|灾害|政治|公共事件|历史事件|事实核查|核查|真假|谣言)/i.test(String(text || ''))
}

function hasDefinitivePublicFactDenial(text = '') {
    return /(?:不存在|没有发生|没发生过|从未发生|根本没发生|完全是虚构|纯属虚构|现实中不存在|没有任何真实记录|从未报道|没有报道过|确定是谣言|必然是假的|事实不存在|不可能发生)/i.test(String(text || ''))
}

export function hasExplicitWebUncertainty(text = '') {
    return /(?:未能核实|无法核实|无法确认|不能确认|未能确认|尚未找到|没有找到|未检索到|没有拿到|只能确认|仅能确认|暂不能确定|证据不足|原始材料缺失|可靠来源不足|来源(?:存在|之间)?冲突|(?:本次|当前|目前)?(?:联网|搜索|检索|查询).{0,20}(?:未找到|没有找到|未检索到|没有拿到|无法确认|无法核实))/i.test(String(text || ''))
}

function scopeFamily(term = '') {
    return String(term || '').toLowerCase().replace(/\d.*$/, '').replace(/[^a-z]+/g, '')
}

function hasResearchScopeMismatch(answer = '', instruction = '', evidenceState = {}) {
    const requirements = buildWebResearchRequirements(instruction)
    if (!requirements.preserveScope) return false
    const requestedTerms = new Set(requirements.scopeTerms)
    const answerTerms = extractResearchScopeTerms(answer)
    const alternateScope = answerTerms.some(term => {
        const family = scopeFamily(term)
        return family && [...requestedTerms].some(requested => scopeFamily(requested) === family && requested !== term)
    })
    const definitiveClaim = /(?:官方|正式发布|已经发布|尚未发布|不存在|升级名单|适配名单|完整名单|全部名单|可以确认|明确)/i.test(String(answer || ''))
    return alternateScope && definitiveClaim
}

export function hasUnsupportedWebResearchClaim(answer = '', instruction = '', evidenceState = {}) {
    const value = String(answer || '')
    const request = String(instruction || '')
    const hasWebRequest = /(?:联网|上网|搜索|搜一下|查一下|查询|检索|核查|查证|查查|搜查)/i.test(request)
    if (!hasWebRequest) return false
    const hasEvidence = Number(evidenceState?.searchCount || 0) > 0 || Number(evidenceState?.fetchCount || 0) > 0
    if (hasEvidence) return false
    if (/(?:无法|不能|没法|没有办法|暂时不能|尚未|未能|未找到|没有找到|缺少|不足|不确定|无法确认|不能确认).{0,24}(?:联网|搜索|核查|查证|确认|核实)/i.test(value)) return false
    return /(?:经过|根据|结合|通过).{0,24}(?:联网|网络|搜索|相关信息|相关通报|资料|核查|查证|调查).{0,30}(?:可以明确|可以确认|明确|证实|证明|属实|真实|是真的|是假的|虚假|谣言|不实|发生过|没有发生)|(?:已经|已|刚刚|刚才)(?:联网|搜索|核查|查证|调查).{0,24}(?:到|出|确认|发现|证实|证明)|(?:官方|相关部门|新闻媒体|正规媒体).{0,20}(?:通报|证实|确认|证明).{0,20}(?:属实|真实|发生|不存在|虚假|谣言|不实)/i.test(value)
}

export function hasMediaOrSourceCaveat(text = '') {
    return /(?:非官方|并非官方|非正式官方|第三方(?:整理|汇总|媒体|统计|报道|资讯|来源)|媒体(?:报道|整理|汇总|消息|转述|资讯)|网传|爆料|民间整理|(?:暂未|未能|未|尚未|没有|缺少).{0,14}(?:获取|拿到|查到|找到|抓取|检索|看到|核对).{0,12}官方|以(?:[^，。；！？\n]{0,8})?官方.{0,12}为准|具体以官方|仅供参考|供参考|暂作参考)/i.test(String(text || ''))
}

function inspectWebEvidenceOverclaim(answer = '', instruction = '', evidenceState = {}) {
    const hasEvidenceAttempt = Number(evidenceState?.searchCount || 0) > 0 || Number(evidenceState?.fetchCount || 0) > 0
    const hasFetchedPages = Number(evidenceState?.usableFetchCount || 0) >= 1
    const requirements = buildWebResearchRequirements(instruction)
    if (evidenceState?.sufficientForSensitiveClaims === true && !hasInsufficientWebEvidenceForRequirements(evidenceState, requirements)) {
        return {
            flagged: false,
            hardViolation: false,
            incompleteResearchClaim: false,
            uncertainty: false,
            mediaCaveat: false
        }
    }
    const value = String(answer || '')
    const uncertainty = hasExplicitWebUncertainty(value)
    const mediaCaveat = hasFetchedPages && hasMediaOrSourceCaveat(value)
    const sensitivePersonClaim = isSensitivePersonResearch(instruction)
        && /(?:违法|违规|犯罪|卖血|诈骗|造假|收取.{0,12}\d+|在20\d{2}年|事件发酵后|成为.{0,12}外号|引发.{0,20}讨论|事实是|可以确认)/i.test(value)
    const publicFactClaim = hasEvidenceAttempt && isPublicFactCheckRequest(instruction) && hasDefinitivePublicFactDenial(value)
    const unavailableClaim = evidenceState?.searchUnavailable === true
        && /(?:搜索失败|搜索源|网络搜索|联网|没有搜到|未找到结果|查不到)/i.test(value)
    const scopeMismatch = hasResearchScopeMismatch(value, instruction, evidenceState)
    const incompleteResearchClaim = requirements.requiresFetch
        && hasInsufficientWebEvidenceForRequirements(evidenceState, requirements)
        && !uncertainty
        && !mediaCaveat
        && /(?:官方|正式|最新|当前|截至|全部|完整|所有|名单|价格|版本|政策|公告|已经|可以确认|明确|确定|属实|真实|存在|支持|不支持|发生|没有)/i.test(value)
    const unverifiedScopeDenial = requirements.preserveScope
        && hasInsufficientWebEvidenceForRequirements(evidenceState, requirements)
        && /(?:官方|正式).{0,16}(?:不存在|未发布|没有发布|尚未发布)|(?:不存在|未发布|没有发布|尚未发布).{0,16}(?:官方|正式)/i.test(value)
    const onlyBetaEvidence = Number(evidenceState?.betaFetchCount || 0) > 0
        && Number(evidenceState?.stableFetchCount || 0) === 0
    const releaseStageMismatch = requirements.asksRolloutList
        && onlyBetaEvidence
        && /(?:正式版|稳定版|正式推送|已开始正式推送|稳定版推送)/i.test(value)

    const hardViolation = !uncertainty && (
        sensitivePersonClaim
        || publicFactClaim
        || unavailableClaim
        || scopeMismatch
        || unverifiedScopeDenial
        || releaseStageMismatch
        || (incompleteResearchClaim && !hasFetchedPages)
    )
    const flagged = !uncertainty && (hardViolation || incompleteResearchClaim)
    return {
        flagged,
        hardViolation,
        incompleteResearchClaim,
        uncertainty,
        mediaCaveat
    }
}

export function hasOverconfidentLowEvidenceAnswer(answer = '', instruction = '', evidenceState = {}) {
    return inspectWebEvidenceOverclaim(answer, instruction, evidenceState).flagged
}

export function formatWebEvidenceLedgerText(webEvidenceState = {}, webResearchRequirements = {}) {
    const domains = (webEvidenceState.domains || []).join('、') || '无'
    const fetchedAuthoritativeDomains = (webEvidenceState.fetchedAuthoritativeDomains || []).join('、') || '无'
    const hasFetchedPages = Number(webEvidenceState.usableFetchCount || 0) >= 1
    let text = `【联网证据账本】证据质量=${webEvidenceState.quality || 'low'}；可用正文抓取=${webEvidenceState.usableFetchCount || 0}；已抓取独立来源=${webEvidenceState.fetchedSourceCount || webEvidenceState.usableFetchCount || 0}；独立域名=${(webEvidenceState.domains || []).length}（${domains}）；已抓取高可信域名=${fetchedAuthoritativeDomains}；名单覆盖=${webEvidenceState.coverage || 'unknown'}；低质量/失败页面=${webEvidenceState.lowQualityCount || 0}；搜索不可用次数=${webEvidenceState.searchUnavailableCount || 0}。搜索摘要只是线索，不等于原文。必须优先比较多个独立直接来源，严格区分官方原文、媒体转述和搜索摘要；若搜索链路不可用或完全没有抓到可用正文，必须明确说无法核实；不得把失败、熔断或零结果解释为目标不存在、事件未发生、从未报道或纯属虚构，也不得自行补全具体日期、金额、动机、违法性质、因果关系、他人反应和事件后续。`
    if (hasInsufficientWebEvidenceForRequirements(webEvidenceState, webResearchRequirements)) {
        if (hasFetchedPages && webEvidenceState.searchUnavailable !== true && webEvidenceState.terminalFailure !== true) {
            text += '\n【联网来源透明提示】本轮已成功抓取第三方/媒体网页正文，但暂未获取到官方原页或完整官方公告。请直接整理并清晰呈现已抓取正文中的具体内容（如机型名单、时间、参数等），同时在回答中明确注明这些内容来自媒体/第三方整理、暂未核对官方原页、最终以官方正式公告为准；切勿把媒体整理包装成官方原文，也不要因为缺少官方原页就拒绝提供已查到的有用信息。'
        } else {
            text += '\n【联网研究硬门控】本任务仍缺少用户指定范围、时效性、官方核验或完整结果所需的可用正文。最终只能如实说明证据不足，不能擅自替换目标、断言目标不存在或把部分结果包装成完整结果。'
        }
    }
    return text
}

export function evaluateWebEvidenceReplyGuard(finalText = '', instruction = '', webEvidenceState = {}, webResearchRequirements = {}, options = {}) {
    const hasEvidenceAttempt = Number(webEvidenceState?.searchCount || 0) > 0 || Number(webEvidenceState?.fetchCount || 0) > 0
    const checkEvidence = options.webResearchUsed !== false || hasEvidenceAttempt
    const hasFetchedPages = Number(webEvidenceState?.usableFetchCount || 0) >= 1
    const insufficientResearchEvidence = checkEvidence && hasInsufficientWebEvidenceForRequirements(webEvidenceState, webResearchRequirements)
    const overclaim = checkEvidence
        ? inspectWebEvidenceOverclaim(finalText, instruction, webEvidenceState)
        : { flagged: false, hardViolation: false, incompleteResearchClaim: false, uncertainty: false, mediaCaveat: false }
    const lowEvidenceOverclaim = overclaim.flagged
    const unsupportedWebClaim = hasUnsupportedWebResearchClaim(finalText, instruction, webEvidenceState)
    const hasResearchUncertainty = overclaim.uncertainty
    const hasSourceCaveat = hasResearchUncertainty || overclaim.mediaCaveat
    const blockedResearchClaim = insufficientResearchEvidence
        && !hasSourceCaveat
        && /(?:官方|正式|最新|当前|截至|全部|完整|所有|名单|价格|版本|政策|公告|已经|可以确认|明确|确定|属实|真实|存在|支持|不支持|发生|没有)/i.test(String(finalText || ''))
    const terminalWebAccessBlock = webEvidenceState?.terminalFailure === true
    const explicitTerminalWebBlockResponse = terminalWebAccessBlock
        && hasExplicitTerminalWebBlockResponse(finalText)
    const hardViolation = overclaim.hardViolation
        || unsupportedWebClaim
        || (terminalWebAccessBlock && !explicitTerminalWebBlockResponse)
        || (blockedResearchClaim && (!hasFetchedPages || webEvidenceState?.searchUnavailable === true))
    const failed = hardViolation || lowEvidenceOverclaim || blockedResearchClaim
    const missingCaveatOnly = failed && !hardViolation && hasFetchedPages
    return {
        failed,
        hardViolation,
        missingCaveatOnly,
        insufficientResearchEvidence,
        lowEvidenceOverclaim,
        unsupportedWebClaim,
        blockedResearchClaim,
        terminalWebAccessBlock,
        explicitTerminalWebBlockResponse
    }
}

export function buildWebEvidenceCorrectionHint(guard = {}) {
    const hints = []
    if (guard.missingCaveatOnly) {
        hints.push('请保留你基于已抓取网页正文整理出的具体内容，只需在回答中明确注明“以上信息整理自媒体/第三方网页报道，暂未获取到官方原页，具体请以官方正式公告为准”，不要删掉已查到的具体名单或细节。')
    } else if (guard.lowEvidenceOverclaim || guard.blockedResearchClaim || guard.unsupportedWebClaim) {
        hints.push('本轮联网证据不足或尚未完成核实：请如实说明目前无法核实或缺少完整官方原文，不得擅自替换版本范围、断言不存在/未发生/从未报道，也不得补全未核实的日期、金额、名单、违法违规、动机、因果、他人反应或后续影响。')
    }
    if (guard.terminalWebAccessBlock && !guard.explicitTerminalWebBlockResponse) {
        hints.push('网页工具已因 SSRF 安全策略阻止访问本机或内网地址。请明确说明无法访问该地址，不得声称已经读取、核实或总结了该网页；如果同一轮存在其他公网来源，只能分别说明哪些来源成功、哪些来源被阻止。')
    }
    return hints.join('\n')
}

export function buildWebEvidenceFallbackReply(guard = {}, webEvidenceState = {}) {
    if (guard.terminalWebAccessBlock && Number(webEvidenceState?.usableFetchCount || 0) === 0) {
        return '安全策略已阻止访问本机或内网地址，我无法读取该网页，也不能确认里面的内容。'
    }
    if (webEvidenceState?.searchUnavailable === true) {
        return '当前联网搜索源暂时不可用，我没拿到可核实的网页证据，所以现在不能下结论。你可以稍后再试，或直接把相关链接发给我读取。'
    }
    return '我刚才联网查了一圈，但还没拿到足够可靠的官方或完整原文来确认这件事，所以先不下定论。你可以补充更具体的关键词，或直接把相关链接发给我核对。'
}

export function applyWebEvidenceFallback(finalText = '', guard = {}, webEvidenceState = {}) {
    const trimmed = String(finalText || '').trim()
    if (guard?.missingCaveatOnly && trimmed) {
        return `${trimmed}\n\n（注：以上内容整理自本次联网抓取的第三方/媒体网页，暂未获取到官方原页，具体请以官方正式公告为准。）`
    }
    return buildWebEvidenceFallbackReply(guard, webEvidenceState)
}
