use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value};
use url::Url;

static SECRET_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:api[ _-]?key|key|access[ _-]?token|refresh[ _-]?token|id[ _-]?token|token|authorization|auth|bearer|password|passwd|client[_-]?secret|secret|cookie|set-cookie|rkey|signature|sig)$",
    )
    .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static COOKIE_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(["']?(?:cookie|set-cookie)["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^,\r\n]+)"#,
    )
    .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static SECRET_ASSIGNMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(["']?(?:api[ _-]?key|key|access[ _-]?token|refresh[ _-]?token|id[ _-]?token|token|authorization|auth|bearer|password|passwd|client[_-]?secret|secret|cookie|set-cookie|rkey|signature|sig)["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|(?:Bearer|Basic)\s+[^\s,;&}]+|[^"'\s,;&}\]]+)"#,
    )
    .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static TOKEN_COUNT_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^token\s*:\s*$").unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static TOKEN_COUNT_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:入|出)\s*\d*|\d+(?:(?:→|->|/)\d+)?)$")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static URL_SECRET_QUERY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)([?&](?:api[ _-]?key|key|access[ _-]?token|refresh[ _-]?token|id[ _-]?token|token|authorization|password|passwd|secret|cookie|rkey|signature|sig)=)[^&#\s]+",
    )
    .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static SK_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bsk-[a-z0-9_-]{16,}\b")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static AIZA_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bAIza[a-z0-9_-]{20,}\b")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static URL_CREDENTIALS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(https?://)[^/@\s:]+:[^/@\s]+@")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static ANSI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1B\[[0-?]*[ -/]*[@-~]")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static DATA_BASE64_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)data:([a-z0-9.+-]+/[a-z0-9.+-]+)?;base64,([a-z0-9+/=_-]+)")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static BASE64_URI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)base64://([a-z0-9+/_=-]+)")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static RAW_BASE64_RUN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[a-z0-9+/_-]{512,}={0,2}")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static BARE_BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(Bearer\s+)[A-Za-z0-9._~+/=-]{8,}")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static WHITESPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").unwrap_or_else(|e| unreachable!("valid static regex: {e}")));

fn estimate_base64_bytes(payload: &str) -> usize {
    let len = payload.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    let pad = if payload.ends_with("==") {
        2
    } else if payload.ends_with('=') {
        1
    } else {
        0
    };
    (len * 3 / 4).saturating_sub(pad)
}

fn replace_base64_payload(input: &str) -> String {
    let step1 = DATA_BASE64_RE.replace_all(input, |caps: &Captures<'_>| {
        let media = caps.get(1).map(|m| m.as_str()).unwrap_or("binary");
        let payload = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        format!("[{media} base64 omitted: {} bytes]", estimate_base64_bytes(payload))
    });
    let step2 = BASE64_URI_RE.replace_all(&step1, |caps: &Captures<'_>| {
        let payload = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        format!("[base64 payload omitted: {} bytes]", estimate_base64_bytes(payload))
    });
    RAW_BASE64_RUN_RE
        .replace_all(&step2, |caps: &Captures<'_>| {
            let token = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            format!("[base64 payload omitted: {} bytes]", estimate_base64_bytes(token))
        })
        .into_owned()
}

/// Sanitize arbitrary log text: strip base64 blobs, redact secrets/cookies/URL credentials,
/// preserve benign Chinese/numeric token counters (`Token: 入1581`, `token: 100->50`), and strip ANSI.
pub fn sanitize_log_text(input: &str) -> String {
    let s = replace_base64_payload(input);
    let s = COOKIE_HEADER_RE.replace_all(&s, "${1}[REDACTED]");
    let s = SECRET_ASSIGNMENT_RE.replace_all(&s, |caps: &Captures<'_>| {
        let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let val = &full[prefix.len()..];
        if TOKEN_COUNT_PREFIX_RE.is_match(prefix) && TOKEN_COUNT_VALUE_RE.is_match(val) {
            return full.to_string();
        }
        format!("{prefix}[REDACTED]")
    });
    let s = URL_SECRET_QUERY_RE.replace_all(&s, "${1}[REDACTED]");
    let s = BARE_BEARER_RE.replace_all(&s, "${1}[REDACTED]");
    let s = SK_KEY_RE.replace_all(&s, "[REDACTED_API_KEY]");
    let s = AIZA_KEY_RE.replace_all(&s, "[REDACTED_API_KEY]");
    let s = URL_CREDENTIALS_RE.replace_all(&s, "${1}[REDACTED]@");
    ANSI_RE.replace_all(&s, "").into_owned()
}

