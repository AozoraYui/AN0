use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::Asia::Shanghai;
use regex::Regex;
use thiserror::Error;

use crate::context::{LogContext, current_log_context, deduplicate_context_trace, format_log_context};
use crate::redaction::sanitize_log_text;

pub const LOG_FILE_PREFIX: &str = "an0.";
pub const LEGACY_LOG_FILE_PREFIX: &str = "ai-plugin.";
pub const DEFAULT_LOG_RETENTION_DAYS: i64 = 180;
pub const MAX_LOG_ENTRY_CHARS: usize = 256_000;
const MAX_READ_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

static BRAND_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*\[(?:AI-Plugin|AN0)\]\s*")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static ARCHIVE_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:an0|ai-plugin)(?:\.debug)?\.(\d{4}-\d{2}-\d{2})\.log(\.zst)?$")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static RECORD_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[(\d{2}:\d{2}:\d{2}\.\d{3})\]\[([A-Z]{4,5})\s*\]\s(.*)$")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

static COMPACT_CTX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[([a-z0-9_-]+)(?:\s+([^\s\]#]+))?(?:\s+(#[^\s\]]+))?\]\s(.*)$")
        .unwrap_or_else(|e| unreachable!("valid static regex: {e}"))
});

#[derive(Debug, Error)]
pub enum LogError {
    #[error("log I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("log file exceeds 64 MiB decompression cap")]
    DecompressedTooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Trace = 10,
    Debug = 20,
    Info = 30,
    Mark = 35,
    Warn = 40,
    Error = 50,
    Fatal = 60,
}

impl LogLevel {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "trace" => Some(Self::Trace),
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "mark" => Some(Self::Mark),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            "fatal" => Some(Self::Fatal),
            _ => None,
        }
    }

    pub fn from_env() -> Self {
        std::env::var("AN0_LOG_LEVEL")
            .ok()
            .and_then(|v| Self::parse(&v))
            .unwrap_or(Self::Info)
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO ",
            Self::Mark => "MARK ",
            Self::Warn => "WARN ",
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        }
    }
}

pub fn beijing_date_str(now: DateTime<Utc>) -> String {
    now.with_timezone(&Shanghai).format("%Y-%m-%d").to_string()
}

pub fn beijing_time_str(now: DateTime<Utc>) -> String {
    now.with_timezone(&Shanghai).format("%H:%M:%S%.3f").to_string()
}

/// Extract `YYYY-MM-DD` from `an0.YYYY-MM-DD.log[.zst]` or legacy `ai-plugin.YYYY-MM-DD.log[.zst]`.
pub fn parse_log_date(filename: &str) -> Option<String> {
    ARCHIVE_NAME_RE
        .captures(filename)
        .map(|caps| caps[1].to_string())
}

#[derive(Debug, Clone)]
pub struct PluginFileLoggerOptions {
    pub log_dir: PathBuf,
    pub min_level: LogLevel,
    pub retention_days: i64,
    pub compress_past_days: bool,
    pub mirror_to_console: bool,
}

impl PluginFileLoggerOptions {
    pub fn new(log_dir: PathBuf) -> Self {
        Self {
            log_dir,
            min_level: LogLevel::from_env(),
            retention_days: DEFAULT_LOG_RETENTION_DAYS,
            compress_past_days: true,
            mirror_to_console: false,
        }
    }

    pub fn with_console_mirror(mut self, enabled: bool) -> Self {
        self.mirror_to_console = enabled;
        self
    }
}

#[derive(Debug)]
struct WriterState {
    last_date: Option<String>,
}

pub struct PluginFileLogger {
    opts: PluginFileLoggerOptions,
    state: Mutex<WriterState>,
}

impl PluginFileLogger {
    pub fn new(opts: PluginFileLoggerOptions) -> Result<Self, LogError> {
        ensure_log_dir(&opts.log_dir)?;
        Ok(Self {
            opts,
            state: Mutex::new(WriterState { last_date: None }),
        })
    }

    pub fn log_dir(&self) -> &Path {
        &self.opts.log_dir
    }

    pub fn log(&self, level: LogLevel, message: &str) -> Result<bool, LogError> {
        self.log_at(level, message, Utc::now(), current_log_context().as_ref())
    }

    pub fn log_with_context(
        &self,
        level: LogLevel,
        message: &str,
        ctx: Option<&LogContext>,
    ) -> Result<bool, LogError> {
        self.log_at(level, message, Utc::now(), ctx)
    }

