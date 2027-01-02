use std::collections::HashSet;
use std::sync::LazyLock;

use an0_protocol::{ChannelCapabilities, PlatformSource};
use regex::Regex;
use url::Url;

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

pub const CHANNEL_NO_URL_PROMPT: &str = "当前聊天平台禁止在消息中发送网址链接；引用网页来源时只写网站/媒体名称和文章标题，绝对不要输出 http://、https:// 或任何裸域名链接。";
pub const QQ_OFFICIAL_NO_URL_PROMPT: &str = CHANNEL_NO_URL_PROMPT;

static NUMERIC_ID_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^\d{5,20}$"));
static RAW_OPENID_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^[a-f\d]{32}$"));
static PREFIXED_OPENID_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(\d{5,20})([:_\u{F03A}-])([a-f\d]{32})$"));
static QG_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^qg_[a-z\d_:\u{F03A}-]{1,120}$"));

static ATTACHMENT_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)<attachmentType\s*=\s*(?:"[^"]*"|'[^']*'|[^\s,>]+)(?:(?:\s*,\s*|\s+)[a-zA-Z0-9_-]+\s*=\s*(?:"[^"]*"|'[^']*'|[^\s,>]+))*\s*/?>"#)
});
static MD_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\[([^\]]+)\]\(\s*(https?://[^)\s]+)\s*\)"));
static BARE_DOMAIN_LABEL_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^[a-z0-9-]+(?:\.[a-z0-9-]+)+(?:/.*)?$"));
static PAREN_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)[（(]\s*(?:https?|wss?)://[^\s<>()（）\[\]"'，。；！？、]+\s*[）)]"#));
static EXPLICIT_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)(?:https?|wss?)://[^\s<>()（）\[\]"'，。；！？、]+"#));
static PROTO_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(?:https?|wss?)://"));
static BARE_WEB_DOMAIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:www\.)?[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)*\.(?:com|cn|org|net|gov|edu|io|ai|dev|app|run|top|xyz|tv|me|co|info|biz|cc|hk|tw|jp|uk|de|fr|ru|gg|vip|club|site|online|tech|store|shop|wiki|news)(?:\.(?:cn|hk|tw|uk|jp))?")
});
static EMPTY_PARENS_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[（(]\s*[）)]"));
static TRAILING_SPACES_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[ \t]+\n"));
static MULTI_NEWLINES_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\n{3,}"));

pub fn normalize_platform_id(value: &str) -> String {
    value.trim().to_string()
}

pub fn is_supported_platform_id(value: &str) -> bool {
    let id = value.trim();
    NUMERIC_ID_RE.is_match(id)
        || RAW_OPENID_RE.is_match(id)
        || PREFIXED_OPENID_RE.is_match(id)
        || QG_ID_RE.is_match(id)
}

/// Returns true when `value` looks like a QQ Official Bot 32-hex OpenID (raw or `<bot_id>:<32-hex>`).
pub fn is_official_open_id_like(value: &str) -> bool {
    let id = value.trim();
    RAW_OPENID_RE.is_match(id) || PREFIXED_OPENID_RE.is_match(id)
}

/// Normalizes raw 32-hex OpenIDs and `<bot_id><sep><32-hex>` prefixed OpenIDs to uppercase hex.
pub fn normalize_platform_id_for_storage(value: &str) -> String {
    let id = value.trim();
    if id.is_empty() {
        return String::new();
    }
    if RAW_OPENID_RE.is_match(id) {
        return id.to_ascii_uppercase();
    }
    if let Some(caps) = PREFIXED_OPENID_RE.captures(id) {
        let prefix = caps.get(1).map_or("", |m| m.as_str());
        let sep = caps.get(2).map_or(":", |m| m.as_str());
        let openid = caps.get(3).map_or("", |m| m.as_str()).to_ascii_uppercase();
        return format!("{prefix}{sep}{openid}");
    }
    id.to_string()
}

