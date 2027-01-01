use std::collections::{HashMap, HashSet};
use std::env;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_compression::tokio::bufread::{BrotliDecoder, DeflateDecoder, GzipDecoder, ZlibDecoder};
use async_trait::async_trait;
use encoding_rs::{BIG5, Encoding, GB18030, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE};
use futures_util::StreamExt;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use regex::Regex;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};
use tokio_util::io::StreamReader;
use tokio_util::sync::CancellationToken;
use url::Url;

pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024; // 10 MiB

static CHARSET_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)charset\s*=\s*([^;\s]+)")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static META_CHARSET_RE1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<meta[^>]+charset\s*=\s*["']?([a-z0-9_-]+)"#)
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static META_CHARSET_RE2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<meta[^>]+content\s*=\s*["'][^"']*charset\s*=\s*([a-z0-9_-]+)"#)
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});
static XML_ENCODING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<\?xml[^>]+encoding\s*=\s*["']([a-z0-9_-]+)"#)
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

#[derive(Debug, Error)]
pub enum NetError {
    #[error("请求已取消")]
    Cancelled,
    #[error("请求超时")]
    Timeout,
    #[error("{0}")]
    PolicyBlocked(String),
    #[error("响应体超过 {0} 字节上限")]
    ResponseTooLarge(usize),
    #[error("网页重定向超过 {0} 次")]
    TooManyRedirects(usize),
    #[error("无法解析目标域名，已阻止网络请求")]
    DnsResolutionFailed,
    #[error("{0}")]
    Transport(String),
}

impl NetError {
    pub fn is_policy_blocked(&self) -> bool {
        matches!(self, Self::PolicyBlocked(_))
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportFailureCode {
    DnsFailed,
    ConnectionRefused,
    TlsCertInvalid,
    ConnectionInterrupted,
    NetworkUnreachable,
    ConnectionTimeout,
    Unknown,
}

impl TransportFailureCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DnsFailed => "dns_failed",
            Self::ConnectionRefused => "connection_refused",
            Self::TlsCertInvalid => "tls_cert_invalid",
            Self::ConnectionInterrupted => "connection_interrupted",
            Self::NetworkUnreachable => "network_unreachable",
            Self::ConnectionTimeout => "connection_timeout",
            Self::Unknown => "transport_error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportFailureClass {
    pub code: TransportFailureCode,
    pub message: String,
}

pub fn classify_transport_failure(err_msg: &str) -> TransportFailureClass {
    let lower = err_msg.to_ascii_lowercase();
    // Connection refused beats network unreachable in dual-stack errors (e.g. IPv6 ENETUNREACH + IPv4 ECONNREFUSED)
    if lower.contains("econnrefused")
        || lower.contains("connection refused")
        || lower.contains("拒绝连接")
    {
        return TransportFailureClass {
            code: TransportFailureCode::ConnectionRefused,
            message: "目标服务拒绝连接 (ECONNREFUSED)".into(),
        };
    }
    if lower.contains("self-signed")
        || lower.contains("self_signed")
        || lower.contains("certificate")
        || lower.contains("cert_")
        || lower.contains("hostname_mismatch")
        || lower.contains("invalid peer certificate")
        || lower.contains("tls")
    {
        return TransportFailureClass {
            code: TransportFailureCode::TlsCertInvalid,
            message: "TLS 证书校验失败".into(),
        };
    }
    if lower.contains("enotfound")
        || lower.contains("eai_again")
        || lower.contains("dns error")
        || lower.contains("failed to lookup address")
        || lower.contains("无法解析目标域名")
    {
        return TransportFailureClass {
            code: TransportFailureCode::DnsFailed,
            message: "域名解析失败 (ENOTFOUND)".into(),
        };
    }
    if lower.contains("etimedout")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("请求超时")
    {
        return TransportFailureClass {
            code: TransportFailureCode::ConnectionTimeout,
            message: "请求超时 (ETIMEDOUT)".into(),
        };
    }
    if lower.contains("econnreset")
        || lower.contains("connection reset")
        || lower.contains("socket hang up")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
    {
        return TransportFailureClass {
            code: TransportFailureCode::ConnectionInterrupted,
            message: "连接被意外中断 (ECONNRESET)".into(),
        };
    }
    if lower.contains("enetunreach")
        || lower.contains("ehostunreach")
        || lower.contains("network unreachable")
        || lower.contains("no route to host")
    {
        return TransportFailureClass {
            code: TransportFailureCode::NetworkUnreachable,
            message: "目标网络或主机不可达 (ENETUNREACH)".into(),
        };
    }
    TransportFailureClass {
        code: TransportFailureCode::Unknown,
        message: err_msg.chars().take(200).collect(),
    }
}

fn clean_ip_literal(raw: &str) -> &str {
    let trimmed = raw.trim().trim_start_matches('[').trim_end_matches(']');
    trimmed.split('%').next().unwrap_or(trimmed)
}

pub fn is_private_ipv4_addr(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 224
}

pub fn is_cloud_metadata_ipv4_addr(ip: Ipv4Addr) -> bool {
    let [a, b, c, d] = ip.octets();
    (a == 169 && b == 254) || (a == 100 && b == 100 && c == 100 && d == 200)
}

fn ipv4_from_two_groups(hi: u16, lo: u16) -> Ipv4Addr {
    Ipv4Addr::new((hi >> 8) as u8, (hi & 0xff) as u8, (lo >> 8) as u8, (lo & 0xff) as u8)
}

/// Extract embedded IPv4 from IPv6 (IPv4-mapped `::ffff:a.b.c.d`, IPv4-compatible `::a.b.c.d`,
/// SIIT `::ffff:0:a.b.c.d`, NAT64 `64:ff9b::/96`, 6to4 `2002::/16`, Teredo `2001:0::/32`).
pub fn embedded_ipv4_in_ipv6(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let g = ip.segments();
    if g[0..5] == [0, 0, 0, 0, 0] && (g[5] == 0xffff || (g[5] == 0 && (g[6] != 0 || g[7] > 1))) {
        return Some(ipv4_from_two_groups(g[6], g[7]));
    }
    if g[0..4] == [0, 0, 0, 0] && g[4] == 0xffff && g[5] == 0 {
        return Some(ipv4_from_two_groups(g[6], g[7]));
    }
    if g[0] == 0x0064 && g[1] == 0xff9b && g[2..6] == [0, 0, 0, 0] {
        return Some(ipv4_from_two_groups(g[6], g[7]));
    }
    if g[0] == 0x2002 {
        return Some(ipv4_from_two_groups(g[1], g[2]));
    }
    if g[0] == 0x2001 && g[1] == 0 {
        return Some(ipv4_from_two_groups(g[6] ^ 0xffff, g[7] ^ 0xffff));
    }
    None
}

pub fn is_private_ip_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4_addr(v4),
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            if let Some(v4) = embedded_ipv4_in_ipv6(v6) {
                return is_private_ipv4_addr(v4);
            }
            let g = v6.segments();
            // Local-use NAT64 64:ff9b:1::/48
            if g[0] == 0x0064 && g[1] == 0xff9b && g[2] == 1 {
                return true;
            }
            // ULA fc00::/7, link-local fe80::/10, site-local fec0::/10, multicast ff00::/8
            if (g[0] & 0xfe00) == 0xfc00
                || (g[0] & 0xffc0) == 0xfe80
                || (g[0] & 0xffc0) == 0xfec0
                || (g[0] & 0xff00) == 0xff00
            {
                return true;
            }
            // Discard 100::/64 and documentation 2001:db8::/32
            if (g[0] == 0x0100 && g[1] == 0 && g[2] == 0 && g[3] == 0)
                || (g[0] == 0x2001 && g[1] == 0x0db8)
            {
                return true;
            }
            false
        }
    }
}