    pub fn log_at(
        &self,
        level: LogLevel,
        message: &str,
        now: DateTime<Utc>,
        ctx: Option<&LogContext>,
    ) -> Result<bool, LogError> {
        if level < self.opts.min_level {
            return Ok(false);
        }
        let today = beijing_date_str(now);
        let stripped = BRAND_PREFIX_RE.replace(message, "");
        let deduped = deduplicate_context_trace(&stripped, ctx);
        let sanitized = sanitize_log_text(&deduped).replace("\r\n", "\n").replace('\r', "\n");
        let full_msg = format!("{}{sanitized}", format_log_context(ctx));
        let capped = cap_entry_chars(&full_msg);
        let record = format_timestamped_record(level, &capped, now);

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let rolled_over = guard.last_date.as_deref() != Some(today.as_str());
        if rolled_over {
            guard.last_date = Some(today.clone());
        }

        ensure_log_dir(&self.opts.log_dir)?;
        let file_path = self.opts.log_dir.join(format!("{LOG_FILE_PREFIX}{today}.log"));
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&file_path)?;
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600))?;
        file.write_all(record.as_bytes())?;
        if self.opts.mirror_to_console {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(record.as_bytes());
            let _ = stdout.flush();
        }
        drop(guard);

        if rolled_over {
            let _ = self.run_maintenance_at(now);
        }
        Ok(true)
    }

    /// Compress past `.log` files (both `an0.*` and legacy `ai-plugin.*`) into `.log.zst` (0o600)
    /// and prune entries older than `retention_days`.
    pub fn run_maintenance_at(&self, now: DateTime<Utc>) -> Result<MaintenanceReport, LogError> {
        ensure_log_dir(&self.opts.log_dir)?;
        let today_str = beijing_date_str(now);
        let today_date = NaiveDate::parse_from_str(&today_str, "%Y-%m-%d").unwrap_or_else(|_| {
            now.with_timezone(&Shanghai).date_naive()
        });
        let cutoff = today_date - Duration::days(self.opts.retention_days.max(1));

        let mut report = MaintenanceReport::default();
        for entry in fs::read_dir(&self.opts.log_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(caps) = ARCHIVE_NAME_RE.captures(name) else {
                continue;
            };
            let Ok(file_date) = NaiveDate::parse_from_str(&caps[1], "%Y-%m-%d") else {
                continue;
            };
            if file_date < cutoff {
                if fs::remove_file(&path).is_ok() {
                    report.pruned += 1;
                }
                continue;
            }
            let is_compressed = caps.get(2).is_some();
            if self.opts.compress_past_days && !is_compressed && file_date < today_date {
                let zst_path = PathBuf::from(format!("{}.zst", path.display()));
                compress_file_zstd(&path, &zst_path)?;
                fs::remove_file(&path)?;
                report.compressed += 1;
            }
        }
        Ok(report)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub compressed: usize,
    pub pruned: usize,
}

fn ensure_log_dir(dir: &Path) -> Result<(), LogError> {
    if !dir.exists() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn cap_entry_chars(msg: &str) -> String {
    let count = msg.chars().count();
    if count <= MAX_LOG_ENTRY_CHARS {
        return msg.to_string();
    }
    let omitted = count - MAX_LOG_ENTRY_CHARS;
    let head: String = msg.chars().take(MAX_LOG_ENTRY_CHARS).collect();
    format!("{head}\n[log entry truncated: {omitted} characters omitted]")
}

fn is_tree_continuation(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("└─") || trimmed.starts_with("├─") || trimmed.starts_with("│ ")
}

fn format_timestamped_record(level: LogLevel, message: &str, now: DateTime<Utc>) -> String {
    let prefix = format!("[{}][{}] ", beijing_time_str(now), level.tag());
    let base_indent = " ".repeat(prefix.len());
    let tree_indent = format!("{base_indent}  ");

    let mut out = String::with_capacity(message.len() + prefix.len() + 4);
    for (idx, line) in message.split('\n').enumerate() {
        if idx == 0 {
            out.push_str(&prefix);
            out.push_str(line);
        } else if is_tree_continuation(line) {
            out.push('\n');
            out.push_str(&tree_indent);
            out.push_str(line.trim_start());
        } else {
            out.push('\n');
            out.push_str(&base_indent);
            out.push_str(line);
        }
    }
    out.push('\n');
    out
}

fn compress_file_zstd(src: &Path, dst: &Path) -> Result<(), LogError> {
    let tmp = PathBuf::from(format!("{}.tmp.{}", dst.display(), std::process::id()));
    let mut input = File::open(src)?;
    let out_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let mut encoder = zstd::Encoder::new(out_file, 3)?;
    io::copy(&mut input, &mut encoder)?;
    let out_file = encoder.finish()?;
    out_file.sync_all()?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, dst)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    pub time: String,
    pub level: String,
    pub source: Option<String>,
    pub ip: Option<String>,
    pub request_id: Option<String>,
    pub message: String,
}

#[derive(Debug, Default, Clone)]
pub struct LogQuery {
    pub source: Option<String>,
    pub ip: Option<String>,
    pub request_id: Option<String>,
    pub min_level: Option<LogLevel>,
    pub grep: Option<String>,
}

