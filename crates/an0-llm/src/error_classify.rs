use std::sync::LazyLock;

use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorScope {
    Model,
    Provider,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedError {
    pub retryable: bool,
    pub is_timeout: bool,
    pub quota_exhausted: bool,
    pub is_context_overflow: bool,
    pub scope: ErrorScope,
    pub status: Option<u16>,
}

static CONTEXT_OVERFLOW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)context_length_exceeded|maximum\s+context\s+length|context\s+window\s+(?:exceeded|limit)|too\s+many\s+tokens|prompt\s+is\s+too\s+long|exceeds?\s+the\s+maximum\s+(?:number\s+of\s+)?tokens|input\s+is\s+too\s+long|token\s+limit\s+exceeded|上下文(?:长度|窗口)?超限|超出最大(?:上下文|令牌|token)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

/// Detect whether an upstream provider error text indicates context length / token window overflow.
pub fn is_context_length_exceeded_message(message: &str) -> bool {
    CONTEXT_OVERFLOW_RE.is_match(message)
}

static HTTP_STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:http(?:\s*状态码)?|status(?:\s*code)?)[：:\s]*(\d{3})")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static BILLING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)insufficient balance|invalid api key|unauthorized|forbidden|quota|余额不足|认证失败|未授权")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static MODEL_UNAVAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)model[_ -]?not[_ -]?found|no available channel|无可用渠道|模型不存在|模型不可用|unknown model|unsupported model|model does not exist")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)content policy|safety|安全策略|参数错误|invalid request|bad request|tools?\s+(?:are|is)\s+not\s+supported|does\s+not\s+support\s+(?:tools|function[_ ]calling)|unsupported.*(?:tools|tool_choice|function)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static MODEL_CAPACITY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)no capacity available(?:\s+for\s+model)?|model[_ -]?overloaded|overloaded_error|\b(?:the\s+|this\s+|that\s+)?model\b.{0,40}\b(?:is\s+)?(?:currently\s+)?(?:overloaded|busy|saturated|temporarily unavailable|experiencing high demand|under high load)\b|\b(?:the\s+)?engine\s+is\s+currently\s+overloaded\b|(?:当前模型|该模型|此模型).{0,24}(?:负载过高|过载|拥堵|繁忙|容量不足|暂时不可用|限流)|没有容量|无可用容量|容量已满|重置额度|额度已用完|额度耗尽|配额已用完|配额耗尽|上游负载已饱和",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static MODEL_QUOTA_EXHAUSTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)没有容量|重置额度|额度已用完|额度耗尽|配额已用完|配额耗尽|daily\s+(?:limit|quota)\s+(?:reached|exceeded)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static FOR_MODEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bfor\s+model\s+[a-z0-9._:/-]+")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static EMPTY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)empty response|empty message|空消息|空响应")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static TIMEOUT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)etimedout|timeout|timed out|请求超时|连接超时|响应超时|超时")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static TRANSIENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)aggregateerror|fetch failed|econn|enetunreach|enetdown|ehostunreach|eai_again|enotfound|socket|连接|网络|代理|网关")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