/// Redline #15: Strips a prefixed OpenID ONLY when the prefix strictly belongs to THIS bot's own `bot_id` / `app_id`.
/// `botA:OPENID` NEVER strips when evaluated under `botB`, completely preventing cross-bot ACL or identity collision!
pub fn strip_official_bot_self_prefix(
    value: &str,
    platform: PlatformSource,
    known_self_ids: &[&str],
) -> Option<String> {
    if platform != PlatformSource::QqOfficialBot {
        return None;
    }
    let normalized = normalize_platform_id_for_storage(value);
    if normalized.is_empty() {
        return None;
    }
    if RAW_OPENID_RE.is_match(&normalized) {
        return Some(normalized);
    }
    let caps = PREFIXED_OPENID_RE.captures(&normalized)?;
    let prefix = caps.get(1)?.as_str();
    let openid = caps.get(3)?.as_str().to_ascii_uppercase();
    let matches_self = known_self_ids
        .iter()
        .map(|s| s.trim())
        .any(|id| !id.is_empty() && id == prefix);
    if matches_self { Some(openid) } else { None }
}

/// Builds the set of matchable platform ID keys under a specific bot context.
/// Under QQ Official Bot:
/// - `botA:OPENID` evaluated under `botA` yields `{ "botA:OPENID", "OPENID" }`.
/// - `botA:OPENID` evaluated under `botB` yields ONLY `{ "botA:OPENID" }` (NEVER `"OPENID"`!).
pub fn build_platform_id_match_keys(
    value: &str,
    platform: PlatformSource,
    known_self_ids: &[&str],
) -> HashSet<String> {
    let mut keys = HashSet::new();
    let normalized = normalize_platform_id_for_storage(value);
    if normalized.is_empty() {
        return keys;
    }
    keys.insert(normalized.clone());
    if let Some(bare) = strip_official_bot_self_prefix(&normalized, platform, known_self_ids) {
        keys.insert(bare);
    }
    keys
}

pub fn matches_platform_id_list(
    list: &[String],
    value: &str,
    platform: PlatformSource,
    known_self_ids: &[&str],
) -> bool {
    if list.is_empty() {
        return false;
    }
    let target_keys = build_platform_id_match_keys(value, platform, known_self_ids);
    if target_keys.is_empty() {
        return false;
    }
    list.iter().any(|entry| {
        let entry_keys = build_platform_id_match_keys(entry, platform, known_self_ids);
        entry_keys.iter().any(|k| target_keys.contains(k))
    })
}

pub fn remove_platform_id_entries(
    list: &[String],
    value: &str,
    platform: PlatformSource,
    known_self_ids: &[&str],
) -> (Vec<String>, Vec<String>) {
    let target_keys = build_platform_id_match_keys(value, platform, known_self_ids);
    if target_keys.is_empty() {
        return (list.to_vec(), Vec::new());
    }
    let mut next = Vec::with_capacity(list.len());
    let mut removed = Vec::new();
    for item in list {
        let entry_keys = build_platform_id_match_keys(item, platform, known_self_ids);
        if entry_keys.iter().any(|k| target_keys.contains(k)) {
            removed.push(normalize_platform_id(item));
        } else {
            next.push(item.clone());
        }
    }
    (next, removed)
}

pub fn format_official_id_for_storage(raw_id: &str, bot_id: &str, platform: PlatformSource) -> String {
    let norm = normalize_platform_id_for_storage(raw_id);
    if norm.is_empty() {
        return norm;
    }
    if platform == PlatformSource::QqOfficialBot
        && RAW_OPENID_RE.is_match(&norm)
        && !bot_id.trim().is_empty()
    {
        return format!("{}:{}", bot_id.trim(), norm);
    }
    norm
}

pub fn normalize_reply_quote(capabilities: ChannelCapabilities, is_group: bool, quote: bool) -> bool {
    if is_group && !capabilities.contains(ChannelCapabilities::QUOTE_IN_GROUP) {
        false
    } else {
        quote
    }
}