impl LogQuery {
    pub fn matches(&self, record: &LogRecord) -> bool {
        if let Some(src) = &self.source
            && record.source.as_deref() != Some(src.as_str())
        {
            return false;
        }
        if let Some(ip) = &self.ip
            && record.ip.as_deref() != Some(ip.as_str())
        {
            return false;
        }
        if let Some(req) = &self.request_id {
            let needle = req.trim_start_matches('#').to_ascii_lowercase();
            let actual = record
                .request_id
                .as_deref()
                .unwrap_or("")
                .trim_start_matches('#')
                .to_ascii_lowercase();
            if !actual.contains(&needle) {
                return false;
            }
        }
        if let Some(min_lvl) = self.min_level {
            let actual_lvl = LogLevel::parse(&record.level).unwrap_or(LogLevel::Info);
            if actual_lvl < min_lvl {
                return false;
            }
        }
        if let Some(needle) = &self.grep {
            let lower = needle.to_ascii_lowercase();
            if !record.message.to_ascii_lowercase().contains(&lower) {
                return false;
            }
        }
        true
    }
}

pub fn read_log_file(path: &Path) -> Result<String, LogError> {
    let is_zst = path.extension().and_then(|e| e.to_str()) == Some("zst");
    let file = File::open(path)?;
    if is_zst {
        let mut decoder = zstd::Decoder::new(file)?;
        let mut limited = (&mut decoder).take((MAX_READ_DECOMPRESSED_BYTES + 1) as u64);
        let mut buf = Vec::new();
        limited.read_to_end(&mut buf)?;
        if buf.len() > MAX_READ_DECOMPRESSED_BYTES {
            return Err(LogError::DecompressedTooLarge);
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    } else {
        let mut limited = file.take((MAX_READ_DECOMPRESSED_BYTES + 1) as u64);
        let mut buf = Vec::new();
        limited.read_to_end(&mut buf)?;
        if buf.len() > MAX_READ_DECOMPRESSED_BYTES {
            return Err(LogError::DecompressedTooLarge);
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

pub fn parse_log_records(content: &str) -> Vec<LogRecord> {
    let mut records: Vec<LogRecord> = Vec::new();
    for line in content.lines() {
        if let Some(caps) = RECORD_HEADER_RE.captures(line) {
            let time = caps[1].to_string();
            let level = caps[2].trim().to_string();
            let rest = &caps[3];
            let (source, ip, request_id, message) = if let Some(ctx_caps) = COMPACT_CTX_RE.captures(rest) {
                let s = Some(ctx_caps[1].to_string());
                let ip = ctx_caps.get(2).map(|m| m.as_str().to_string());
                let req = ctx_caps.get(3).map(|m| m.as_str().to_string());
                (s, ip, req, ctx_caps[4].to_string())
            } else {
                (None, None, None, rest.to_string())
            };
            records.push(LogRecord { time, level, source, ip, request_id, message });
        } else if let Some(last) = records.last_mut() {
            last.message.push('\n');
            last.message.push_str(line.trim_start());
        }
    }
    records
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use tempfile::TempDir;

    #[test]
    fn writes_with_strict_permissions_and_archives_legacy_and_current_logs() {
        let dir = TempDir::new().unwrap();
        let log_dir = dir.path().join("logs");
        let logger = PluginFileLogger::new(PluginFileLoggerOptions {
            log_dir: log_dir.clone(),
            min_level: LogLevel::Debug,
            retention_days: 180,
            compress_past_days: true,
            mirror_to_console: false,
        })
        .unwrap();

        let day1 = Utc.with_ymd_and_hms(2026, 12, 30, 16, 30, 0).unwrap(); // 2026-12-31 00:30 CST
        let ctx = LogContext::new("mobile_client", "203.0.113.5", "mobile-req123").unwrap();
        assert!(
            logger
                .log_at(
                    LogLevel::Info,
                    "[AN0] [request=mobile-req123/chat] Token: 入100 出50\n└─ subline",
                    day1,
                    Some(&ctx),
                )
                .unwrap()
        );

        let today_file = log_dir.join("an0.2026-12-31.log");
        assert!(today_file.exists());
        assert_eq!(fs::metadata(&log_dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&today_file).unwrap().permissions().mode() & 0o777, 0o600);

        let raw = read_log_file(&today_file).unwrap();
        let parsed = parse_log_records(&raw);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].source.as_deref(), Some("mobile"));
        assert_eq!(parsed[0].ip.as_deref(), Some("203.0.113.5"));
        assert_eq!(parsed[0].request_id.as_deref(), Some("#req123"));
        assert!(parsed[0].message.contains("[chat] Token: 入100 出50"));
        assert!(parsed[0].message.contains("└─ subline"));

        // Create legacy and old logs to test compression + 180d retention
        fs::write(log_dir.join("ai-plugin.2026-12-30.log"), "legacy log line\n").unwrap();
        fs::write(log_dir.join("an0.2025-01-01.log.zst"), b"stale").unwrap();
        let report = logger.run_maintenance_at(day1).unwrap();
        assert_eq!(report.compressed, 1);
        assert_eq!(report.pruned, 1);
        assert!(!log_dir.join("ai-plugin.2026-12-30.log").exists());
        let zst = log_dir.join("ai-plugin.2026-12-30.log.zst");
        assert!(zst.exists());
        assert_eq!(fs::metadata(&zst).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(read_log_file(&zst).unwrap(), "legacy log line\n");
    }
}
