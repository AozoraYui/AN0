use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};
use tempfile::NamedTempFile;
use url::Url;
use uuid::Uuid;

use crate::models::ModelGroup;
use crate::store::ConfigError;

static SEGMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9_.-]{1,100}$").unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationMode {
    #[default]
    InviteOnly,
    Open,
    Closed,
}

impl RegistrationMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "invite_only" => Some(Self::InviteOnly),
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InviteOnly => "invite_only",
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }

    pub const fn registration_enabled(self) -> bool {
        !matches!(self, Self::Closed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileWsConfig {
    pub enabled: bool,
    pub port: u16,
    pub path: String,
    pub registration_mode: RegistrationMode,
    pub registration_enabled: bool,
    pub admin_account_ids: Vec<String>,
    pub trust_proxy: bool,
    pub model_group: ModelGroup,
    pub allowed_model_groups: Vec<ModelGroup>,
    pub draw_image_enabled: bool,
    pub max_connections: usize,
    pub max_unauthenticated_connections: usize,
    pub max_connections_per_ip: usize,
    pub max_connections_per_account: usize,
    pub max_handshakes_per_minute: usize,
    pub max_message_bytes: usize,
    pub max_text_chars: usize,
    pub max_output_chars: usize,
    pub context_messages: usize,
    pub profile_max_chars: usize,
    pub max_requests_per_minute: usize,
    pub max_auth_per_minute: usize,
    pub max_auth_queue: usize,
    pub max_requests_per_day: usize,
    pub max_server_requests_per_day: usize,
    pub auth_timeout_seconds: u64,
    pub request_timeout_seconds: u64,
    pub max_tokens: u32,
    pub allowed_origins: Vec<String>,
    pub app_releases_url: String,
    pub app_releases_direct_url: String,
    #[serde(default)]
    pub system_events_digest_enabled: bool,
}

impl Default for MobileWsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 8700,
            path: "/ai-plugin/mobile".to_string(),
            registration_mode: RegistrationMode::InviteOnly,
            registration_enabled: true,
            admin_account_ids: Vec::new(),
            trust_proxy: false,
            model_group: ModelGroup::Flash,
            allowed_model_groups: vec![ModelGroup::Flash, ModelGroup::Pro, ModelGroup::Ultra],
            draw_image_enabled: false,
            max_connections: 24,
            max_unauthenticated_connections: 8,
            max_connections_per_ip: 12,
            max_connections_per_account: 3,
            max_handshakes_per_minute: 30,
            max_message_bytes: 100 * 1024 * 1024,
            max_text_chars: 12_000,
            max_output_chars: 32_000,
            context_messages: 12,
            profile_max_chars: 24_000,
            max_requests_per_minute: 20,
            max_auth_per_minute: 20,
            max_auth_queue: 8,
            max_requests_per_day: 200,
            max_server_requests_per_day: 2000,
            auth_timeout_seconds: 180,
            request_timeout_seconds: 600,
            max_tokens: 16_384,
            allowed_origins: Vec::new(),
            app_releases_url: String::new(),
            app_releases_direct_url: String::new(),
            system_events_digest_enabled: false,
        }
    }
}

pub fn validate_ws_path(raw: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('/')
        || trimmed.starts_with("//")
        || trimmed.len() > 128
        || trimmed.chars().any(|c| c.is_whitespace() || matches!(c, '?' | '#'))
    {
        return Err(ConfigError::Validation(format!("invalid mobile_ws.path: {raw}")));
    }
    Ok(trimmed.to_string())
}

/// Exact URL normalization matching both `mobile_ws.js` and `AN0-APP/AppUpdater.kt`.
pub fn normalize_releases_url(raw: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 300 || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ConfigError::Validation("invalid app_releases_url characters/length".into()));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|e| ConfigError::Validation(format!("invalid app_releases_url: {e}")))?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ConfigError::Validation(
            "app_releases_url must not contain credentials, query, or fragment".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ConfigError::Validation("app_releases_url missing host".into()))?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1" | "10.0.2.2");
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        _ => {
            return Err(ConfigError::Validation(
                "app_releases_url must use https (or http only for loopback)".into(),
            ));
        }
    }
    let mut segments: Vec<&str> = parsed
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segments.last().is_some_and(|s| s.eq_ignore_ascii_case("releases")) {
        segments.pop();
    }
    if segments.len() < 2 {
        return Err(ConfigError::Validation(
            "app_releases_url must have at least /<owner>/<repo>".into(),
        ));
    }
    for seg in &segments {
        if *seg == "." || *seg == ".." || !SEGMENT_RE.is_match(seg) {
            return Err(ConfigError::Validation(format!("invalid releases URL segment: {seg}")));
        }
    }
    let origin = parsed.origin().ascii_serialization();
    Ok(format!("{origin}/{}/releases", segments.join("/")))
}

