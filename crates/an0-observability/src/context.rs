use std::future::Future;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::LazyLock;

use regex::{Captures, Regex};

static UUID_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^([0-9a-f]{8})-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static DIGITS_5_12_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{5,12}$").unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static REQ_STAGE_BRACKET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[request=([^\s\]/]+)/([a-zA-Z0-9_.:-]+)\]")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static REQ_BRACKET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s*\[request=([^\s\]]+)\]")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static REQ_STAGE_BARE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\brequest=([^\s,/]+)/([a-zA-Z0-9_.:-]+)")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static REQ_COMMA_BEFORE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r",\s*request=([^\s,]+)").unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static REQ_COMMA_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\brequest=([^\s,]+),\s*")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static REQ_SPACE_BEFORE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s+request=([^\s,]+)").unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

tokio::task_local! {
    static LOG_CONTEXT: Option<LogContext>;
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LogContext {
    pub source: String,
    pub ip: String,
    pub request_id: String,
}

impl LogContext {
    pub fn new(
        source: impl AsRef<str>,
        ip: impl AsRef<str>,
        request_id: impl AsRef<str>,
    ) -> Option<Self> {
        let source: String = source
            .as_ref()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
            .take(32)
            .collect();
        let raw_ip = ip.as_ref().trim();
        let ip = if !raw_ip.is_empty() && IpAddr::from_str(raw_ip).is_ok() {
            raw_ip.to_string()
        } else {
            String::new()
        };
        let request_id: String = request_id
            .as_ref()
            .chars()
            .filter(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')
            })
            .take(120)
            .collect();
        if source.is_empty() && ip.is_empty() && request_id.is_empty() {
            None
        } else {
            Some(Self { source, ip, request_id })
        }
    }
}

pub async fn run_with_log_context<F>(ctx: Option<LogContext>, fut: F) -> F::Output
where
    F: Future,
{
    LOG_CONTEXT.scope(ctx, fut).await
}

pub fn current_log_context() -> Option<LogContext> {
    LOG_CONTEXT.try_with(Clone::clone).ok().flatten()
}

pub fn format_short_id(value: &str, max_len: usize) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return "unknown".to_string();
    }
    if DIGITS_5_12_RE.is_match(raw) {
        return raw.to_string();
    }
    if let Some(caps) = UUID_PREFIX_RE.captures(raw) {
        return caps[1].to_ascii_lowercase();
    }
    let limit = max_len.max(4);
    if raw.chars().count() > limit.max(12) {
        raw.chars().take(limit).collect()
    } else {
        raw.to_string()
    }
}

pub fn format_short_request_id(request_id: &str) -> String {
    let raw = request_id.trim();
    if raw.is_empty() {
        return String::new();
    }
    let body = raw
        .strip_prefix("mobile-")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(raw);
    if let Some(caps) = UUID_PREFIX_RE.captures(body) {
        return format!("#{}", caps[1].to_ascii_lowercase());
    }
    let truncated: String = body.chars().take(24).collect();
    format!("#{truncated}")
}

pub fn format_log_context(ctx: Option<&LogContext>) -> String {
    let Some(ctx) = ctx else {
        return String::new();
    };
    let mut fields = Vec::with_capacity(3);
    if !ctx.source.is_empty() {
        let label = match ctx.source.as_str() {
            "mobile_client" => "mobile",
            "qq_official_bot" => "qq-bot",
            "qq" => "qq",
            "scheduler" => "scheduler",
            other => other,
        };
        fields.push(label.to_string());
    }
    if !ctx.ip.is_empty() {
        fields.push(ctx.ip.clone());
    }
    if !ctx.request_id.is_empty() {
        fields.push(format_short_request_id(&ctx.request_id));
    }
    if fields.is_empty() {
        String::new()
    } else {
        format!("[{}] ", fields.join(" "))
    }
}

fn normalize_trace_id(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'))
        .collect()
}

fn is_same_trace_request_id(candidate: &str, context_request_id: &str) -> bool {
    if candidate.is_empty() || context_request_id.is_empty() {
        return false;
    }
    if candidate == context_request_id {
        return true;
    }
    let a = normalize_trace_id(candidate);
    let b = normalize_trace_id(context_request_id);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    a.len().min(b.len()) >= 24 && (b.starts_with(&a) || a.starts_with(&b))
}

pub fn deduplicate_context_trace(text: &str, ctx: Option<&LogContext>) -> String {
    let Some(ctx) = ctx.filter(|c| !c.request_id.is_empty()) else {
        return text.to_string();
    };
    let ctx_id = ctx.request_id.as_str();
    let s = REQ_STAGE_BRACKET_RE.replace_all(text, |caps: &Captures<'_>| {
        if is_same_trace_request_id(&caps[1], ctx_id) {
            format!("[{}]", &caps[2])
        } else {
            caps[0].to_string()
        }
    });
    let s = REQ_BRACKET_RE.replace_all(&s, |caps: &Captures<'_>| {
        if is_same_trace_request_id(&caps[1], ctx_id) {
            String::new()
        } else {
            caps[0].to_string()
        }
    });
    let s = REQ_STAGE_BARE_RE.replace_all(&s, |caps: &Captures<'_>| {
        if is_same_trace_request_id(&caps[1], ctx_id) {
            format!("stage={}", &caps[2])
        } else {
            caps[0].to_string()
        }
    });
    let s = REQ_COMMA_BEFORE_RE.replace_all(&s, |caps: &Captures<'_>| {
        if is_same_trace_request_id(&caps[1], ctx_id) {
            String::new()
        } else {
            caps[0].to_string()
        }
    });
    let s = REQ_COMMA_AFTER_RE.replace_all(&s, |caps: &Captures<'_>| {
        if is_same_trace_request_id(&caps[1], ctx_id) {
            String::new()
        } else {
            caps[0].to_string()
        }
    });
    REQ_SPACE_BEFORE_RE
        .replace_all(&s, |caps: &Captures<'_>| {
            if is_same_trace_request_id(&caps[1], ctx_id) {
                String::new()
            } else {
                caps[0].to_string()
            }
        })
        .into_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn rejects_injected_ip_and_formats_uuid_request_id() {
        let ctx = LogContext::new(
            "mobile_client",
            "1.2.3.4\nspoof",
            "mobile-550e8400-e29b-41d4-a716-446655440000",
        )
        .unwrap();
        assert_eq!(ctx.ip, "");
        assert_eq!(format_log_context(Some(&ctx)), "[mobile #550e8400] ");

        let valid = LogContext::new("qq_official_bot", "192.168.1.10", "req-42").unwrap();
        assert_eq!(format_log_context(Some(&valid)), "[qq-bot 192.168.1.10 #req-42] ");
    }

    #[tokio::test]
    async fn task_local_context_isolates_concurrent_tasks() {
        let c1 = LogContext::new("mobile_client", "10.0.0.1", "req-1");
        let c2 = LogContext::new("scheduler", "", "daily-2026-12-31");
        let (r1, r2) = tokio::join!(
            run_with_log_context(c1, async {
                tokio::task::yield_now().await;
                format_log_context(current_log_context().as_ref())
            }),
            run_with_log_context(c2, async {
                tokio::task::yield_now().await;
                format_log_context(current_log_context().as_ref())
            })
        );
        assert_eq!(r1, "[mobile 10.0.0.1 #req-1] ");
        assert_eq!(r2, "[scheduler #daily-2026-12-31] ");
        assert!(current_log_context().is_none());
    }
}