/// Redline #3: Cloud metadata & link-local IP blacklist (NEVER bypassable!).
pub fn is_cloud_metadata_ip_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_cloud_metadata_ipv4_addr(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = embedded_ipv4_in_ipv6(v6) {
                return is_cloud_metadata_ipv4_addr(v4);
            }
            let g = v6.segments();
            // Local NAT64 64:ff9b:1::/48 (variable embedded layout -> whole prefix blocked)
            if g[0] == 0x0064 && g[1] == 0xff9b && g[2] == 1 {
                return true;
            }
            // IPv6 link-local fe80::/10
            if (g[0] & 0xffc0) == 0xfe80 {
                return true;
            }
            // AWS IPv6 IMDS fd00:ec2::254
            g == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254]
        }
    }
}

pub fn is_private_ip(raw: &str) -> bool {
    clean_ip_literal(raw)
        .parse::<IpAddr>()
        .is_ok_and(is_private_ip_addr)
}

pub fn is_cloud_metadata_ip(raw: &str) -> bool {
    clean_ip_literal(raw)
        .parse::<IpAddr>()
        .is_ok_and(is_cloud_metadata_ip_addr)
}

pub fn is_cloud_metadata_hostname(hostname: &str) -> bool {
    let host = clean_ip_literal(hostname).trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    if matches!(
        host.as_str(),
        "metadata"
            | "metadata.google.internal"
            | "metadata.goog"
            | "instance-data.ec2.internal"
            | "metadata.azure.internal"
    ) || host.ends_with(".metadata.google.internal")
    {
        return true;
    }
    is_cloud_metadata_ip(&host)
}

