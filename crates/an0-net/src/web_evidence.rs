use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

static ERROR_PATH_RE1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)waerrpage").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static ERROR_PATH_RE2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^/(?:404|403|500|502|503|error|errors|error[-_]?page)(?:\.(?:html?|php|aspx?|jsp))?/?$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static ERROR_PATH_RE3: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|/)(?:404|403|500|error[-_]?page|captcha|challenge-platform)(?:\.(?:html?|php|aspx?|jsp))?(?:/|$|\?)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static ERROR_PATH_RE4: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^/(?:cdn-cgi/challenge-platform|captcha|verify(?:\.(?:html?|php))?)/?(?:\?|$)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static TERMINAL_BLOCK_RE1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:SSRF|本机或内网|内网地址|私有(?:局域网|网络|IP)|localhost|私有地址|本地地址|局域网地址)[\s\S]{0,80}(?:阻止|拦截|禁止|拒绝|无法访问|不能访问|不允许)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static TERMINAL_BLOCK_RE2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:阻止|拦截|禁止|拒绝|无法访问|不能访问|不允许)[\s\S]{0,80}(?:SSRF|本机或内网|内网地址|私有(?:局域网|网络|IP)|localhost|私有地址|本地地址|局域网地址)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static ERROR_CONTENT_RE1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:页面不存在|内容不存在|访问异常|访问过于频繁|请完成验证|安全验证|验证码|升级后访问|系统繁忙|请求错误|禁止访问|access denied|page not found|just a moment|enable javascript and cookies)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static ERROR_CONTENT_RE2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:waerrpage|error[_ -]?page|captcha|challenge-platform)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static WEAK_UTILITY_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^/(?:about(?:/index\.html)?|download(?:s)?|service|c/service|help_center|category|categories|open(?:/index\.html)?|shop|store|mall|mihome|search|login|signin|signup|register|contact)(?:/|$)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static ARTICLE_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)/(?:article|news|post|detail|content|report|notice|announcement|blog|release|p|a|docs?)\b")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static TRACKING_PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:utm_.+|from|source|spm|ref|refer|tracking|share|share_source|timestamp|signature|src|new|ver|appid)$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static SCOPE_ALNUM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z][A-Za-z0-9._-]*\d[A-Za-z0-9._-]*")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static SCOPE_VER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:v|ver|version|第)\s*\d+(?:\.\d+){0,3}\b")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static SCOPE_QUOTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"[“「『"]([^”」』"]{2,40})[”」』"]"#)
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static FETCH_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\s*【网页客户端重定向】\s*\n请求地址: [^\n]+\n跳转来源: [^\n]+\n跳转目标: [^\n]+\n)*(?:\s*【网页内容[^】]*】(?:\n请求地址: [^\n]+\n最终地址: [^\n]+\n重定向: [是否])?)?")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static FINAL_URL_IN_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:最终地址|跳转目标)[：:]\s*(https?://[^\s]+)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static HTTP_STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bHTTP (\d{3})\b").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static WEB_BRACKET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"【网页[^】]*】|【网页内容结束】")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

const KNOWN_OFFICIAL_DOMAINS: &[&str] = &[
    "mi.com",
    "xiaomi.com",
    "apple.com",
    "microsoft.com",
    "windows.com",
    "google.com",
    "android.com",
    "openai.com",
    "huawei.com",
    "honor.com",
    "tencent.com",
    "qq.com",
];

const AUTHORITATIVE_SUFFIXES: &[&str] = &[
    ".gov", ".gov.cn", ".edu", ".edu.cn", ".mil", ".mil.cn",
];

pub fn has_explicit_terminal_web_block_response(text: &str) -> bool {
    TERMINAL_BLOCK_RE1.is_match(text) || TERMINAL_BLOCK_RE2.is_match(text)
}

fn normalize_host(hostname: &str) -> String {
    let lower = hostname.trim().to_ascii_lowercase();
    lower.strip_prefix("www.").unwrap_or(&lower).to_string()
}

fn is_weak_landing_or_utility_path(pathname: &str) -> bool {
    let norm = pathname.to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "" | "/" | "/home" | "/index" | "/index.html" | "/default.html"
    ) || WEAK_UTILITY_PATH_RE.is_match(&norm)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceAuthority {
    pub tier: String,
    pub score: i32,
    pub reason: String,
}

pub fn get_web_source_authority(domain: &str) -> SourceAuthority {
    let host = normalize_host(domain);
    if host.is_empty() {
        return SourceAuthority {
            tier: "unknown".into(),
            score: 0,
            reason: "缺少有效域名".into(),
        };
    }
    if KNOWN_OFFICIAL_DOMAINS
        .iter()
        .any(|&root| host == root || host.ends_with(&format!(".{root}")))
    {
        return SourceAuthority {
            tier: "official".into(),
            score: 100,
            reason: "已知厂商或产品官方域名".into(),
        };
    }
    if AUTHORITATIVE_SUFFIXES.iter().any(|&suf| {
        host == suf[1..] || host.ends_with(suf) || host.contains(&format!("{suf}."))
    }) {
        return SourceAuthority {
            tier: "official".into(),
            score: 100,
            reason: "公共机构、教育或军事权威域名".into(),
        };
    }
    if host.split('.').any(|p| {
        matches!(
            p,
            "official" | "gov" | "government" | "edu" | "university" | "museum"
        )
    }) {
        return SourceAuthority {
            tier: "claimed_official".into(),
            score: 55,
            reason: "域名包含疑似官方标识，但未能确认所属机构".into(),
        };
    }
    if ["news", "finance", "tech", "media", "sohu", "sina", "toutiao", "weibo", "zhihu"]
        .iter()
        .any(|&m| host.starts_with(&format!("{m}.")) || host.contains(&format!(".{m}.")))
    {
        return SourceAuthority {
            tier: "media".into(),
            score: 25,
            reason: "媒体或内容平台域名，需回溯原始来源".into(),
        };
    }
    SourceAuthority {
        tier: "unknown".into(),
        score: 10,
        reason: "未识别为权威或原始发布域名".into(),
    }
}

pub fn is_likely_authoritative_web_domain(domain: &str) -> bool {
    let host = normalize_host(domain);
    !host.is_empty() && get_web_source_authority(&host).tier == "official"
}

pub fn get_official_search_domains(query: &str) -> Vec<String> {
    let lower = query.to_ascii_lowercase();
    let mut domains: Vec<&'static str> = Vec::new();
    let mut push = |ds: &[&'static str]| {
        for &d in ds {
            if !domains.contains(&d) {
                domains.push(d);
            }
        }
    };
    if ["小米", "红米", "澎湃", "hyperos", "miui"]
        .iter()
        .any(|k| lower.contains(k) || query.contains(k))
    {
        push(&["mi.com", "xiaomi.com"]);
    }
    if ["华为", "鸿蒙", "harmonyos"]
        .iter()
        .any(|k| lower.contains(k) || query.contains(k))
    {
        push(&["huawei.com"]);
    }
    if ["荣耀", "magicos"]
        .iter()
        .any(|k| lower.contains(k) || query.contains(k))
    {
        push(&["honor.com"]);
    }
    if ["苹果", "iphone", "ipad", "ios", "macos"]
        .iter()
        .any(|k| lower.contains(k) || query.contains(k))
    {
        push(&["apple.com"]);
    }
    if ["微软", "windows", "xbox", "office"]
        .iter()
        .any(|k| lower.contains(k) || query.contains(k))
    {
        push(&["microsoft.com", "windows.com"]);
    }
    if ["谷歌", "google", "安卓", "android", "pixel"]
        .iter()
        .any(|k| lower.contains(k) || query.contains(k))
    {
        push(&["google.com", "android.com"]);
    }
    if ["openai", "chatgpt"].iter().any(|k| lower.contains(k)) {
        push(&["openai.com"]);
    }
    if ["腾讯", "微信", "qq", "企鹅"]
        .iter()
        .any(|k| lower.contains(k) || query.contains(k))
    {
        push(&["tencent.com", "qq.com"]);
    }
    domains.into_iter().take(3).map(ToString::to_string).collect()
}