/// Exact 7-tier error classifier matching `AiClient.js:_classifyRequestError` & `resilience_eval.js`,
/// extended with Chinese single-model capacity/daily-quota recognition.
pub fn classify_request_error(message: &str, explicit_status: Option<u16>) -> ClassifiedError {
    let status = explicit_status.or_else(|| {
        HTTP_STATUS_RE
            .captures(message)
            .and_then(|c| c[1].parse::<u16>().ok())
    });

    // 0. Context window / token length overflow -> caller must prune/compact (do NOT cool down model!)
    if is_context_length_exceeded_message(message) {
        return ClassifiedError {
            retryable: false,
            is_timeout: false,
            quota_exhausted: false,
            is_context_overflow: true,
            scope: ErrorScope::Model,
            status,
        };
    }

    // 1. Billing / Auth -> Provider
    if matches!(status, Some(401..=403)) || BILLING_RE.is_match(message) {
        return ClassifiedError { retryable: false, is_timeout: false, quota_exhausted: false, is_context_overflow: false, scope: ErrorScope::Provider, status };
    }
    // 2. Model Unavailable -> Model
    if status == Some(404) || MODEL_UNAVAIL_RE.is_match(message) {
        return ClassifiedError { retryable: false, is_timeout: false, quota_exhausted: false, is_context_overflow: false, scope: ErrorScope::Model, status };
    }
    // 3. Content / Parameter -> Model
    if status == Some(400) || PARAM_RE.is_match(message) {
        return ClassifiedError { retryable: false, is_timeout: false, quota_exhausted: false, is_context_overflow: false, scope: ErrorScope::Model, status };
    }
    // 4. Single-Model Capacity / Overload / Daily Quota -> Model (stays on aggregator's next model!)
    if MODEL_CAPACITY_RE.is_match(message)
        || (matches!(status, Some(429 | 500 | 503 | 529)) && FOR_MODEL_RE.is_match(message))
    {
        return ClassifiedError {
            retryable: true,
            is_timeout: false,
            quota_exhausted: MODEL_QUOTA_EXHAUSTED_RE.is_match(message),
            is_context_overflow: false,
            scope: ErrorScope::Model,
            status,
        };
    }
    // 5. Empty Response -> Provider
    if EMPTY_RE.is_match(message) {
        return ClassifiedError { retryable: true, is_timeout: false, quota_exhausted: false, is_context_overflow: false, scope: ErrorScope::Provider, status };
    }
    // 6. Timeout -> Provider
    if matches!(status, Some(408 | 504)) || TIMEOUT_RE.is_match(message) {
        return ClassifiedError { retryable: true, is_timeout: true, quota_exhausted: false, is_context_overflow: false, scope: ErrorScope::Provider, status };
    }
    // 7. Transient / Default
    let is_transient = matches!(status, Some(409 | 425 | 429))
        || status.is_some_and(|s| s >= 500)
        || TRANSIENT_RE.is_match(message);
    ClassifiedError {
        retryable: true,
        is_timeout: false,
        quota_exhausted: false,
        is_context_overflow: false,
        scope: if is_transient { ErrorScope::Provider } else { ErrorScope::Model },
        status,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_model_scope_vs_provider_scope_failover() {
        assert_eq!(classify_request_error("HTTP 404 model not found", Some(404)).scope, ErrorScope::Model);
        assert_eq!(classify_request_error("HTTP 503 No capacity available for model gemini-2.5", Some(503)).scope, ErrorScope::Model);
        assert_eq!(classify_request_error("HTTP 529 overloaded_error", Some(529)).scope, ErrorScope::Model);
        assert_eq!(classify_request_error("HTTP 429 Rate limit exceeded for model gpt-5", Some(429)).scope, ErrorScope::Model);

        let zh_quota = classify_request_error(
            r#"HTTP状态码: 503，响应: {"error":{"message":"gemini-3.8-flash 没有容量了，每日16:00后重置额度。"}}"#,
            Some(503),
        );
        assert_eq!(zh_quota.scope, ErrorScope::Model);
        assert!(zh_quota.quota_exhausted);

        assert_eq!(classify_request_error("HTTP 402 Insufficient Balance", Some(402)).scope, ErrorScope::Provider);
        assert_eq!(classify_request_error("HTTP 503 Service Unavailable", Some(503)).scope, ErrorScope::Provider);
        assert_eq!(classify_request_error("AI返回了空消息", None).scope, ErrorScope::Provider);
        let timeout = classify_request_error("HTTP 504 Gateway Timeout", Some(504));
        assert_eq!(timeout.scope, ErrorScope::Provider);
        assert!(timeout.is_timeout);
    }
}