impl MobileWsConfig {
    pub fn from_yaml_str(content: &str) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        let val: Value = serde_yaml_ng::from_str(content)?;
        let Some(map) = val.as_mapping() else {
            return Ok(cfg);
        };
        let get = |k: &str| map.get(Value::String(k.to_string()));
        let get_bool = |k: &str, d: bool| match get(k) {
            Some(Value::Bool(b)) => *b,
            _ => d,
        };
        let get_int = |k: &str, d: i64, min: i64, max: i64| match get(k) {
            Some(Value::Number(n)) => n.as_i64().map(|v| v.clamp(min, max)).unwrap_or(d),
            _ => d,
        };

        cfg.enabled = get_bool("enabled", cfg.enabled);
        cfg.port = get_int("port", cfg.port as i64, 0, 65_535) as u16;
        if let Some(Value::String(p)) = get("path") {
            cfg.path = validate_ws_path(p)?;
        }

        if let Some(Value::String(m)) = get("registration_mode")
            && let Some(parsed) = RegistrationMode::parse(m)
        {
            cfg.registration_mode = parsed;
            cfg.registration_enabled = parsed.registration_enabled();
        } else if let Some(Value::Bool(en)) = get("registration_enabled") {
            cfg.registration_enabled = *en;
            cfg.registration_mode =
                if *en { RegistrationMode::InviteOnly } else { RegistrationMode::Closed };
        }

        if let Some(Value::Sequence(ids)) = get("admin_account_ids") {
            let mut seen = HashSet::new();
            let mut normalized = Vec::new();
            for v in ids {
                if let Value::String(s) = v
                    && let Ok(parsed) = Uuid::parse_str(s.trim())
                {
                    let lower = parsed.hyphenated().to_string();
                    if seen.insert(lower.clone()) && normalized.len() < 256 {
                        normalized.push(lower);
                    }
                }
            }
            cfg.admin_account_ids = normalized;
        }

        cfg.trust_proxy = get_bool("trust_proxy", cfg.trust_proxy);
        if let Some(Value::Sequence(groups)) = get("allowed_model_groups") {
            let mut seen = HashSet::new();
            let mut parsed_groups = Vec::new();
            for v in groups {
                if let Value::String(s) = v
                    && let Some(g) = ModelGroup::parse(s)
                    && seen.insert(g)
                {
                    parsed_groups.push(g);
                }
            }
            if !parsed_groups.is_empty() {
                cfg.allowed_model_groups = parsed_groups;
            }
        }
        if let Some(Value::String(g)) = get("model_group")
            && let Some(parsed) = ModelGroup::parse(g)
        {
            cfg.model_group = parsed;
        }
        if !cfg.allowed_model_groups.contains(&cfg.model_group) {
            cfg.model_group = cfg.allowed_model_groups[0];
        }