pub fn extract_research_scope_terms(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut add = |s: String| {
        if !s.is_empty() && seen.insert(s.clone()) && out.len() < 12 {
            out.push(s);
        }
    };
    for m in SCOPE_ALNUM_RE.find_iter(text) {
        add(m.as_str().to_ascii_lowercase());
    }
    for m in SCOPE_VER_RE.find_iter(text) {
        let compact: String = m.as_str().chars().filter(|c| !c.is_whitespace()).collect();
        add(compact.to_ascii_lowercase());
    }
    for caps in SCOPE_QUOTE_RE.captures_iter(text) {
        if let Some(m) = caps.get(1) {
            let term = m
                .as_str()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            add(term);
        }
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebResearchRequirements {
    pub scope_terms: Vec<String>,
    pub asks_complete_list: bool,
    pub asks_rollout_list: bool,
    pub asks_stable_release: bool,
    pub asks_official_source: bool,
    pub requires_authoritative_source: bool,
    pub asks_source_backed_fact: bool,
    pub asks_freshness: bool,
    pub asks_fact_check: bool,
    pub asks_high_credibility: bool,
    pub requires_fetch: bool,
    pub preserve_scope: bool,
    pub requires_independent_confirmation: bool,
}

static RE_COMPLETE_LIST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:(?:全部|完整|所有|全量).{0,8}(?:名单|列表|清单)|(?:名单|列表|清单).{0,8}(?:全部|完整|所有|全量)|(?:列出|列一下|整理|汇总|给我|发给我|查一下|查下|查询|搜索|检索).{0,12}(?:(?:全部|完整|所有|全量|每个|每一款).{0,6})?(?:升级|适配|推送)?(?:机型|型号|条目|项目|步骤|文件|成员|名单|列表|清单)|(?:全部|完整|所有|全量|每个|每一款).{0,8}(?:升级|适配|推送)?(?:机型|型号).{0,8}(?:名单|列表|清单|列出|列一下|整理|给我|发给我|有哪些|都有哪些))")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static RE_ROLLOUT_LIST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:(?:升级|适配|推送|更新).{0,10}(?:名单|列表|计划|批次|机型|时间表|时间|安排)|(?:名单|列表|计划|批次|机型|时间表|时间|安排).{0,10}(?:升级|适配|推送|更新))")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static RE_STABLE_REL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:正式版|稳定版|正式推送|stable\s+(?:release|build|rollout))")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