pub fn strip_qq_official_attachment_tags(text: &str) -> String {
    if text.is_empty() || !text.to_ascii_lowercase().contains("<attachmenttype") {
        return text.to_string();
    }
    let s = ATTACHMENT_TAG_RE.replace_all(text, "");
    let s = TRAILING_SPACES_RE.replace_all(&s, "\n");
    let s = MULTI_NEWLINES_RE.replace_all(&s, "\n\n");
    s.trim().to_string()
}

fn defang_domain(domain: &str) -> String {
    domain.replace('.', "·")
}

fn defang_url(raw_url: &str) -> String {
    let cleaned = raw_url.trim();
    if cleaned.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = Url::parse(cleaned)
        && let Some(host) = parsed.host_str()
        && !host.is_empty()
    {
        return defang_domain(host);
    }
    defang_domain(&PROTO_PREFIX_RE.replace(cleaned, ""))
}

fn is_bare_domain_left_boundary(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(c) => !(c == '@' || c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '.' | '-')),
    }
}

fn is_bare_domain_right_boundary(next: Option<char>) -> bool {
    match next {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '/' | '?'
                        | '#'
                        | '，'
                        | '。'
                        | '；'
                        | '！'
                        | '？'
                        | '、'
                        | ','
                        | ';'
                        | ':'
                        | '!'
                        | ')'
                        | '）'
                        | ']'
                        | '】'
                        | '"'
                        | '\''
                        | '`'
                        | '>'
                )
        }
    }
}

fn defang_bare_web_domains(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last = 0usize;
    for m in BARE_WEB_DOMAIN_RE.find_iter(input) {
        let prev = input[..m.start()].chars().next_back();
        let next = input[m.end()..].chars().next();
        if is_bare_domain_left_boundary(prev) && is_bare_domain_right_boundary(next) {
            out.push_str(&input[last..m.start()]);
            out.push_str(&defang_domain(m.as_str()));
            last = m.end();
        }
    }
    out.push_str(&input[last..]);
    out
}

/// 5-step QQ Official Bot URL sanitizer (`NO_URLS_IN_TEXT`).
/// Preserves `Node.js`, `app.js`, software versions (`24.22.1`), and emails (`user@example.com`).
pub fn sanitize_qq_official_urls(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }

    // Step 1: Markdown links `[label](https://...)` -> keep label unless label itself looks like a URL/domain
    let step1 = MD_LINK_RE.replace_all(text, |caps: &regex::Captures<'_>| {
        let label = caps.get(1).map_or("", |m| m.as_str()).trim();
        let url = caps.get(2).map_or("", |m| m.as_str());
        if label.is_empty()
            || label.to_ascii_lowercase().starts_with("http://")
            || label.to_ascii_lowercase().starts_with("https://")
            || BARE_DOMAIN_LABEL_RE.is_match(label)
        {
            defang_url(url)
        } else {
            label.to_string()
        }
    });

    // Step 2: Parentheses wrapping ONLY an explicit URL -> remove the entire parenthesized block
    let step2 = PAREN_URL_RE.replace_all(&step1, "");

    // Step 3: Remaining explicit http(s):// or ws(s):// URLs -> defang host while keeping trailing punctuation
    let step3 = EXPLICIT_URL_RE.replace_all(&step2, |caps: &regex::Captures<'_>| {
        let raw = caps.get(0).map_or("", |m| m.as_str());
        let trimmed_end = raw.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        let trail = &raw[trimmed_end.len()..];
        format!("{}{trail}", defang_url(trimmed_end))
    });

    // Step 4: Bare web TLD domains (never mangling Node.js / 24.22.1 / user@example.com)
    let step4 = defang_bare_web_domains(&step3);

    // Step 5: Clean empty parentheses & excess whitespace
    let step5 = EMPTY_PARENS_RE.replace_all(&step4, "");
    let step5 = TRAILING_SPACES_RE.replace_all(&step5, "\n");
    let step5 = MULTI_NEWLINES_RE.replace_all(&step5, "\n\n");
    step5.trim().to_string()
}