pub fn is_private_hostname(hostname: &str) -> bool {
    let host = clean_ip_literal(hostname).trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || is_cloud_metadata_hostname(&host)
        || is_private_ip(&host)
}

fn url_origin_lower(parsed: &Url) -> String {
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

fn normalize_configured_private_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if host.contains('*') || !is_private_hostname(host) || is_cloud_metadata_hostname(host) {
        return None;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    Some(url_origin_lower(&parsed))
}

pub fn get_configured_private_network_origins(origins: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in origins {
        if let Some(norm) = normalize_configured_private_origin(item)
            && seen.insert(norm.clone())
        {
            out.push(norm);
        }
    }
    out
}

pub fn is_configured_private_network_url(target_url: &str, origins: &[String]) -> bool {
    let Ok(parsed) = Url::parse(target_url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if is_cloud_metadata_hostname(host) || !is_private_hostname(host) {
        return false;
    }
    let allowed = get_configured_private_network_origins(origins);
    let target_origin = url_origin_lower(&parsed);
    allowed.iter().any(|o| o == &target_origin)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFetchTargetInfo {
    pub valid: bool,
    pub origin: String,
    pub hostname: String,
    pub is_private: bool,
    pub is_cloud_metadata: bool,
    pub is_configured_allowed: bool,
    pub has_credentials: bool,
}

pub fn classify_web_fetch_target(
    target_url: &str,
    configured_private_origins: &[String],
) -> WebFetchTargetInfo {
    let Ok(parsed) = Url::parse(target_url.trim()) else {
        return WebFetchTargetInfo {
            valid: false,
            origin: String::new(),
            hostname: String::new(),
            is_private: false,
            is_cloud_metadata: false,
            is_configured_allowed: false,
            has_credentials: false,
        };
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return WebFetchTargetInfo {
            valid: false,
            origin: String::new(),
            hostname: String::new(),
            is_private: false,
            is_cloud_metadata: false,
            is_configured_allowed: false,
            has_credentials: false,
        };
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let has_credentials = !parsed.username().is_empty() || parsed.password().is_some();
    let is_cloud_metadata = is_cloud_metadata_hostname(&host);
    let is_private = is_private_hostname(&host);
    let is_configured_allowed = !has_credentials
        && !is_cloud_metadata
        && is_private
        && is_configured_private_network_url(target_url, configured_private_origins);
    WebFetchTargetInfo {
        valid: true,
        origin: url_origin_lower(&parsed),
        hostname: host,
        is_private,
        is_cloud_metadata,
        is_configured_allowed,
        has_credentials,
    }
}

#[async_trait]
pub trait DnsLookup: Send + Sync {
    async fn lookup(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, NetError>;
}

#[derive(Debug, Clone, Default)]
pub struct SystemDnsLookup;

#[async_trait]
impl DnsLookup for SystemDnsLookup {
    async fn lookup(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, NetError> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| NetError::DnsResolutionFailed)?
            .collect();
        if addrs.is_empty() {
            return Err(NetError::DnsResolutionFailed);
        }
        Ok(addrs)
    }
}

#[derive(Clone)]
pub struct UrlPolicyOptions {
    pub allow_private_network: bool,
    pub allow_configured_private_network: bool,
    pub configured_private_origins: Vec<String>,
    pub approved_private_origins: Vec<String>,
    pub reject_url_credentials: bool,
    pub dns_lookup: Option<Arc<dyn DnsLookup>>,
}

impl Default for UrlPolicyOptions {
    fn default() -> Self {
        Self {
            allow_private_network: false,
            allow_configured_private_network: false,
            configured_private_origins: Vec::new(),
            approved_private_origins: Vec::new(),
            reject_url_credentials: true,
            dns_lookup: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedPublicTarget {
    pub url: Url,
    pub host: String,
    pub pinned_addrs: Vec<SocketAddr>,
    pub is_private: bool,
}

/// Validates target URL and resolves + pins DNS records ONCE, eliminating DNS Rebinding TOCTOU.
/// Cloud metadata / link-local targets are ALWAYS hard-blocked even if `allow_private_network == true`!
pub async fn resolve_public_url(
    target_url: &str,
    opts: &UrlPolicyOptions,
) -> Result<ResolvedPublicTarget, NetError> {
    let parsed = Url::parse(target_url.trim())
        .map_err(|_| NetError::PolicyBlocked("URL 格式无效".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(NetError::PolicyBlocked(format!(
            "不支持的网络协议: {}",
            parsed.scheme()
        )));
    }
    if opts.reject_url_credentials && (!parsed.username().is_empty() || parsed.password().is_some())
    {
        return Err(NetError::PolicyBlocked(
            "不接受包含用户名或密码的 URL".into(),
        ));
    }
    let Some(raw_host) = parsed.host_str() else {
        return Err(NetError::PolicyBlocked("URL 缺少主机名".into()));
    };
    if is_cloud_metadata_hostname(raw_host) {
        return Err(NetError::PolicyBlocked(
            "为避免 SSRF，已阻止访问云元数据或链路本地地址".into(),
        ));
    }

    let allow_private = opts.allow_private_network
        || (opts.allow_configured_private_network
            && is_configured_private_network_url(target_url, &opts.configured_private_origins))
        || (!opts.approved_private_origins.is_empty()
            && is_configured_private_network_url(target_url, &opts.approved_private_origins));

    if !allow_private && is_private_hostname(raw_host) {
        return Err(NetError::PolicyBlocked(
            "为避免 SSRF，已阻止访问本机或内网地址（如需长期放行，可在 models_config.yaml 的 web_fetch_allowed_private_origins 中添加精确 origin）".into(),
        ));
    }

    let port = parsed.port_or_known_default().unwrap_or(80);
    let bare_host = clean_ip_literal(raw_host).to_string();
    let host_is_private = is_private_hostname(raw_host);

    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        if is_cloud_metadata_ip_addr(ip) {
            return Err(NetError::PolicyBlocked(
                "为避免 SSRF，已阻止访问云元数据或链路本地地址".into(),
            ));
        }
        if !allow_private && is_private_ip_addr(ip) {
            return Err(NetError::PolicyBlocked(
                "为避免 SSRF，已阻止访问本机或内网地址".into(),
            ));
        }
        return Ok(ResolvedPublicTarget {
            url: parsed,
            host: bare_host,
            pinned_addrs: vec![SocketAddr::new(ip, port)],
            is_private: is_private_ip_addr(ip),
        });
    }

    let default_dns = SystemDnsLookup;
    let resolver: &dyn DnsLookup = opts
        .dns_lookup
        .as_deref()
        .unwrap_or(&default_dns);
    let addrs = resolver.lookup(&bare_host, port).await?;
    if addrs.is_empty() {
        return Err(NetError::DnsResolutionFailed);
    }
    if addrs.iter().any(|sa| is_cloud_metadata_ip_addr(sa.ip())) {
        return Err(NetError::PolicyBlocked(
            "为避免 SSRF，已阻止访问解析到云元数据或链路本地地址的域名".into(),
        ));
    }
    let any_private = addrs.iter().any(|sa| is_private_ip_addr(sa.ip()));
    if !allow_private && any_private {
        return Err(NetError::PolicyBlocked(
            "为避免 SSRF，已阻止访问解析到本机或内网地址的域名".into(),
        ));
    }

    Ok(ResolvedPublicTarget {
        url: parsed,
        host: bare_host,
        pinned_addrs: addrs,
        is_private: any_private || host_is_private,
    })
}

pub async fn assert_public_url(target_url: &str, opts: &UrlPolicyOptions) -> Result<Url, NetError> {
    Ok(resolve_public_url(target_url, opts).await?.url)
}

#[derive(Clone)]
pub struct FetchOptions {
    pub method: Method,
    pub headers: HashMap<String, String>,
    pub body: Option<Vec<u8>>,
    pub timeout_ms: u64,
    pub max_redirects: usize,
    pub max_response_bytes: usize,
    pub truncate_on_max_bytes: bool,
    pub disable_proxy: bool,
    pub policy: UrlPolicyOptions,
    pub cancel: CancellationToken,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            method: Method::GET,
            headers: HashMap::new(),
            body: None,
            timeout_ms: 30_000,
            max_redirects: 3,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            truncate_on_max_bytes: false,
            disable_proxy: false,
            policy: UrlPolicyOptions::default(),
            cancel: CancellationToken::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponseData {
    pub status: u16,
    pub final_url: String,
    pub headers: HeaderMap,
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

impl HttpResponseData {
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header_str(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn decoded_text(&self) -> String {
        let ct = self.header_str("content-type").unwrap_or("");
        decode_response_buffer(&self.bytes, ct)
    }
}

const LOCAL_PROXY_PORTS: &[u16] = &[7897, 7890, 7891, 10809, 1080];

type AutoProxyCacheEntry = Option<(std::time::Instant, Option<String>)>;

static AUTO_LOCAL_PROXY_CACHE: std::sync::LazyLock<std::sync::Mutex<AutoProxyCacheEntry>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

async fn detect_local_proxy_cached() -> Option<String> {
    let now = std::time::Instant::now();
    {
        let guard = AUTO_LOCAL_PROXY_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((exp, ref cached)) = *guard
            && exp > now
        {
            return cached.clone();
        }
    }
    let mut found = None;
    for port in LOCAL_PROXY_PORTS {
        let addr = format!("127.0.0.1:{port}");
        if matches!(
            tokio::time::timeout(
                Duration::from_millis(180),
                tokio::net::TcpStream::connect(&addr),
            )
            .await,
            Ok(Ok(_))
        ) {
            found = Some(format!("http://127.0.0.1:{port}"));
            break;
        }
    }
    let mut guard = AUTO_LOCAL_PROXY_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some((std::time::Instant::now() + Duration::from_secs(60), found.clone()));
    found
}

fn detect_env_proxy() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let candidate = if trimmed.contains("://") {
                    trimmed.to_string()
                } else {
                    format!("http://{trimmed}")
                };
                if Url::parse(&candidate).is_ok() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

async fn read_decompressed_limited(
    resp: reqwest::Response,
    max_bytes: usize,
    truncate_on_max_bytes: bool,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, bool), NetError> {
    if !truncate_on_max_bytes
        && let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        return Err(NetError::ResponseTooLarge(max_bytes));
    }

    let encoding = resp
        .headers()
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let raw_limit = max_bytes.saturating_add(64 * 1024);
    let mut raw_seen = 0usize;
    let byte_stream = resp.bytes_stream().map(move |item| match item {
        Ok(chunk) => {
            raw_seen = raw_seen.saturating_add(chunk.len());
            if raw_seen > raw_limit && !truncate_on_max_bytes {
                Err(io::Error::new(io::ErrorKind::InvalidData, "RAW_LIMIT_EXCEEDED"))
            } else {
                Ok(chunk)
            }
        }
        Err(e) => Err(io::Error::other(e.to_string())),
    });

    let buf_reader = BufReader::new(StreamReader::new(byte_stream));
    let mut reader: Box<dyn AsyncRead + Unpin + Send> = match encoding.as_str() {
        "gzip" | "x-gzip" => Box::new(GzipDecoder::new(buf_reader)),
        "br" => Box::new(BrotliDecoder::new(buf_reader)),
        "deflate" => Box::new(ZlibDecoder::new(buf_reader)),
        "raw-deflate" => Box::new(DeflateDecoder::new(buf_reader)),
        _ => Box::new(buf_reader),
    };

    let mut out = Vec::with_capacity(max_bytes.min(32 * 1024));
    let mut truncated = false;
    let mut scratch = [0u8; 16 * 1024];

    loop {
        let read_res = tokio::select! {
            _ = cancel.cancelled() => return Err(NetError::Cancelled),
            r = reader.read(&mut scratch) => r,
        };
        match read_res {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if n > remaining {
                    if truncate_on_max_bytes {
                        out.extend_from_slice(&scratch[..remaining]);
                        truncated = true;
                        break;
                    }
                    return Err(NetError::ResponseTooLarge(max_bytes));
                }
                out.extend_from_slice(&scratch[..n]);
                if out.len() == max_bytes && truncate_on_max_bytes {
                    // Probe 1 more byte to check whether stream actually ended or was truncated
                    let mut one = [0u8; 1];
                    let extra = tokio::select! {
                        _ = cancel.cancelled() => return Err(NetError::Cancelled),
                        r = reader.read(&mut one) => r,
                    };
                    if matches!(extra, Ok(k) if k > 0) {
                        truncated = true;
                    }
                    break;
                }
            }
            Err(e) => {
                if e.to_string().contains("RAW_LIMIT_EXCEEDED") {
                    return Err(NetError::ResponseTooLarge(max_bytes));
                }
                // Some servers mislabel raw deflate as `Content-Encoding: deflate`
                return Err(NetError::Transport(format!("读取响应流出错: {e}")));
            }
        }
    }

    Ok((out, truncated))
}

/// Executes an HTTP request with single-lookup DNS pinning, manual redirect tracking (re-validating
/// SSRF on every hop and NEVER leaking initial private-origin authorization across origins!),
/// and streaming decompression bomb protection.
pub async fn fetch_http_manual_redirects(
    initial_url: &str,
    opts: &FetchOptions,
) -> Result<HttpResponseData, NetError> {
    if opts.cancel.is_cancelled() {
        return Err(NetError::Cancelled);
    }

    let mut current_url = initial_url.trim().to_string();
    let mut current_method = opts.method.clone();
    let mut current_body = opts.body.clone();
    let mut current_headers = opts.headers.clone();

    // Redline #4: Lock private-origin authorization strictly to the INITIAL target's origin!
    let initial_target = classify_web_fetch_target(
        &current_url,
        &opts.policy.configured_private_origins,
    );
    let locked_initial_private_origin = if initial_target.valid && initial_target.is_private {
        Some(initial_target.origin)
    } else {
        None
    };

    for hop in 0..=opts.max_redirects {
        if opts.cancel.is_cancelled() {
            return Err(NetError::Cancelled);
        }

        let mut hop_policy = opts.policy.clone();
        if hop > 0 {
            // Never carry private network authorization to a different origin on redirect!
            hop_policy.allow_private_network = false;
            hop_policy.allow_configured_private_network = false;
            if let Some(ref init_origin) = locked_initial_private_origin {
                let hop_target = classify_web_fetch_target(&current_url, &[]);
                if hop_target.origin == *init_origin {
                    let allowed_init = opts.policy.allow_private_network
                        || (opts.policy.allow_configured_private_network
                            && initial_target.is_configured_allowed)
                        || is_configured_private_network_url(
                            initial_url,
                            &opts.policy.approved_private_origins,
                        );
                    hop_policy.approved_private_origins = if allowed_init {
                        vec![init_origin.clone()]
                    } else {
                        Vec::new()
                    };
                } else {
                    hop_policy.approved_private_origins.clear();
                }
            } else {
                hop_policy.approved_private_origins.clear();
            }
        }

        let resolved = resolve_public_url(&current_url, &hop_policy).await?;
        let timeout = Duration::from_millis(opts.timeout_ms.clamp(50, 120_000));

        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .timeout(timeout);

        if resolved.url.host_str().is_some_and(|h| h.parse::<IpAddr>().is_err()) {
            builder = builder.resolve_to_addrs(&resolved.host, &resolved.pinned_addrs);
        }
        if opts.disable_proxy || resolved.is_private {
            builder = builder.no_proxy();
        } else {
            let proxy_url = match detect_env_proxy() {
                Some(p) => Some(p),
                None => detect_local_proxy_cached().await,
            };
            if let Some(proxy_url) = proxy_url
                && let Ok(p) = reqwest::Proxy::all(&proxy_url)
            {
                builder = builder.proxy(p);
            }
        }

        let client = builder
            .build()
            .map_err(|e| NetError::Transport(format!("HTTP 客户端初始化失败: {e}")))?;

        let mut header_map = HeaderMap::new();
        for (k, v) in &current_headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                header_map.insert(name, val);
            }
        }
        if !header_map.contains_key("accept-encoding") {
            header_map.insert(
                HeaderName::from_static("accept-encoding"),
                HeaderValue::from_static("gzip, deflate, br"),
            );
        }

        let mut req = client
            .request(current_method.clone(), resolved.url.as_str())
            .headers(header_map);
        if let Some(ref b) = current_body {
            req = req.body(b.clone());
        }

        let send_fut = tokio::time::timeout(timeout, req.send());
        let resp = tokio::select! {
            _ = opts.cancel.cancelled() => return Err(NetError::Cancelled),
            res = send_fut => match res {
                Err(_) => return Err(NetError::Timeout),
                Ok(Err(e)) => {
                    if e.is_timeout() {
                        return Err(NetError::Timeout);
                    }
                    return Err(NetError::Transport(e.to_string()));
                }
                Ok(Ok(r)) => r,
            }
        };

        let status = resp.status().as_u16();
        let resp_headers = resp.headers().clone();

        if (300..400).contains(&status)
            && let Some(loc) = resp_headers.get("location").and_then(|v| v.to_str().ok())
        {
            if opts.max_redirects == 0 || hop >= opts.max_redirects {
                return Err(NetError::TooManyRedirects(opts.max_redirects));
            }
            let next_url = resolved
                .url
                .join(loc.trim())
                .map_err(|_| NetError::Transport("无效的重定向 Location URL".into()))?;
            if url_origin_lower(&next_url) != url_origin_lower(&resolved.url) {
                current_headers.retain(|name, _| {
                    !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "authorization" | "proxy-authorization" | "cookie" | "referer"
                    )
                });
            }
            if matches!(status, 301..=303) && current_method == Method::POST {
                current_method = Method::GET;
                current_body = None;
                current_headers.retain(|name, _| {
                    !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "content-length" | "content-type" | "transfer-encoding"
                    )
                });
            }
            current_url = next_url.to_string();
            continue;
        }

        let (bytes, truncated) = tokio::time::timeout(
            timeout,
            read_decompressed_limited(
                resp,
                opts.max_response_bytes,
                opts.truncate_on_max_bytes,
                &opts.cancel,
            ),
        )
        .await
        .map_err(|_| NetError::Timeout)??;

        return Ok(HttpResponseData {
            status,
            final_url: resolved.url.to_string(),
            headers: resp_headers,
            bytes,
            truncated,
        });
    }

    Err(NetError::TooManyRedirects(opts.max_redirects))
}

fn normalize_charset_label(raw: &str) -> &'static Encoding {
    let clean = raw
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .to_ascii_lowercase();
    match clean.as_str() {
        "gbk" | "gb2312" | "gb_2312" | "gb_2312-80" | "gb18030" | "x-gbk" | "cp936" | "ms936" => {
            GB18030
        }
        "big5" | "big5-hkscs" | "cp950" => BIG5,
        "shift_jis" | "shift-jis" | "sjis" | "cp932" | "windows-31j" => SHIFT_JIS,
        "utf-16le" | "utf16le" => UTF_16LE,
        "utf-16be" | "utf16be" => UTF_16BE,
        "utf8" | "utf-8" | "" => UTF_8,
        other => Encoding::for_label(other.as_bytes()).unwrap_or(UTF_8),
    }
}

fn detect_encoding(content_type: &str, bytes: &[u8]) -> &'static Encoding {
    if let Some(caps) = CHARSET_HEADER_RE.captures(content_type)
        && let Some(m) = caps.get(1)
    {
        return normalize_charset_label(m.as_str());
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return UTF_8;
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return UTF_16LE;
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return UTF_16BE;
    }
    let head_len = bytes.len().min(4096);
    let head_ascii: String = bytes[..head_len].iter().map(|&b| b as char).collect();
    for re in [&*META_CHARSET_RE1, &*META_CHARSET_RE2, &*XML_ENCODING_RE] {
        if let Some(caps) = re.captures(&head_ascii)
            && let Some(m) = caps.get(1)
        {
            return normalize_charset_label(m.as_str());
        }
    }
    UTF_8
}

/// Decodes response bytes using Content-Type -> BOM -> `<meta charset>` -> UTF-8 with `\u{FFFD}`
/// density heuristic falling back to GB18030 for unlabeled Chinese pages.
pub fn decode_response_buffer(bytes: &[u8], content_type: &str) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let enc = detect_encoding(content_type, bytes);
    if enc == UTF_8 {
        let (cow, _, _) = UTF_8.decode(bytes);
        let utf8_text = cow.into_owned();
        let bad_count = utf8_text.chars().filter(|&c| c == '\u{FFFD}').count();
        let total_chars = utf8_text.chars().count().max(1);
        if bad_count >= 4 && (bad_count as f64 / total_chars as f64) >= 0.02 {
            let (gb_cow, _, _) = GB18030.decode(bytes);
            let gb_bad = gb_cow.chars().filter(|&c| c == '\u{FFFD}').count();
            if gb_bad * 2 < bad_count {
                return gb_cow.into_owned();
            }
        }
        return utf8_text;
    }
    let (cow, _, _) = enc.decode(bytes);
    cow.into_owned()
}