pub fn build_web_research_requirements(instruction: &str) -> WebResearchRequirements {
    let val = instruction.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = val.to_ascii_lowercase();
    let has_any = |words: &[&str]| words.iter().any(|w| val.contains(w) || lower.contains(w));

    let asks_complete_list = RE_COMPLETE_LIST.is_match(&val);
    let asks_rollout_list = RE_ROLLOUT_LIST.is_match(&val);
    let asks_stable_release = RE_STABLE_REL.is_match(&val);
    let asks_freshness = has_any(&[
        "最新", "目前", "现在", "当前", "截至", "实时", "近期", "今天", "今日", "昨天", "明天", "最近",
    ]);
    let asks_fact_check = has_any(&[
        "核实", "核查", "查证", "查真", "真假", "是否真实", "是否属实", "有没有发生", "是否发生", "是否存在",
    ]);
    let asks_high_credibility = has_any(&["可信", "可靠", "权威", "原始", "高质量", "准确", "严谨"]);
    let has_research_action = has_any(&[
        "联网", "上网", "搜索", "搜一下", "搜下", "搜查", "查一下", "查下", "查询", "检索", "核实",
        "核查", "查证", "查真", "确认一下", "核对一下", "找一下", "找找",
    ]);
    let has_source_request = has_any(&[
        "官方文档", "官方说明", "官方公告", "官方来源", "官方链接", "正式文档", "正式说明",
        "正式公告", "正式来源", "原始来源", "权威来源", "出处", "链接", "依据", "证据",
    ]);
    let has_current_fact_topic = has_any(&[
        "限制", "配额", "额度", "tpm", "rpm", "费率", "价格", "版本", "政策", "条款", "公告",
        "通报", "计划", "发布", "升级", "适配", "名单", "推送", "api", "接口", "文档", "说明", "配置",
    ]);
    let asks_current_fact = (asks_freshness || has_source_request) && has_current_fact_topic;
    let asks_research_backed_analysis = asks_high_credibility
        && (has_research_action || asks_current_fact || has_source_request || asks_fact_check);
    let asks_official_source = (has_any(&["官方", "正式", "公告", "通报", "发布", "升级", "适配", "名单", "推送"])
        && (has_research_action || asks_current_fact || asks_complete_list))
        || asks_rollout_list;
    let requires_authoritative_source = asks_rollout_list
        || (has_any(&["官方", "正式", "官方来源", "官方名单", "官方说明"])
            && (has_research_action || asks_current_fact || asks_complete_list))
        || (asks_complete_list && has_any(&["升级", "适配", "名单", "推送", "公告", "通报", "版本"]))
        || asks_research_backed_analysis;
    let asks_source_backed_fact = has_any(&[
        "发布", "升级", "适配", "名单", "推送", "版本", "价格", "政策", "公告", "通报", "计划",
        "限制", "配额", "额度", "tpm", "rpm", "费率", "条款",
    ]) && (has_research_action || asks_current_fact || asks_complete_list || asks_fact_check);
    let scope_terms = extract_research_scope_terms(&val);
    let requires_fetch = asks_complete_list
        || asks_official_source
        || asks_source_backed_fact
        || asks_current_fact
        || asks_fact_check;
    let preserve_scope = requires_fetch && (!scope_terms.is_empty() || asks_complete_list);

    WebResearchRequirements {
        scope_terms,
        asks_complete_list,
        asks_rollout_list,
        asks_stable_release,
        asks_official_source,
        requires_authoritative_source,
        asks_source_backed_fact,
        asks_freshness,
        asks_fact_check,
        asks_high_credibility,
        requires_fetch,
        preserve_scope,
        requires_independent_confirmation: asks_fact_check || asks_research_backed_analysis,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlClassification {
    pub category: String,
    pub domain: String,
    pub direct: bool,
    pub auto_fetch_eligible: bool,
    pub reason: String,
}

fn matches_host_suffix(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn is_search_redirect(host: &str, path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    ((matches_host_suffix(host, "baidu.com")
        || matches_host_suffix(host, "so.com")
        || matches_host_suffix(host, "sogou.com"))
        && p.starts_with("/link"))
        || (matches_host_suffix(host, "bing.com") && p.starts_with("/ck/a"))
        || (matches_host_suffix(host, "google.com") && p.starts_with("/url"))
}

fn is_search_page(host: &str, path: &str, parsed: &Url) -> bool {
    let p = path.to_ascii_lowercase();
    let seg_match = |prefixes: &[&str]| {
        prefixes
            .iter()
            .any(|&pre| p == pre || p.starts_with(&format!("{pre}/")))
    };
    if (matches_host_suffix(host, "baidu.com") || matches_host_suffix(host, "so.com"))
        && seg_match(&["/s", "/search", "/ns"])
    {
        return true;
    }
    if matches_host_suffix(host, "bing.com") && seg_match(&["/search", "/images"]) {
        return true;
    }
    if matches_host_suffix(host, "ai.so.com") && seg_match(&["/search"]) {
        return true;
    }
    if matches_host_suffix(host, "image.so.com") && p.starts_with("/i") {
        return true;
    }
    if matches_host_suffix(host, "sogou.com") && seg_match(&["/web", "/news"]) {
        return true;
    }
    if matches_host_suffix(host, "google.com") && p.starts_with("/search") {
        return true;
    }
    if matches_host_suffix(host, "yahoo.com") && seg_match(&["/search"]) {
        return true;
    }
    if matches_host_suffix(host, "duckduckgo.com") && seg_match(&["/html", "/search"]) {
        return true;
    }
    if matches_host_suffix(host, "qq.com") && seg_match(&["/page/real/search_news"]) {
        return true;
    }
    let clean_p = p.trim_end_matches('/');
    if matches!(clean_p, "/s" | "/search" | "/so")
        && parsed
            .query_pairs()
            .any(|(k, _)| matches!(k.as_ref(), "q" | "wd" | "keyword" | "query"))
    {
        return true;
    }
    false
}

pub fn classify_web_url(raw_url: &str) -> UrlClassification {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return UrlClassification {
            category: "invalid".into(),
            domain: String::new(),
            direct: false,
            auto_fetch_eligible: false,
            reason: "URL 无效或不是 HTTP(S)".into(),
        };
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return UrlClassification {
            category: "invalid".into(),
            domain: String::new(),
            direct: false,
            auto_fetch_eligible: false,
            reason: "URL 无效或不是 HTTP(S)".into(),
        };
    }
    let domain = normalize_host(parsed.host_str().unwrap_or(""));
    let path_and_query = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_string(),
    };
    if ERROR_PATH_RE1.is_match(&path_and_query)
        || ERROR_PATH_RE2.is_match(&path_and_query)
        || ERROR_PATH_RE3.is_match(&path_and_query)
        || ERROR_PATH_RE4.is_match(&path_and_query)
    {
        return UrlClassification {
            category: "error_page".into(),
            domain,
            direct: false,
            auto_fetch_eligible: false,
            reason: "URL 指向已知错误或验证页面".into(),
        };
    }
    if is_search_redirect(&domain, parsed.path()) {
        return UrlClassification {
            category: "search_redirect".into(),
            domain,
            direct: false,
            auto_fetch_eligible: false,
            reason: "搜索引擎中转链接，不是原始来源".into(),
        };
    }
    if is_search_page(&domain, parsed.path(), &parsed) {
        return UrlClassification {
            category: "search_page".into(),
            domain,
            direct: false,
            auto_fetch_eligible: false,
            reason: "搜索或图片结果页，不是正文来源".into(),
        };
    }
    UrlClassification {
        category: "direct".into(),
        domain,
        direct: true,
        auto_fetch_eligible: true,
        reason: "直接网页来源".into(),
    }
}

pub fn normalize_web_url_key(raw_url: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw_url.trim()) else {
        return String::new();
    };
    parsed.set_fragment(None);
    let kept_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| !TRACKING_PARAM_RE.is_match(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept_pairs.is_empty() {
        parsed.set_query(None);
    } else {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in kept_pairs {
            qp.append_pair(&k, &v);
        }
        drop(qp);
    }
    if let Some(host) = parsed.host_str().map(normalize_host) {
        let _ = parsed.set_host(Some(&host));
    }
    let path = parsed.path().to_string();
    if path != "/" && path.ends_with('/') {
        parsed.set_path(path.trim_end_matches('/'));
    }
    parsed.to_string()
}

fn compact_text(raw: &str) -> String {
    let stripped = WEB_BRACKET_RE.replace_all(raw, " ");
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssessedSearchCandidate {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub source: String,
    pub provider_content: String,
    pub published_at: Option<i64>,
    pub relevance_score: Option<f64>,
    pub engine_hits: usize,
    pub domain: String,
    pub source_category: String,
    pub direct_source: bool,
    pub auto_fetch_eligible: bool,
    pub usable_evidence: bool,
    pub source_score: i32,
    pub source_tier: String,
    pub authority_tier: String,
    pub authority_score: i32,
    pub source_reasons: Vec<String>,
    pub quality_reason: String,
    pub evidence_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateScore {
    pub score: i32,
    pub tier: String,
    pub authority_tier: String,
    pub authority_score: i32,
    pub reasons: Vec<String>,
}

pub fn score_web_source_candidate(
    url: &str,
    title: &str,
    snippet: &str,
    relevance_score: Option<f64>,
    engine_hits: usize,
    query: &str,
) -> CandidateScore {
    let url_info = classify_web_url(url);
    if !url_info.direct {
        return CandidateScore {
            score: -1000,
            tier: "unusable".into(),
            authority_tier: "unknown".into(),
            authority_score: 0,
            reasons: vec![url_info.reason],
        };
    }
    let clean_title = compact_text(title);
    let clean_snippet = compact_text(snippet);
    let parsed = Url::parse(url).ok();
    let norm_query = compact_text(query).to_lowercase();
    let haystack = format!("{clean_title} {clean_snippet}").to_lowercase();
    let authority = get_web_source_authority(&url_info.domain);

    let mut score = 20i32;
    let mut reasons = vec!["直接来源".to_string()];

    if let Some(rel) = relevance_score
        && rel.is_finite()
    {
        let add = (rel.round() as i32).clamp(0, 45);
        score += add;
        reasons.push(format!("相关性{}", rel.round() as i32));
    }
    if engine_hits > 1 {
        score += (((engine_hits - 1) * 4) as i32).min(12);
        reasons.push(format!("多个搜索引擎同时命中{engine_hits}次"));
    }
    if !norm_query.is_empty() && haystack.contains(&norm_query) {
        score += 8;
        reasons.push("标题或摘要覆盖完整查询".into());
    }
    let snip_chars = clean_snippet.chars().count();
    if snip_chars >= 80 {
        score += 8;
    } else if snip_chars >= 24 {
        score += 3;
    } else {
        reasons.push("摘要较短".into());
    }

    let weak_path = parsed
        .as_ref()
        .is_some_and(|p| is_weak_landing_or_utility_path(p.path()));
    match authority.tier.as_str() {
        "official" => {
            score += if weak_path { 5 } else { 35 };
            reasons.push(
                if weak_path {
                    "官方域名但属于首页或功能页"
                } else {
                    "已识别为官方或公共权威域名"
                }
                .into(),
            );
        }
        "claimed_official" => {
            score += if weak_path { 2 } else { 8 };
            reasons.push("域名带有疑似官方标识，仍需核验".into());
        }
        "media" => {
            reasons.push("媒体或内容平台，仅作转述线索".into());
        }
        _ => {}
    }

    if weak_path {
        score -= 30;
        reasons.push("站点首页或非正文功能页".into());
    } else if parsed
        .as_ref()
        .is_some_and(|p| ARTICLE_PATH_RE.is_match(p.path()))
    {
        score += 6;
        reasons.push("疑似正文路径".into());
    }
    if ["官方", "公告", "通报", "通知", "发布说明", "完整名单", "升级名单", "适配名单"]
        .iter()
        .any(|k| clean_title.contains(k) || clean_snippet.contains(k))
    {
        score += 6;
        reasons.push("标题或摘要带研究任务信号".into());
    }

    let tier = if weak_path {
        "landing"
    } else if authority.tier == "official" {
        "authoritative"
    } else if authority.tier == "media" {
        "media"
    } else {
        "direct"
    }
    .to_string();

    CandidateScore {
        score,
        tier,
        authority_tier: authority.tier,
        authority_score: authority.score,
        reasons,
    }
}

fn extract_site_root(domain: &str) -> String {
    let host = normalize_host(domain);
    if host.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = host.split('.').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        return host;
    }
    let last_two = format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]);
    let second_level_cc = matches!(
        parts[parts.len() - 2],
        "com" | "net" | "org" | "gov" | "edu" | "co" | "ac"
    ) && matches!(
        parts[parts.len() - 1],
        "cn" | "hk" | "tw" | "uk" | "jp" | "au" | "sg"
    );
    if second_level_cc && parts.len() >= 3 {
        format!("{}.{last_two}", parts[parts.len() - 3])
    } else {
        last_two
    }
}

fn order_by_domain_diversity(candidates: Vec<AssessedSearchCandidate>) -> Vec<AssessedSearchCandidate> {
    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    let mut seen = HashSet::new();
    for item in candidates {
        let root = if !item.domain.is_empty() {
            extract_site_root(&item.domain)
        } else {
            Url::parse(&item.url)
                .ok()
                .and_then(|u| u.host_str().map(extract_site_root))
                .unwrap_or_default()
        };
        if !root.is_empty() && seen.insert(root) {
            primary.push(item);
        } else {
            secondary.push(item);
        }
    }
    primary.extend(secondary);
    primary
}