/// Keep only scheme + host[:port] + pathname (<= 300 chars) to avoid logging query secrets or credentials.
pub fn format_log_url(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw.trim())
        && matches!(parsed.scheme(), "http" | "https")
    {
        let origin = parsed.origin().ascii_serialization();
        let combined = format!("{origin}{}", parsed.path());
        return combined.chars().take(300).collect();
    }
    "[无效 URL]".to_string()
}

/// Single-line sanitized preview; when `max_chars` is `None` or `Some(0)`, returns full text without truncation.
pub fn format_log_preview(value: &str, max_chars: Option<usize>) -> String {
    let sanitized = sanitize_log_text(value);
    let collapsed = WHITESPACE_RE.replace_all(&sanitized, " ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return "[无文本输入]".to_string();
    }
    let Some(limit) = max_chars.filter(|&n| n > 0) else {
        return trimmed.to_string();
    };
    let count = trimmed.chars().count();
    if count <= limit {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(limit).collect();
        format!("{prefix}…[原文共 {count} 字]")
    }
}

pub fn is_secret_key(key: &str) -> bool {
    SECRET_KEY_RE.is_match(key)
}

/// Recursively sanitize structured JSON values, redacting values under sensitive key names.
pub fn sanitize_json_value(value: &Value) -> Value {
    sanitize_json_inner(value, "")
}

fn sanitize_json_inner(value: &Value, key: &str) -> Value {
    if !key.is_empty() && is_secret_key(key) {
        return Value::String("[REDACTED]".to_string());
    }
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(s) => Value::String(sanitize_log_text(s)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| sanitize_json_inner(v, "")).collect())
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), sanitize_json_inner(v, k));
            }
            Value::Object(out)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_secrets_and_preserves_token_counts_and_qq_ids() {
        let raw = "Authorization: Bearer abcdef123456 api_key=sk-1234567890abcdef1234 \
                   Token: 入1581 出1068 消耗Token: 2345 token: 100->50 token: 100→50 QQ: 123456789 \
                   https://user:pass@example.com/p?rkey=secret123&ok=1 Cookie: sid=xyz,foo=bar";
        let clean = sanitize_log_text(raw);
        assert!(!clean.contains("abcdef123456"));
        assert!(!clean.contains("sk-1234567890abcdef1234"));
        assert!(!clean.contains("user:pass"));
        assert!(!clean.contains("secret123"));
        assert!(!clean.contains("sid=xyz"));
        assert!(clean.contains("Token: 入1581 出1068"));
        assert!(clean.contains("消耗Token: 2345"));
        assert!(clean.contains("token: 100->50"));
        assert!(clean.contains("token: 100→50"));
        assert!(clean.contains("QQ: 123456789"));
        assert!(clean.contains("https://[REDACTED]@example.com/p?rkey=[REDACTED]&ok=1"));

        // Exact plugin_logger_eval.js edge cases: quoted JSON token redacted, token_str preserved, Token: sk-* redacted
        assert_eq!(
            sanitize_log_text(r#"{"token":123456,"token_str":"123456"}"#),
            r#"{"token":[REDACTED],"token_str":"123456"}"#
        );
        assert_eq!(
            sanitize_log_text("Token: sk-abcdefghijklmnop1234"),
            "Token: [REDACTED]"
        );
    }

    #[test]
    fn redacts_base64_and_aiza_keys() {
        let blob = "A".repeat(600);
        let raw = format!(
            "img=data:image/png;base64,AAAA uri=base64://BBBB raw={blob} key=AIzaSyA12345678901234567890"
        );
        let clean = sanitize_log_text(&raw);
        assert!(clean.contains("[image/png base64 omitted: 3 bytes]"));
        assert!(clean.contains("[base64 payload omitted: 3 bytes]"));
        assert!(clean.contains("[base64 payload omitted: 450 bytes]"));
        assert!(!clean.contains("AIzaSy"));
    }

    #[test]
    fn formats_log_url_and_preview() {
        assert_eq!(
            format_log_url("https://user:pass@example.com:8443/a/b?token=123#frag"),
            "https://example.com:8443/a/b"
        );
        assert_eq!(format_log_url("javascript:alert(1)"), "[无效 URL]");
        assert_eq!(format_log_preview("  hello \n world  ", None), "hello world");
        assert_eq!(format_log_preview("你好世界测试", Some(4)), "你好世界…[原文共 6 字]");
        assert_eq!(format_log_preview("   ", Some(10)), "[无文本输入]");
    }

    #[test]
    fn sanitizes_structured_json() {
        let input = json!({
            "api_key": "secret-val",
            "nested": { "cookie": "a=b", "msg": "Bearer secret_token_xyz" }
        });
        let clean = sanitize_json_value(&input);
        assert_eq!(clean["api_key"], "[REDACTED]");
        assert_eq!(clean["nested"]["cookie"], "[REDACTED]");
        assert!(!clean["nested"]["msg"].as_str().unwrap().contains("secret_token_xyz"));
    }
}