        cfg.draw_image_enabled = get_bool("draw_image_enabled", cfg.draw_image_enabled);
        cfg.system_events_digest_enabled =
            get_bool("system_events_digest_enabled", cfg.system_events_digest_enabled);
        cfg.max_connections = get_int("max_connections", 24, 1, 128) as usize;
        cfg.max_unauthenticated_connections =
            get_int("max_unauthenticated_connections", 8, 1, 32) as usize;
        cfg.max_connections_per_ip = get_int("max_connections_per_ip", 12, 1, 64) as usize;
        cfg.max_connections_per_account =
            get_int("max_connections_per_account", 3, 1, 10) as usize;
        cfg.max_handshakes_per_minute =
            get_int("max_handshakes_per_minute", 30, 1, 120) as usize;
        cfg.max_message_bytes =
            get_int("max_message_bytes", 104_857_600, 32_768, 1_073_741_824) as usize;
        cfg.max_text_chars = get_int("max_text_chars", 12_000, 1, 20_000) as usize;
        cfg.max_output_chars = get_int("max_output_chars", 32_000, 1_000, 64_000) as usize;
        cfg.context_messages = get_int("context_messages", 12, 0, 40) as usize;
        cfg.profile_max_chars = get_int("profile_max_chars", 24_000, 0, 200_000) as usize;
        cfg.max_requests_per_minute = get_int("max_requests_per_minute", 20, 1, 120) as usize;
        cfg.max_auth_per_minute = get_int("max_auth_per_minute", 20, 1, 120) as usize;
        cfg.max_auth_queue = get_int("max_auth_queue", 8, 0, 32) as usize;
        cfg.max_requests_per_day = get_int("max_requests_per_day", 200, 1, 100_000) as usize;
        cfg.max_server_requests_per_day =
            get_int("max_server_requests_per_day", 2000, 1, 1_000_000) as usize;
        cfg.auth_timeout_seconds = get_int("auth_timeout_seconds", 180, 5, 600) as u64;

        cfg.request_timeout_seconds = match get("request_timeout_seconds") {
            Some(Value::Number(n)) => match n.as_i64() {
                Some(0) => 0,
                Some(v) => v.clamp(5, 3600) as u64,
                None => 600,
            },
            _ => 600,
        };
        cfg.max_tokens = get_int("max_tokens", 16_384, 128, 32_768) as u32;

        if let Some(Value::Sequence(origins)) = get("allowed_origins") {
            cfg.allowed_origins = origins
                .iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string))
                .collect();
        }
        if let Some(Value::String(u)) = get("app_releases_url") {
            cfg.app_releases_url = normalize_releases_url(u).unwrap_or_default();
        }
        if let Some(Value::String(u)) = get("app_releases_direct_url") {
            cfg.app_releases_direct_url = normalize_releases_url(u).unwrap_or_default();
        }
        Ok(cfg)
    }

    pub fn is_admin_account(&self, account_id: &str) -> bool {
        let lower = account_id.trim().to_ascii_lowercase();
        self.admin_account_ids.iter().any(|id| id == &lower)
    }
}

/// Atomically patch selected runtime-mutable fields (`admin_account_ids`, `registration_mode`,
/// `registration_enabled`) into `mobile_ws.yaml` with `0o600` file permissions + `fsync` + `rename`.
pub fn atomic_update_mobile_ws_yaml(
    file_path: &Path,
    patch_fn: impl FnOnce(&mut Mapping),
) -> Result<(), ConfigError> {
    let existing = fs::read_to_string(file_path).unwrap_or_default();
    let mut doc: Value = if existing.trim().is_empty() {
        Value::Mapping(Mapping::new())
    } else {
        serde_yaml_ng::from_str(&existing)?
    };
    if !doc.is_mapping() {
        doc = Value::Mapping(Mapping::new());
    }
    if let Some(map) = doc.as_mapping_mut() {
        patch_fn(map);
    }
    let serialized = serde_yaml_ng::to_string(&doc)?;
    let parent = file_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
    tmp.write_all(serialized.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(file_path).map_err(|e| ConfigError::Io(e.error))?;
    fs::set_permissions(file_path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn validates_releases_urls_and_timeout_zero() {
        assert_eq!(
            normalize_releases_url("https://gitea.uninstall.run/AozoraYui/AN0-APP").unwrap(),
            "https://gitea.uninstall.run/AozoraYui/AN0-APP/releases"
        );
        assert_eq!(
            normalize_releases_url("http://127.0.0.1:3001/owner/repo/releases").unwrap(),
            "http://127.0.0.1:3001/owner/repo/releases"
        );
        assert!(normalize_releases_url("http://example.com/owner/repo").is_err());
        assert!(normalize_releases_url("https://user:pass@example.com/owner/repo").is_err());

        let cfg = MobileWsConfig::from_yaml_str("request_timeout_seconds: 0\npath: /an0/mobile-client\n").unwrap();
        assert_eq!(cfg.request_timeout_seconds, 0);
        assert_eq!(cfg.path, "/an0/mobile-client");
    }
}