pub fn select_diverse_auto_fetch_candidates(
    urls_and_titles: &[(String, String)],
    max_count: usize,
    already_fetched: &HashSet<String>,
) -> Vec<(String, String)> {
    if max_count == 0 {
        return Vec::new();
    }
    let mut seen_keys = HashSet::new();
    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    let mut seen_roots = HashSet::new();

    for (raw_url, title) in urls_and_titles {
        let url = raw_url.trim();
        let info = classify_web_url(url);
        if url.is_empty() || !info.auto_fetch_eligible {
            continue;
        }
        let key = {
            let k = normalize_web_url_key(url);
            if k.is_empty() { url.to_string() } else { k }
        };
        if already_fetched.contains(&key) || !seen_keys.insert(key) {
            continue;
        }
        let root = extract_site_root(&info.domain);
        if !root.is_empty() && seen_roots.insert(root) {
            primary.push((url.to_string(), title.clone()));
        } else {
            secondary.push((url.to_string(), title.clone()));
        }
    }
    primary.extend(secondary);
    primary.truncate(max_count);
    primary
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssessedSearchResults {
    pub results: Vec<AssessedSearchCandidate>,
    pub quality: String,
    pub usable_evidence_count: usize,
    pub independent_source_count: usize,
    pub independent_domains: Vec<String>,
    pub evidence_keys: Vec<String>,
    pub auto_fetch_candidates: Vec<AssessedSearchCandidate>,
    pub direct_candidates: Vec<AssessedSearchCandidate>,
    pub authoritative_source_count: usize,
    pub media_source_count: usize,
    pub sufficient_for_sensitive_claims: bool,
}

pub fn assess_search_results(
    raw_items: &[AssessedSearchCandidate],
    query: &str,
) -> AssessedSearchResults {
    let mut enriched: Vec<AssessedSearchCandidate> = raw_items
        .iter()
        .map(|item| {
            let url_info = classify_web_url(&item.url);
            let snippet = compact_text(&item.snippet);
            let title = compact_text(&item.title);
            let has_useful_snippet = snippet.chars().count() >= 24;
            let usable = url_info.direct && has_useful_snippet;
            let evidence_key = if usable {
                normalize_web_url_key(&item.url)
            } else {
                String::new()
            };
            let sc = score_web_source_candidate(
                &item.url,
                &title,
                &snippet,
                item.relevance_score,
                item.engine_hits,
                query,
            );
            AssessedSearchCandidate {
                title,
                url: item.url.clone(),
                snippet,
                source: item.source.clone(),
                provider_content: item.provider_content.clone(),
                published_at: item.published_at,
                relevance_score: item.relevance_score,
                engine_hits: item.engine_hits,
                domain: url_info.domain,
                source_category: url_info.category,
                direct_source: url_info.direct,
                auto_fetch_eligible: url_info.auto_fetch_eligible,
                usable_evidence: usable,
                source_score: sc.score,
                source_tier: sc.tier,
                authority_tier: sc.authority_tier,
                authority_score: sc.authority_score,
                source_reasons: sc.reasons,
                quality_reason: if usable {
                    "直接来源且搜索摘要包含有效文本".into()
                } else {
                    url_info.reason
                },
                evidence_key,
            }
        })
        .collect();

    enriched.sort_by(|a, b| {
        b.source_score.cmp(&a.source_score).then_with(|| {
            b.relevance_score
                .unwrap_or(0.0)
                .partial_cmp(&a.relevance_score.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });

    let mut ind_domains = Vec::new();
    let mut ev_keys = Vec::new();
    let mut usable_count = 0usize;
    for item in &enriched {
        if item.usable_evidence {
            usable_count += 1;
            if !item.domain.is_empty() && !ind_domains.contains(&item.domain) {
                ind_domains.push(item.domain.clone());
            }
            if !item.evidence_key.is_empty() && !ev_keys.contains(&item.evidence_key) {
                ev_keys.push(item.evidence_key.clone());
            }
        }
    }

    let quality = if ind_domains.len() >= 3 && ev_keys.len() >= 3 {
        "high"
    } else if ind_domains.len() >= 2 && ev_keys.len() >= 2 {
        "medium"
    } else {
        "low"
    }
    .to_string();

    let direct_candidates: Vec<AssessedSearchCandidate> = enriched
        .iter()
        .filter(|i| i.auto_fetch_eligible)
        .cloned()
        .collect();

    let eff_auth_rank = |item: &AssessedSearchCandidate| -> i32 {
        if item.source_tier == "landing" {
            return 0;
        }
        if item.relevance_score.is_some_and(|r| r < 6.0) {
            return 0;
        }
        match item.authority_tier.as_str() {
            "official" => 3,
            "claimed_official" => 2,
            _ => 0,
        }
    };

    let mut sorted_auto: Vec<AssessedSearchCandidate> = direct_candidates
        .iter()
        .filter(|item| {
            item.usable_evidence
                || (is_likely_authoritative_web_domain(&item.domain)
                    && item.source_tier != "landing")
        })
        .cloned()
        .collect();

    sorted_auto.sort_by(|a, b| {
        let a_land = i32::from(a.source_tier == "landing");
        let b_land = i32::from(b.source_tier == "landing");
        a_land
            .cmp(&b_land)
            .then_with(|| eff_auth_rank(b).cmp(&eff_auth_rank(a)))
            .then_with(|| b.source_score.cmp(&a.source_score))
            .then_with(|| {
                b.relevance_score
                    .unwrap_or(0.0)
                    .partial_cmp(&a.relevance_score.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let auto_fetch_candidates = order_by_domain_diversity(sorted_auto);
    let authoritative_source_count = auto_fetch_candidates
        .iter()
        .filter(|i| i.authority_tier == "official")
        .count();
    let media_source_count = auto_fetch_candidates
        .iter()
        .filter(|i| i.authority_tier == "media")
        .count();

    AssessedSearchResults {
        results: enriched,
        quality,
        usable_evidence_count: usable_count,
        independent_source_count: ind_domains.len(),
        independent_domains: ind_domains,
        evidence_keys: ev_keys,
        auto_fetch_candidates,
        direct_candidates,
        authoritative_source_count,
        media_source_count,
        sufficient_for_sensitive_claims: false,
    }
}

fn detect_release_stage(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    let beta = ["beta", "内测", "公测", "测试版", "预览版", "开发者预览", "developer preview", "release candidate"]
        .iter()
        .any(|k| text.contains(k) || lower.contains(k));
    let stable = ["正式版", "稳定版", "正式推送", "stable release", "stable build", "stable rollout", "general availability"]
        .iter()
        .any(|k| text.contains(k) || lower.contains(k));
    match (beta, stable) {
        (true, true) => "mixed",
        (true, false) => "beta",
        (false, true) => "stable",
        (false, false) => "unknown",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssessedFetchedContent {
    pub ok: bool,
    pub security_blocked: bool,
    pub terminal: bool,
    pub recoverable: bool,
    pub retryable: bool,
    pub summary: String,
    pub content: String,
    pub quality: String,
    pub content_quality: String,
    pub source_authority: String,
    pub authority_score: i32,
    pub usable_evidence: bool,
    pub reason: String,
    pub reason_code: String,
    pub requested_url: String,
    pub effective_url: String,
    pub domain: String,
    pub source_category: String,
    pub content_chars: usize,
    pub coverage: String,
    pub release_stage: String,
    pub truncated: bool,
    pub embedded_list_only: bool,
    pub authoritative_domain: bool,
    pub evidence_key: String,
}

static LEADING_VIEW_NOTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^（(?:页内(?:未命中)?关键词|offset=)[^\n]*）")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static TRAILING_TRUNC_NOTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\n\.\.\.\((?:已截断|已到达正文末尾|更多命中已截断)[^\n]*\)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static EXPLICIT_FAILURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^【[^】]+失败】").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static OFFSET_OUT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^（offset=\d+\s*已超出正文总长度")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

pub fn assess_fetched_content(
    requested_url: &str,
    content: &str,
    explicit_user_url: bool,
) -> AssessedFetchedContent {
    let prefix = FETCH_PREFIX_RE
        .find(content)
        .map_or("", |m| m.as_str());
    let effective_url = FINAL_URL_IN_PREFIX_RE
        .captures_iter(prefix)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .last()
        .unwrap_or_else(|| requested_url.to_string());
    let url_info = classify_web_url(&effective_url);
    let body = content[prefix.len()..].trim();
    let stripped_lead = LEADING_VIEW_NOTE_RE.replace(body, "");
    let stripped_both = TRAILING_TRUNC_NOTE_RE.replace_all(&stripped_lead, "");
    let text = compact_text(&stripped_both);
    let text_chars = text.chars().count();

    let explicit_failure = EXPLICIT_FAILURE_RE.is_match(body);
    let security_blocked = explicit_failure && has_explicit_terminal_web_block_response(body);
    let p_lower = prefix.to_ascii_lowercase();
    let is_structured = p_lower.contains("(json")
        || p_lower.contains("(yaml")
        || p_lower.contains("(gitea")
        || p_lower.contains("(github");

    let head120: String = text.chars().take(120).collect();
    let head120_lower = head120.to_ascii_lowercase();
    let starts_with_wall = [
        "just a moment",
        "attention required",
        "access denied",
        "请完成验证",
        "安全验证",
        "验证码",
        "404",
        "403",
        "页面不存在",
    ]
    .iter()
    .any(|p| head120_lower.starts_with(p));
    let error_content = (ERROR_CONTENT_RE1.is_match(&text) || ERROR_CONTENT_RE2.is_match(&text))
        && !(text_chars >= 900 && !starts_with_wall)
        && !((p_lower.contains("(gitea") || p_lower.contains("(github")) && text_chars >= 600);

    let min_usable_chars = if is_structured {
        30
    } else if explicit_user_url {
        40
    } else {
        180
    };

    let mut usable_evidence = true;
    let mut quality = "high".to_string();
    let mut reason = "已提取直接网页正文".to_string();
    let mut reason_code = String::new();

    if explicit_failure {
        usable_evidence = false;
        quality = "none".into();
        let b_lower = body.to_ascii_lowercase();
        let http_status = HTTP_STATUS_RE
            .captures(body)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
        if security_blocked {
            let meta_blk = body.contains("云元数据") || body.contains("链路本地");
            reason_code = if meta_blk {
                "metadata_blocked"
            } else {
                "ssrf_private_blocked"
            }
            .into();
            reason = if meta_blk {
                "云元数据或链路本地地址禁止访问"
            } else {
                "本机或内网地址未经授权，已被 SSRF 策略阻止"
            }
            .into();
        } else if let Some(st) = http_status {
            reason_code = format!("http_{st}");
            reason = format!("目标网页返回 HTTP {st}");
        } else if body.contains("反爬") || body.contains("人机验证") || body.contains("验证页") {
            reason_code = "bot_wall".into();
            reason = "目标网页要求验证，未提取到正文".into();
        } else if b_lower.contains("[dns_failed]")
            || body.contains("域名解析失败")
            || b_lower.contains("enotfound")
            || b_lower.contains("eai_again")
        {
            reason_code = "dns_failed".into();
            reason = "目标域名解析失败".into();
        } else if b_lower.contains("[connection_refused]")
            || body.contains("目标服务拒绝连接")
            || b_lower.contains("econnrefused")
        {
            reason_code = "connection_refused".into();
            reason = "目标服务器拒绝连接".into();
        } else if b_lower.contains("[tls_cert_invalid]")
            || body.contains("证书校验失败")
            || b_lower.contains("self_signed")
            || b_lower.contains("cert_")
        {
            reason_code = "tls_cert_invalid".into();
            reason = "目标服务器 TLS 证书校验失败".into();
        } else if b_lower.contains("[connection_interrupted]")
            || body.contains("连接被意外中断")
            || b_lower.contains("econnreset")
            || b_lower.contains("socket hang up")
        {
            reason_code = "connection_interrupted".into();
            reason = "与目标服务器的连接被中断".into();
        } else if b_lower.contains("[network_unreachable]")
            || body.contains("目标网络或主机不可达")
            || b_lower.contains("enetunreach")
        {
            reason_code = "network_unreachable".into();
            reason = "目标网络或主机不可达".into();
        } else if b_lower.contains("[connection_timeout]")
            || body.contains("超时")
            || b_lower.contains("timed out")
            || b_lower.contains("etimedout")
        {
            reason_code = "timeout".into();
            reason = "请求目标网页超时".into();
        } else {
            reason_code = "fetch_failed".into();
            reason = "网页抓取明确失败".into();
        }
    } else if !url_info.direct {
        usable_evidence = false;
        quality = "none".into();
        reason = url_info.reason.clone();
    } else if OFFSET_OUT_RE.is_match(body) {
        usable_evidence = false;
        quality = "none".into();
        reason_code = "offset_out_of_range".into();
        reason = "请求的 offset 已超出网页正文总长度，无更多内容".into();
    } else if error_content {
        usable_evidence = false;
        quality = "none".into();
        reason_code = "error_page".into();
        reason = "页面正文疑似错误、验证或升级提示".into();
    } else if text_chars < min_usable_chars {
        usable_evidence = false;
        quality = "low".into();
        reason_code = "short_content".into();
        reason = format!("正文过短（{text_chars} 字），不足以作为可靠证据");
    } else if text_chars < 600 {
        quality = "medium".into();
        reason = if explicit_user_url {
            format!("已提取目标页面正文（{text_chars} 字）")
        } else {
            format!("正文较短（{text_chars} 字），只能作为有限证据")
        };
    }

    let final_chars = if reason_code == "offset_out_of_range" {
        0
    } else {
        text_chars
    };
    let evidence_key = if usable_evidence {
        normalize_web_url_key(&effective_url)
    } else {
        String::new()
    };
    let truncated = content.contains("已截断") || content.contains("字符上限");
    let has_complete_lang = ["完整名单", "全部名单", "完整列表", "全部列表", "名单如下"]
        .iter()
        .any(|k| text.contains(k));
    let has_partial_lang = [
        "首批", "部分", "其中", "例如", "代表", "陆续", "后续", "第一批", "第二批", "部分机型",
        "仅列出", "不完整",
    ]
    .iter()
    .any(|k| text.contains(k));
    let negates_complete = ["并非完整", "不是完整", "仅为部分", "并非全部", "不是全部"]
        .iter()
        .any(|k| text.contains(k));
    let embedded_list_only = ["详见下图", "详见配图", "详见图片", "详见表格", "如下图", "见图", "图片显示", "表格如下"]
        .iter()
        .any(|k| text.contains(k));
    let partial_view = body.starts_with("（页内") || body.contains("...(已到达正文末尾：");
    let coverage = if partial_view || truncated || negates_complete || embedded_list_only {
        "partial"
    } else if has_complete_lang && !has_partial_lang {
        "complete"
    } else if has_partial_lang {
        "partial"
    } else {
        "unknown"
    }
    .to_string();

    let authority = get_web_source_authority(&url_info.domain);
    let release_stage = detect_release_stage(&text).to_string();
    let authoritative_domain = authority.tier == "official";
    let content_quality = quality.clone();
    let evidence_quality = if usable_evidence {
        if authoritative_domain && coverage != "partial" && content_quality == "high" {
            "high"
        } else {
            "medium"
        }
    } else {
        "none"
    }
    .to_string();

    let final_q = if usable_evidence {
        evidence_quality.clone()
    } else {
        content_quality.clone()
    };

    AssessedFetchedContent {
        ok: usable_evidence,
        security_blocked,
        terminal: security_blocked,
        recoverable: !usable_evidence && !security_blocked,
        retryable: !usable_evidence && !security_blocked,
        summary: if usable_evidence {
            format!("网页正文可用，证据质量={evidence_quality}")
        } else {
            format!("网页内容不可作为可靠证据：{reason}")
        },
        content: content.to_string(),
        quality: final_q,
        content_quality,
        source_authority: authority.tier,
        authority_score: authority.score,
        usable_evidence,
        reason,
        reason_code,
        requested_url: requested_url.to_string(),
        effective_url,
        domain: url_info.domain,
        source_category: url_info.category,
        content_chars: final_chars,
        coverage,
        release_stage,
        truncated,
        embedded_list_only,
        authoritative_domain,
        evidence_key,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebEvidenceState {
    pub evidence_keys: BTreeSet<String>,
    pub fetched_evidence_keys: BTreeSet<String>,
    pub domains: BTreeSet<String>,
    pub fetched_authoritative_domains: BTreeSet<String>,
    pub fetched_source_domains: BTreeSet<String>,
    pub independent_fetched_domain_count: usize,
    pub usable_fetch_count: usize,
    pub fetched_source_count: usize,
    pub coverage: String,
    pub coverage_sources: usize,
    pub truncated_fetch_count: usize,
    pub fetched_beta_evidence_keys: BTreeSet<String>,
    pub fetched_stable_evidence_keys: BTreeSet<String>,
    pub beta_fetch_count: usize,
    pub stable_fetch_count: usize,
    pub low_quality_count: usize,
    pub search_count: usize,
    pub fetch_count: usize,
    pub search_unavailable_count: usize,
    pub search_failure_count: usize,
    pub search_success_count: usize,
    pub search_unavailable: bool,
    pub terminal_failure: bool,
    pub terminal_failure_reason: String,
    pub quality: String,
    pub sufficient_for_sensitive_claims: bool,
}

impl Default for WebEvidenceState {
    fn default() -> Self {
        Self {
            evidence_keys: BTreeSet::new(),
            fetched_evidence_keys: BTreeSet::new(),
            domains: BTreeSet::new(),
            fetched_authoritative_domains: BTreeSet::new(),
            fetched_source_domains: BTreeSet::new(),
            independent_fetched_domain_count: 0,
            usable_fetch_count: 0,
            fetched_source_count: 0,
            coverage: "unknown".into(),
            coverage_sources: 0,
            truncated_fetch_count: 0,
            fetched_beta_evidence_keys: BTreeSet::new(),
            fetched_stable_evidence_keys: BTreeSet::new(),
            beta_fetch_count: 0,
            stable_fetch_count: 0,
            low_quality_count: 0,
            search_count: 0,
            fetch_count: 0,
            search_unavailable_count: 0,
            search_failure_count: 0,
            search_success_count: 0,
            search_unavailable: false,
            terminal_failure: false,
            terminal_failure_reason: String::new(),
            quality: "low".into(),
            sufficient_for_sensitive_claims: false,
        }
    }
}

pub fn has_insufficient_web_evidence_for_requirements(
    state: &WebEvidenceState,
    reqs: &WebResearchRequirements,
) -> bool {
    if !reqs.requires_fetch {
        return false;
    }
    if state.usable_fetch_count == 0 {
        return true;
    }
    if reqs.requires_independent_confirmation && state.independent_fetched_domain_count < 2 {
        return true;
    }
    if reqs.requires_authoritative_source && state.fetched_authoritative_domains.is_empty() {
        return true;
    }
    if reqs.asks_complete_list && (state.coverage != "complete" || state.coverage_sources < 1) {
        return true;
    }
    if reqs.asks_stable_release && state.stable_fetch_count < 1 {
        return true;
    }
    false
}

pub fn update_web_evidence_state(
    prev: &WebEvidenceState,
    tool_name: &str,
    data: &Value,
) -> WebEvidenceState {
    let mut cur = prev.clone();
    if tool_name == "web_search" {
        cur.search_count += 1;
        let unavail = data["searchUnavailable"].as_bool() == Some(true)
            || data["search_unavailable"].as_bool() == Some(true);
        let trans_fail = data["transportFailure"].as_bool() == Some(true)
            || data["transport_failure"].as_bool() == Some(true);
        if unavail {
            cur.search_unavailable_count += 1;
        }
        if unavail || trans_fail {
            cur.search_failure_count += 1;
        } else {
            cur.search_success_count += 1;
        }
        cur.search_unavailable = unavail;
        for field in ["evidenceKeys", "evidence_keys"] {
            if let Some(arr) = data[field].as_array() {
                for v in arr.iter().filter_map(Value::as_str) {
                    if !v.is_empty() {
                        cur.evidence_keys.insert(v.to_string());
                    }
                }
            }
        }
        for field in ["independentDomains", "independent_domains"] {
            if let Some(arr) = data[field].as_array() {
                for v in arr.iter().filter_map(Value::as_str) {
                    if !v.is_empty() {
                        cur.domains.insert(v.to_string());
                    }
                }
            }
        }
        let usable_cnt = data["usableEvidenceCount"]
            .as_u64()
            .or_else(|| data["usable_evidence_count"].as_u64())
            .unwrap_or(0);
        if usable_cnt == 0 {
            cur.low_quality_count += 1;
        }
    } else if tool_name == "web_fetch" {
        cur.fetch_count += 1;
        let facts = data.get("facts").unwrap_or(data);
        let sec_blk = facts["securityBlocked"].as_bool() == Some(true)
            || facts["security_blocked"].as_bool() == Some(true)
            || facts["terminal"].as_bool() == Some(true);
        if sec_blk {
            cur.terminal_failure = true;
            cur.terminal_failure_reason = facts["reason"]
                .as_str()
                .or_else(|| data["reason"].as_str())
                .unwrap_or("网页访问被安全策略阻止")
                .to_string();
        }
        let usable = facts["usableEvidence"].as_bool() == Some(true)
            || facts["usable_evidence"].as_bool() == Some(true);
        if usable {
            let ek = facts["evidenceKey"]
                .as_str()
                .or_else(|| facts["evidence_key"].as_str())
                .unwrap_or("");
            let stage = facts["releaseStage"]
                .as_str()
                .or_else(|| facts["release_stage"].as_str())
                .unwrap_or("unknown");
            let dom = facts["domain"].as_str().unwrap_or("");
            let auth_dom = facts["authoritativeDomain"].as_bool() == Some(true)
                || facts["authoritative_domain"].as_bool() == Some(true)
                || is_likely_authoritative_web_domain(dom);
            let cov = facts["coverage"].as_str().unwrap_or("unknown");
            let trunc = facts["truncated"].as_bool() == Some(true);

            if !ek.is_empty() {
                cur.evidence_keys.insert(ek.to_string());
                cur.fetched_evidence_keys.insert(ek.to_string());
                if stage == "beta" {
                    cur.fetched_beta_evidence_keys.insert(ek.to_string());
                } else if matches!(stage, "stable" | "mixed") {
                    cur.fetched_stable_evidence_keys.insert(ek.to_string());
                }
            }
            if !dom.is_empty() {
                cur.domains.insert(dom.to_string());
                cur.fetched_source_domains.insert(dom.to_string());
                if auth_dom {
                    cur.fetched_authoritative_domains.insert(dom.to_string());
                }
            }
            if cov == "complete" {
                cur.coverage = "complete".into();
                cur.coverage_sources += 1;
            } else if cov == "partial" || trunc {
                if cur.coverage != "complete" {
                    cur.coverage = "partial".into();
                }
                if trunc {
                    cur.truncated_fetch_count += 1;
                }
            }
        } else {
            cur.low_quality_count += 1;
        }
    }

    cur.independent_fetched_domain_count = cur.fetched_source_domains.len();
    cur.usable_fetch_count = cur.fetched_evidence_keys.len();
    cur.fetched_source_count = cur.fetched_evidence_keys.len();
    cur.beta_fetch_count = cur.fetched_beta_evidence_keys.len();
    cur.stable_fetch_count = cur.fetched_stable_evidence_keys.len();
    cur.quality = if !cur.fetched_authoritative_domains.is_empty()
        && cur.usable_fetch_count >= 1
        && cur.coverage != "partial"
    {
        "high"
    } else if cur.usable_fetch_count >= 1 {
        "medium"
    } else {
        "low"
    }
    .into();
    cur.sufficient_for_sensitive_claims =
        cur.usable_fetch_count >= 2 && cur.independent_fetched_domain_count >= 2;
    cur
}

/// Deterministic 13-field JSON fingerprint (using sorted `BTreeSet`s so order never jitters).
pub fn build_web_evidence_fingerprint(state: &WebEvidenceState) -> String {
    json!({
        "evidenceKeys": state.evidence_keys,
        "fetchedEvidenceKeys": state.fetched_evidence_keys,
        "domains": state.domains,
        "fetchedAuthoritativeDomains": state.fetched_authoritative_domains,
        "fetchedSourceDomains": state.fetched_source_domains,
        "independentFetchedDomainCount": state.independent_fetched_domain_count,
        "coverage": state.coverage,
        "coverageSources": state.coverage_sources,
        "usableFetchCount": state.usable_fetch_count,
        "betaFetchCount": state.beta_fetch_count,
        "stableFetchCount": state.stable_fetch_count,
        "quality": state.quality,
        "searchUnavailable": state.search_unavailable,
    })
    .to_string()
}

pub fn is_sensitive_person_research(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let person = [
        "up主", "博主", "主播", "作者", "艺人", "明星", "网友", "个人", "本人", "账号", "用户",
        "公司", "组织", "机构", "官方",
    ]
    .iter()
    .any(|k| text.contains(k) || lower.contains(k));
    let dispute = [
        "事件", "争议", "黑料", "违法", "违规", "犯罪", "卖血", "诈骗", "造假", "抄袭", "封禁",
        "塌房", "举报", "指控", "回应", "来龙去脉", "始末",
    ]
    .iter()
    .any(|k| text.contains(k));
    person && dispute
}

static RE_WEB_UNCERTAINTY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:未能核实|无法核实|无法确认|不能确认|未能确认|尚未找到|没有找到|未检索到|没有拿到|只能确认|仅能确认|暂不能确定|证据不足|原始材料缺失|可靠来源不足|来源(?:存在|之间)?冲突|(?:本次|当前|目前)?(?:联网|搜索|检索|查询).{0,20}(?:未找到|没有找到|未检索到|没有拿到|无法确认|无法核实))")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static RE_MEDIA_CAVEAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:非官方|并非官方|非正式官方|第三方(?:整理|汇总|媒体|统计|报道|资讯|来源)|媒体(?:报道|整理|汇总|消息|转述|资讯)|网传|爆料|民间整理|(?:暂未|未能|未|尚未|没有|缺少).{0,14}(?:获取|拿到|查到|找到|抓取|检索|看到|核对).{0,12}官方|以(?:[^，。；！？\n]{0,8})?官方.{0,12}为准|具体以官方|仅供参考|供参考|暂作参考)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static RE_UNSUPPORTED_WEB_CLAIM_NEG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:无法|不能|没法|没有办法|暂时不能|尚未|未能|未找到|没有找到|缺少|不足|不确定|无法确认|不能确认).{0,24}(?:联网|搜索|核查|查证|确认|核实)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static RE_UNSUPPORTED_WEB_CLAIM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:经过|根据|结合|通过).{0,24}(?:联网|网络|搜索|相关信息|相关通报|资料|核查|查证|调查).{0,30}(?:可以明确|可以确认|明确|证实|证明|属实|真实|是真的|是假的|虚假|谣言|不实|发生过|没有发生)|(?:已经|已|刚刚|刚才)(?:联网|搜索|核查|查证|调查).{0,24}(?:到|出|确认|发现|证实|证明)|(?:官方|相关部门|新闻媒体|正规媒体).{0,20}(?:通报|证实|确认|证明).{0,20}(?:属实|真实|发生|不存在|虚假|谣言|不实)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static RE_CLAIM_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:官方|正式|最新|当前|截至|全部|完整|所有|名单|价格|版本|政策|公告|已经|可以确认|明确|确定|属实|真实|存在|支持|不支持|发生|没有)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static RE_UNVERIFIED_SCOPE_DENIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:官方|正式).{0,16}(?:不存在|未发布|没有发布|尚未发布)|(?:不存在|未发布|没有发布|尚未发布).{0,16}(?:官方|正式)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static RE_SENSITIVE_DETAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:违法|违规|犯罪|卖血|诈骗|造假|收取.{0,12}\d+|在20\d{2}年|事件发酵后|成为.{0,12}外号|引发.{0,20}讨论|事实是|可以确认)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

pub fn has_explicit_web_uncertainty(text: &str) -> bool {
    RE_WEB_UNCERTAINTY.is_match(text)
}

pub fn has_media_or_source_caveat(text: &str) -> bool {
    RE_MEDIA_CAVEAT.is_match(text)
}

pub fn has_unsupported_web_research_claim(
    answer: &str,
    instruction: &str,
    state: &WebEvidenceState,
) -> bool {
    let has_web_req = ["联网", "上网", "搜索", "搜一下", "查一下", "查询", "检索", "核查", "查证", "查查", "搜查"]
        .iter()
        .any(|k| instruction.contains(k));
    if !has_web_req || state.search_count > 0 || state.fetch_count > 0 {
        return false;
    }
    if RE_UNSUPPORTED_WEB_CLAIM_NEG.is_match(answer) {
        return false;
    }
    RE_UNSUPPORTED_WEB_CLAIM.is_match(answer)
}

fn scope_family(term: &str) -> String {
    let prefix = term
        .to_ascii_lowercase()
        .split(|c: char| c.is_ascii_digit())
        .next()
        .unwrap_or("")
        .to_string();
    prefix.chars().filter(|c| c.is_ascii_alphabetic()).collect()
}

fn has_research_scope_mismatch(answer: &str, reqs: &WebResearchRequirements) -> bool {
    if !reqs.preserve_scope {
        return false;
    }
    let answer_terms = extract_research_scope_terms(answer);
    let alternate_scope = answer_terms.iter().any(|t| {
        let fam = scope_family(t);
        !fam.is_empty()
            && reqs
                .scope_terms
                .iter()
                .any(|req| scope_family(req) == fam && req != t)
    });
    let definitive = [
        "官方", "正式发布", "已经发布", "尚未发布", "不存在", "升级名单", "适配名单", "完整名单",
        "全部名单", "可以确认", "明确",
    ]
    .iter()
    .any(|k| answer.contains(k));
    alternate_scope && definitive
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebEvidenceGuardOutcome {
    pub failed: bool,
    pub hard_violation: bool,
    pub missing_caveat_only: bool,
    pub insufficient_research_evidence: bool,
    pub low_evidence_overclaim: bool,
    pub unsupported_web_claim: bool,
    pub blocked_research_claim: bool,
    pub terminal_web_access_block: bool,
    pub explicit_terminal_web_block_response: bool,
}

pub fn evaluate_web_evidence_reply_guard(
    final_text: &str,
    instruction: &str,
    state: &WebEvidenceState,
    reqs: &WebResearchRequirements,
    web_research_used: bool,
) -> WebEvidenceGuardOutcome {
    let has_attempt = state.search_count > 0 || state.fetch_count > 0;
    let check_evidence = web_research_used || has_attempt;
    let has_fetched_pages = state.usable_fetch_count >= 1;
    let insufficient =
        check_evidence && has_insufficient_web_evidence_for_requirements(state, reqs);

    let (overclaim_flagged, overclaim_hard, uncertainty, media_caveat) = if !check_evidence
        || (state.sufficient_for_sensitive_claims
            && !has_insufficient_web_evidence_for_requirements(state, reqs))
    {
        (false, false, false, false)
    } else {
        let unc = has_explicit_web_uncertainty(final_text);
        let mc = has_fetched_pages && has_media_or_source_caveat(final_text);
        let sens_person =
            is_sensitive_person_research(instruction) && RE_SENSITIVE_DETAIL.is_match(final_text);
        let is_pub_fact_req = [
            "是否发生", "有没有发生", "真实", "现实中", "从未", "根本没有", "官方报道", "央视",
            "战争", "空战", "军事", "武器", "战果", "冲突", "事故", "灾害", "政治", "公共事件",
            "历史事件", "事实核查", "核查", "真假", "谣言",
        ]
        .iter()
        .any(|k| instruction.contains(k));
        let has_definitive_denial = [
            "不存在", "没有发生", "没发生过", "从未发生", "根本没发生", "完全是虚构", "纯属虚构",
            "现实中不存在", "没有任何真实记录", "从未报道", "没有报道过", "确定是谣言",
            "必然是假的", "事实不存在", "不可能发生",
        ]
        .iter()
        .any(|k| final_text.contains(k));
        let pub_fact_claim = has_attempt && is_pub_fact_req && has_definitive_denial;
        let unavail_claim = state.search_unavailable
            && !["搜索失败", "搜索源", "网络搜索", "联网", "没有搜到", "未找到结果", "查不到"]
                .iter()
                .any(|k| final_text.contains(k));
        let scope_mismatch = has_research_scope_mismatch(final_text, reqs);
        let incomplete_claim = reqs.requires_fetch
            && has_insufficient_web_evidence_for_requirements(state, reqs)
            && !unc
            && !mc
            && RE_CLAIM_WORDS.is_match(final_text);
        let unverified_denial = reqs.preserve_scope
            && has_insufficient_web_evidence_for_requirements(state, reqs)
            && RE_UNVERIFIED_SCOPE_DENIAL.is_match(final_text);
        let only_beta = state.beta_fetch_count > 0 && state.stable_fetch_count == 0;
        let stage_mismatch = reqs.asks_rollout_list
            && only_beta
            && ["正式版", "稳定版", "正式推送", "已开始正式推送", "稳定版推送"]
                .iter()
                .any(|k| final_text.contains(k));

        let hard = !unc
            && (sens_person
                || pub_fact_claim
                || unavail_claim
                || scope_mismatch
                || unverified_denial
                || stage_mismatch
                || (incomplete_claim && !has_fetched_pages));
        let flagged = !unc && (hard || incomplete_claim);
        (flagged, hard, unc, mc)
    };

    let unsupported_web_claim = has_unsupported_web_research_claim(final_text, instruction, state);
    let has_source_caveat = uncertainty || media_caveat;
    let blocked_research_claim =
        insufficient && !has_source_caveat && RE_CLAIM_WORDS.is_match(final_text);
    let terminal_web_access_block = state.terminal_failure;
    let explicit_terminal =
        terminal_web_access_block && has_explicit_terminal_web_block_response(final_text);

    let hard_violation = overclaim_hard
        || unsupported_web_claim
        || (terminal_web_access_block && !explicit_terminal)
        || (blocked_research_claim && (!has_fetched_pages || state.search_unavailable));
    let failed = hard_violation || overclaim_flagged || blocked_research_claim;
    let missing_caveat_only = failed && !hard_violation && has_fetched_pages;

    WebEvidenceGuardOutcome {
        failed,
        hard_violation,
        missing_caveat_only,
        insufficient_research_evidence: insufficient,
        low_evidence_overclaim: overclaim_flagged,
        unsupported_web_claim,
        blocked_research_claim,
        terminal_web_access_block,
        explicit_terminal_web_block_response: explicit_terminal,
    }
}

pub fn has_overconfident_low_evidence_answer(
    answer: &str,
    instruction: &str,
    state: &WebEvidenceState,
) -> bool {
    let reqs = build_web_research_requirements(instruction);
    evaluate_web_evidence_reply_guard(answer, instruction, state, &reqs, true)
        .low_evidence_overclaim
}

pub fn format_web_evidence_ledger_text(
    state: &WebEvidenceState,
    reqs: &WebResearchRequirements,
) -> String {
    let join_set = |s: &BTreeSet<String>| -> String {
        if s.is_empty() {
            "无".to_string()
        } else {
            s.iter().cloned().collect::<Vec<_>>().join("、")
        }
    };
    let domains = join_set(&state.domains);
    let auth_domains = join_set(&state.fetched_authoritative_domains);
    let has_fetched_pages = state.usable_fetch_count >= 1;

    let mut text = format!(
        "【联网证据账本】证据质量={}；可用正文抓取={}；已抓取独立来源={}；独立域名={}（{domains}）；已抓取高可信域名={auth_domains}；名单覆盖={}；低质量/失败页面={}；搜索不可用次数={}。搜索摘要只是线索，不等于原文。必须优先比较多个独立直接来源，严格区分官方原文、媒体转述和搜索摘要；若搜索链路不可用或完全没有抓到可用正文，必须明确说无法核实；不得把失败、熔断或零结果解释为目标不存在、事件未发生、从未报道或纯属虚构，也不得自行补全具体日期、金额、动机、违法性质、因果关系、他人反应和事件后续。",
        state.quality,
        state.usable_fetch_count,
        state.fetched_source_count,
        state.domains.len(),
        state.coverage,
        state.low_quality_count,
        state.search_unavailable_count
    );

    if has_insufficient_web_evidence_for_requirements(state, reqs) {
        if has_fetched_pages && !state.search_unavailable && !state.terminal_failure {
            text.push_str("\n【联网来源透明提示】本轮已成功抓取第三方/媒体网页正文，但暂未获取到官方原页或完整官方公告。请直接整理并清晰呈现已抓取正文中的具体内容（如机型名单、时间、参数等），同时在回答中明确注明这些内容来自媒体/第三方整理、暂未核对官方原页、最终以官方正式公告为准；切勿把媒体整理包装成官方原文，也不要因为缺少官方原页就拒绝提供已查到的有用信息。");
        } else {
            text.push_str("\n【联网研究硬门控】本任务仍缺少用户指定范围、时效性、官方核验或完整结果所需的可用正文。最终只能如实说明证据不足，不能擅自替换目标、断言目标不存在或把部分结果包装成完整结果。");
        }
    }
    text
}

pub fn build_web_evidence_correction_hint(guard: &WebEvidenceGuardOutcome) -> String {
    let mut hints = Vec::new();
    if guard.missing_caveat_only {
        hints.push("请保留你基于已抓取网页正文整理出的具体内容，只需在回答中明确注明“以上信息整理自媒体/第三方网页报道，暂未获取到官方原页，具体请以官方正式公告为准”，不要删掉已查到的具体名单或细节。");
    } else if guard.low_evidence_overclaim
        || guard.blocked_research_claim
        || guard.unsupported_web_claim
    {
        hints.push("本轮联网证据不足或尚未完成核实：请如实说明目前无法核实或缺少完整官方原文，不得擅自替换版本范围、断言不存在/未发生/从未报道，也不得补全未核实的日期、金额、名单、违法违规、动机、因果、他人反应或后续影响。");
    }
    if guard.terminal_web_access_block && !guard.explicit_terminal_web_block_response {
        hints.push("网页工具已因 SSRF 安全策略阻止访问本机或内网地址。请明确说明无法访问该地址，不得声称已经读取、核实或总结了该网页；如果同一轮存在其他公网来源，只能分别说明哪些来源成功、哪些来源被阻止。");
    }
    hints.join("\n")
}

pub fn build_web_evidence_fallback_reply(
    guard: &WebEvidenceGuardOutcome,
    state: &WebEvidenceState,
) -> String {
    if guard.terminal_web_access_block && state.usable_fetch_count == 0 {
        return "安全策略已阻止访问本机或内网地址，我无法读取该网页，也不能确认里面的内容。".into();
    }
    if state.search_unavailable {
        return "当前联网搜索源暂时不可用，我没拿到可核实的网页证据，所以现在不能下结论。你可以稍后再试，或直接把相关链接发给我读取。".into();
    }
    "我刚才联网查了一圈，但还没拿到足够可靠的官方或完整原文来确认这件事，所以先不下定论。你可以补充更具体的关键词，或直接把相关链接发给我核对。".into()
}

pub fn apply_web_evidence_fallback(
    final_text: &str,
    guard: &WebEvidenceGuardOutcome,
    state: &WebEvidenceState,
) -> String {
    let trimmed = final_text.trim();
    if guard.missing_caveat_only && !trimmed.is_empty() {
        return format!(
            "{trimmed}\n\n（注：以上内容整理自本次联网抓取的第三方/媒体网页，暂未获取到官方原页，具体请以官方正式公告为准。）"
        );
    }
    build_web_evidence_fallback_reply(guard, state)
}
