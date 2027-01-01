use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use an0_observability::sanitize_log_text;
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::file_access::normalize_lexically;
use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};

const MAX_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_READ_CHARS: usize = 30_000;
const FORBIDDEN_SEGMENTS: &[&str] = &["__proto__", "constructor", "prototype"];
const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

const HARD_SENSITIVE_PREFIXES: &[&str] = &["/etc/shadow", "/etc/gshadow", "/etc/sudoers", "/root/.ssh", "/proc", "/sys"];
const HARD_SENSITIVE_DIRS: &[&str] = &[".ssh", ".aws", ".gnupg", ".kube", "mobile_client_db"];
const HARD_SENSITIVE_EXTENSIONS: &[&str] = &["pem", "key", "p12", "pfx", "jks", "kdbx", "db", "sqlite", "sqlite3", "db-wal", "db-shm"];
const HARD_SENSITIVE_FILENAMES: &[&str] = &[".env", ".git-credentials", ".netrc", ".npmrc", ".pypirc", "id_rsa", "id_ed25519", "id_ecdsa", "credentials.json", "secrets.json", "secrets.yaml", "secrets.yml"];

fn is_hard_sensitive_config_path(path: &Path) -> bool {
    let normalized = normalize_lexically(path);
    let raw = normalized.to_string_lossy().replace('\\', "/");
    let lower = raw.to_ascii_lowercase();
    for prefix in HARD_SENSITIVE_PREFIXES {
        if lower == *prefix || lower.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }
    let segments: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    if segments.iter().any(|s| HARD_SENSITIVE_DIRS.contains(s)) {
        return true;
    }
    let base = segments.last().copied().unwrap_or("");
    if HARD_SENSITIVE_FILENAMES.contains(&base) {
        return true;
    }
    if (base == ".env" || base.starts_with(".env."))
        && !matches!(base, ".env.example" | ".env.sample" | ".env.template")
    {
        return true;
    }
    if let Some(ext) = Path::new(base).extension().and_then(|s| s.to_str())
        && HARD_SENSITIVE_EXTENSIONS.contains(&ext)
    {
        return true;
    }
    false
}

fn is_secret_key_name(key: &str) -> bool {
    let k = key.trim().to_ascii_lowercase().replace('-', "_");
    if k.is_empty() {
        return false;
    }
    matches!(
        k.as_str(),
        "api_key"
            | "apikey"
            | "access_key"
            | "access_key_hash"
            | "secret"
            | "secret_key"
            | "client_secret"
            | "app_secret"
            | "webhook_secret"
            | "private_key"
            | "password"
            | "passwd"
            | "passphrase"
            | "token"
            | "access_token"
            | "refresh_token"
            | "bot_token"
            | "bearer"
            | "authorization"
            | "cookie"
            | "weather_api_key"
            | "openweathermap_api_key"
    ) || k.ends_with("_api_key")
        || k.ends_with("_secret")
        || k.ends_with("_token")
        || k.ends_with("_password")
        || k.ends_with("_private_key")
}

fn redact_secret_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_secret_key_name(k) {
                    if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) {
                        out.insert(k.clone(), v.clone());
                    } else {
                        out.insert(k.clone(), Value::String(REDACTED_PLACEHOLDER.to_string()));
                    }
                } else {
                    out.insert(k.clone(), redact_secret_value(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(redact_secret_value).collect()),
        Value::String(s) => Value::String(sanitize_log_text(s)),
        other => other.clone(),
    }
}

fn redact_raw_config_text(content: &str) -> String {
    let mut lines = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            lines.push(sanitize_log_text(line));
            continue;
        }
        if let Some(colon) = line.find(':') {
            let lhs = &line[..colon];
            let raw_key = lhs.trim().trim_start_matches('-').trim().trim_matches(['"', '\'']);
            let rhs = line[colon + 1..].trim();
            if is_secret_key_name(raw_key) && !rhs.is_empty() && rhs != "\"\"" && rhs != "''" && rhs != "null" {
                lines.push(format!("{lhs}: \"{REDACTED_PLACEHOLDER}\""));
                continue;
            }
        }
        lines.push(sanitize_log_text(line));
    }
    lines.join("\n")
}

fn path_targets_secret(segments: &[PathSegment]) -> bool {
    segments.iter().any(|seg| match seg {
        PathSegment::Key(k) => is_secret_key_name(k),
        PathSegment::Index(_) => false,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathSegment {
    Key(String),
    Index(usize),
}

fn parse_key_path(raw: &str) -> Result<Vec<PathSegment>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut segments = Vec::new();
    if let Some(rest) = trimmed.strip_prefix('/') {
        for part in rest.split('/') {
            let decoded = part.replace("~1", "/").replace("~0", "~");
            if FORBIDDEN_SEGMENTS.contains(&decoded.as_str()) {
                return Err(format!("禁止访问受保护的原型链键名：{decoded}"));
            }
            if let Ok(idx) = decoded.parse::<usize>() {
                segments.push(PathSegment::Index(idx));
            } else {
                segments.push(PathSegment::Key(decoded));
            }
        }
        return Ok(segments);
    }

    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '.' {
            i += 1;
            continue;
        }
        if chars[i] == '[' {
            i += 1;
            if i < chars.len() && (chars[i] == '"' || chars[i] == '\'') {
                let q = chars[i];
                i += 1;
                let mut key = String::new();
                while i < chars.len() && chars[i] != q {
                    key.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() && chars[i] == q {
                    i += 1;
                }
                if i < chars.len() && chars[i] == ']' {
                    i += 1;
                }
                if FORBIDDEN_SEGMENTS.contains(&key.as_str()) {
                    return Err(format!("禁止访问受保护的原型链键名：{key}"));
                }
                segments.push(PathSegment::Key(key));
            } else {
                let mut num = String::new();
                while i < chars.len() && chars[i] != ']' {
                    num.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() && chars[i] == ']' {
                    i += 1;
                }
                let trimmed_num = num.trim();
                if let Ok(idx) = trimmed_num.parse::<usize>() {
                    segments.push(PathSegment::Index(idx));
                } else {
                    if FORBIDDEN_SEGMENTS.contains(&trimmed_num) {
                        return Err(format!("禁止访问受保护的原型链键名：{trimmed_num}"));
                    }
                    segments.push(PathSegment::Key(trimmed_num.to_string()));
                }
            }
        } else {
            let mut key = String::new();
            while i < chars.len() && chars[i] != '.' && chars[i] != '[' {
                key.push(chars[i]);
                i += 1;
            }
            if !key.is_empty() {
                if FORBIDDEN_SEGMENTS.contains(&key.as_str()) {
                    return Err(format!("禁止访问受保护的原型链键名：{key}"));
                }
                segments.push(PathSegment::Key(key));
            }
        }
    }
    Ok(segments)
}

fn infer_format(path: &Path, requested: &str) -> &'static str {
    match requested {
        "json" => "json",
        "yaml" => "yaml",
        _ => {
            if path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
            {
                "json"
            } else {
                "yaml"
            }
        }
    }
}

fn get_value_at<'a>(root: &'a Value, segments: &[PathSegment]) -> Option<&'a Value> {
    let mut cur = root;
    for seg in segments {
        match (cur, seg) {
            (Value::Object(map), PathSegment::Key(k)) => cur = map.get(k)?,
            (Value::Object(map), PathSegment::Index(idx)) => cur = map.get(&idx.to_string())?,
            (Value::Array(arr), PathSegment::Index(idx)) => cur = arr.get(*idx)?,
            (Value::Array(arr), PathSegment::Key(k)) => {
                let idx = k.parse::<usize>().ok()?;
                cur = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn set_value_at(
    root: &mut Value,
    segments: &[PathSegment],
    value: Value,
    create_missing: bool,
) -> Result<(), String> {
    if segments.is_empty() {
        *root = value;
        return Ok(());
    }
    let mut cur = root;
    for idx in 0..segments.len() - 1 {
        let seg = &segments[idx];
        let next = &segments[idx + 1];
        let make_default = || match next {
            PathSegment::Index(_) => Value::Array(Vec::new()),
            PathSegment::Key(_) => Value::Object(Map::new()),
        };
        match (cur, seg) {
            (Value::Object(map), PathSegment::Key(k)) => {
                if !map.contains_key(k) {
                    if !create_missing {
                        return Err(format!("路径不存在：{k}"));
                    }
                    map.insert(k.clone(), make_default());
                }
                cur = map.get_mut(k).ok_or_else(|| format!("路径不存在：{k}"))?;
            }
            (Value::Object(map), PathSegment::Index(i)) => {
                let k = i.to_string();
                if !map.contains_key(&k) {
                    if !create_missing {
                        return Err(format!("路径不存在：{k}"));
                    }
                    map.insert(k.clone(), make_default());
                }
                cur = map.get_mut(&k).ok_or_else(|| format!("路径不存在：{k}"))?;
            }
            (Value::Array(arr), PathSegment::Index(i)) => {
                if *i >= arr.len() {
                    if !create_missing {
                        return Err(format!("数组下标越界：{i}"));
                    }
                    arr.resize(*i + 1, Value::Null);
                    arr[*i] = make_default();
                }
                cur = &mut arr[*i];
            }
            _ => return Err("路径不是可写容器".into()),
        }
    }

    match (cur, &segments[segments.len() - 1]) {
        (Value::Object(map), PathSegment::Key(k)) => {
            map.insert(k.clone(), value);
            Ok(())
        }
        (Value::Object(map), PathSegment::Index(i)) => {
            map.insert(i.to_string(), value);
            Ok(())
        }
        (Value::Array(arr), PathSegment::Index(i)) => {
            if *i < arr.len() {
                arr[*i] = value;
            } else if create_missing {
                arr.resize(*i + 1, Value::Null);
                arr[*i] = value;
            } else {
                return Err(format!("数组下标越界：{i}"));
            }
            Ok(())
        }
        _ => Err("目标父节点不是可写容器".into()),
    }
}

fn delete_value_at(root: &mut Value, segments: &[PathSegment]) -> Result<bool, String> {
    if segments.is_empty() {
        return Err("不能删除配置根节点".into());
    }
    let mut cur = root;
    for seg in &segments[..segments.len() - 1] {
        match (cur, seg) {
            (Value::Object(map), PathSegment::Key(k)) => {
                let Some(next) = map.get_mut(k) else {
                    return Ok(false);
                };
                cur = next;
            }
            (Value::Object(map), PathSegment::Index(i)) => {
                let Some(next) = map.get_mut(&i.to_string()) else {
                    return Ok(false);
                };
                cur = next;
            }
            (Value::Array(arr), PathSegment::Index(i)) => {
                let Some(next) = arr.get_mut(*i) else {
                    return Ok(false);
                };
                cur = next;
            }
            _ => return Ok(false),
        }
    }
    match (cur, &segments[segments.len() - 1]) {
        (Value::Object(map), PathSegment::Key(k)) => Ok(map.remove(k).is_some()),
        (Value::Object(map), PathSegment::Index(i)) => Ok(map.remove(&i.to_string()).is_some()),
        (Value::Array(arr), PathSegment::Index(i)) => {
            if *i < arr.len() {
                arr.remove(*i);
                Ok(true)
            } else {
                Ok(false)
            }
        }
        _ => Ok(false),
    }
}

fn apply_update(
    root: &mut Value,
    segments: &[PathSegment],
    operation: &str,
    value: Option<Value>,
    create_missing: bool,
) -> Result<(Option<Value>, Option<Value>, bool), String> {
    let before = get_value_at(root, segments).cloned();
    match operation {
        "set" => {
            let v = value.ok_or_else(|| "set 操作缺少 value".to_string())?;
            if before.as_ref() == Some(&v) {
                return Ok((before.clone(), before, false));
            }
            set_value_at(root, segments, v.clone(), create_missing)?;
            Ok((before, Some(v), true))
        }
        "delete" => {
            let changed = delete_value_at(root, segments)?;
            Ok((before, None, changed))
        }
        "append" => {
            let v = value.ok_or_else(|| "append 操作缺少 value".to_string())?;
            match before.clone() {
                None if create_missing => {
                    let arr = Value::Array(vec![v]);
                    set_value_at(root, segments, arr.clone(), true)?;
                    Ok((None, Some(arr), true))
                }
                Some(Value::Array(mut arr)) => {
                    if arr.iter().any(|item| item == &v) {
                        return Ok((Some(Value::Array(arr.clone())), Some(Value::Array(arr)), false));
                    }
                    arr.push(v);
                    let after = Value::Array(arr);
                    set_value_at(root, segments, after.clone(), false)?;
                    Ok((before, Some(after), true))
                }
                _ => Err("目标路径不是数组，无法执行 append".into()),
            }
        }
        "remove" => {
            let v = value.ok_or_else(|| "remove 操作缺少 value".to_string())?;
            match before.clone() {
                Some(Value::Array(arr)) => {
                    let filtered: Vec<Value> = arr.into_iter().filter(|item| item != &v).collect();
                    let before_len = before
                        .as_ref()
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0);
                    if filtered.len() == before_len {
                        return Ok((before.clone(), before, false));
                    }
                    let after = Value::Array(filtered);
                    set_value_at(root, segments, after.clone(), false)?;
                    Ok((before, Some(after), true))
                }
                _ => Err("目标路径不是数组，无法执行 remove".into()),
            }
        }
        _ => Err("update 操作需要 operation=set/append/remove/delete".into()),
    }
}

fn parse_config_str(content: &str, format: &str) -> Result<Value, String> {
    if format == "json" {
        serde_json::from_str::<Value>(content).map_err(|e| format!("JSON 解析失败: {e}"))
    } else {
        serde_yaml_ng::from_str::<Value>(content).map_err(|e| format!("YAML 解析失败: {e}"))
    }
}

fn serialize_config_str(root: &Value, format: &str) -> Result<String, String> {
    if format == "json" {
        let mut s =
            serde_json::to_string_pretty(root).map_err(|e| format!("JSON 序列化失败: {e}"))?;
        s.push('\n');
        Ok(s)
    } else {
        serde_yaml_ng::to_string(root).map_err(|e| format!("YAML 序列化失败: {e}"))
    }
}

fn atomic_write_with_backup(
    real_path: &Path,
    content: &str,
    mode: u32,
    make_backup: bool,
) -> io::Result<Option<PathBuf>> {
    let backup = if make_backup {
        let stamp = Utc::now().format("%Y-%m-%dT%H-%M-%S-%3fZ");
        let bpath = PathBuf::from(format!("{}.bak.{stamp}", real_path.display()));
        fs::copy(real_path, &bpath)?;
        Some(bpath)
    } else {
        None
    };
    let parent = real_path.parent().unwrap_or_else(|| Path::new("."));
    let fname = real_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config");
    let tmp = parent.join(format!(".{fname}.tmp-{}", Uuid::new_v4().simple()));
    let res = (|| -> io::Result<()> {
        fs::write(&tmp, content.as_bytes())?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, real_path)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(backup)
}

fn format_preview(val: &Value) -> String {
    let s = if let Some(raw) = val.as_str() {
        raw.to_string()
    } else {
        serde_json::to_string_pretty(val).unwrap_or_default()
    };
    if s.chars().count() > 12_000 {
        let head: String = s.chars().take(12_000).collect();
        format!("{head}\n…（已截断，共 {} 字符）", s.chars().count())
    } else {
        s
    }
}

pub struct ConfigManageTool;

#[async_trait]
impl Tool for ConfigManageTool {
    fn name(&self) -> &'static str {
        "config_manage"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn is_concurrency_safe(&self, args: &Value) -> bool {
        matches!(
            args.get("action")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref(),
            Some("get" | "list" | "read" | "inspect")
        )
    }

    fn description(&self) -> &'static str {
        "结构化读取、查询、校验或原子更新服务器 YAML/JSON 配置文件。支持点路径与 RFC 6901 JSON Pointer，自动备份并写后重新解析校验。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "config_manage",
                "description": "安全管理 YAML/JSON 配置文件，优先替代 sed/Python 文本编辑。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["read", "get", "validate", "update"], "description": "操作类型" },
                        "path": { "type": "string", "description": "配置文件绝对路径或相对工作区路径" },
                        "format": { "type": "string", "enum": ["auto", "yaml", "json"], "description": "文件格式，默认 auto" },
                        "key_path": { "type": "string", "description": "配置路径（支持 a.b[0].c 或 /a/b/0/c）" },
                        "operation": { "type": "string", "enum": ["set", "append", "remove", "delete"], "description": "action=update 时的更新动作" },
                        "value": { "description": "set/append/remove 的 JSON 值" },
                        "create_missing": { "type": "boolean", "description": "路径不存在时是否创建，默认 false" },
                        "backup": { "type": "boolean", "description": "更新前是否创建时间戳备份，默认 true" }
                    },
                    "required": ["action", "path"]
                }
            }
        })
    }

    fn validate_args(&self, args: &Value) -> bool {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("").trim();
        let path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
        if !matches!(action, "read" | "get" | "validate" | "update") || path.is_empty() {
            return false;
        }
        if matches!(action, "get" | "update")
            && args
                .get("key_path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .is_empty()
        {
            return false;
        }
        if action == "update" {
            let op = args.get("operation").and_then(Value::as_str).unwrap_or("");
            if !matches!(op, "set" | "append" | "remove" | "delete") {
                return false;
            }
            if op != "delete" && args.get("value").is_none() {
                return false;
            }
        }
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let req_format = args
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let key_path = args
            .get("key_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let operation = args
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let value = args.get("value").cloned();
        let create_missing = args
            .get("create_missing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let backup = args.get("backup").and_then(Value::as_bool).unwrap_or(true);
        let base_dir = ctx.paths.workspace_dir.clone();

        let out = tokio::task::spawn_blocking(move || -> Value {
            let requested = {
                let p = Path::new(&raw_path);
                if p.is_absolute() {
                    normalize_lexically(p)
                } else {
                    normalize_lexically(&base_dir.join(p))
                }
            };
            let meta = match fs::metadata(&requested) {
                Ok(m) => m,
                Err(e) => return json!({ "ok": false, "error": format!("无法访问配置文件: {e}"), "recoverable": true }),
            };
            if !meta.is_file() {
                return json!({ "ok": false, "error": "目标不是普通文件", "recoverable": true });
            }
            if meta.len() > MAX_CONFIG_BYTES {
                return json!({ "ok": false, "error": format!("配置文件超过 {MAX_CONFIG_BYTES} 字节安全上限") });
            }
            let real_path = match fs::canonicalize(&requested) {
                Ok(p) => p,
                Err(e) => return json!({ "ok": false, "error": format!("无法解析真实路径: {e}") }),
            };
            if is_hard_sensitive_config_path(&requested) || is_hard_sensitive_config_path(&real_path) {
                return json!({
                    "ok": false,
                    "error": "安全拦截：禁止通过 config_manage 访问敏感凭据、私钥或数据库文件。",
                    "recoverable": false
                });
            }
            let format = infer_format(&real_path, &req_format);
            let content = match fs::read_to_string(&real_path) {
                Ok(c) => c,
                Err(e) => return json!({ "ok": false, "error": format!("读取配置失败: {e}") }),
            };
            let mut root = match parse_config_str(&content, format) {
                Ok(v) => v,
                Err(e) => return json!({ "ok": false, "error": e }),
            };

            if action == "validate" {
                return json!({
                    "ok": true,
                    "action": "validate",
                    "path": real_path.to_string_lossy(),
                    "format": format,
                    "verified": true,
                    "summary": format!("{} 语法校验通过", format.to_ascii_uppercase())
                });
            }
            if action == "read" {
                let safe_content = redact_raw_config_text(&content);
                let total = safe_content.chars().count();
                let truncated = total > MAX_READ_CHARS;
                let text = if truncated {
                    let head: String = safe_content.chars().take(MAX_READ_CHARS).collect();
                    format!("{head}\n…（已截断，共 {total} 字符）")
                } else {
                    safe_content
                };
                return json!({
                    "ok": true,
                    "action": "read",
                    "path": real_path.to_string_lossy(),
                    "format": format,
                    "verified": true,
                    "truncated": truncated,
                    "content": text,
                    "summary": format!("已读取配置文件（敏感字段已脱敏），共 {total} 字符")
                });
            }

            let segments = match parse_key_path(&key_path) {
                Ok(s) if !s.is_empty() => s,
                Ok(_) => return json!({ "ok": false, "error": format!("{action} 操作需要 key_path。"), "recoverable": true }),
                Err(e) => return json!({ "ok": false, "error": e, "recoverable": true }),
            };

            if action == "get" {
                if path_targets_secret(&segments) {
                    return json!({
                        "ok": false,
                        "error": format!("安全拦截：禁止通过 config_manage 直接读取敏感密钥字段（{key_path}）。"),
                        "recoverable": false
                    });
                }
                let Some(found) = get_value_at(&root, &segments) else {
                    return json!({ "ok": false, "error": format!("配置路径不存在：{key_path}"), "recoverable": true });
                };
                let safe_val = redact_secret_value(found);
                return json!({
                    "ok": true,
                    "action": "get",
                    "path": real_path.to_string_lossy(),
                    "format": format,
                    "keyPath": key_path,
                    "value": safe_val,
                    "verified": true,
                    "summary": format!("已读取配置路径 {key_path}")
                });
            }

            let (before, after, changed) = match apply_update(
                &mut root,
                &segments,
                &operation,
                value,
                create_missing,
            ) {
                Ok(res) => res,
                Err(e) => return json!({ "ok": false, "error": e, "recoverable": true }),
            };
            let is_secret_target = path_targets_secret(&segments);
            let safe_preview = |opt: Option<Value>| -> Value {
                match opt {
                    None => Value::Null,
                    Some(v) if is_secret_target => {
                        if v.is_null() { Value::Null } else { Value::String(REDACTED_PLACEHOLDER.to_string()) }
                    }
                    Some(v) => redact_secret_value(&v),
                }
            };
            if !changed {
                return json!({
                    "ok": true,
                    "action": "update",
                    "operation": operation,
                    "path": real_path.to_string_lossy(),
                    "format": format,
                    "keyPath": key_path,
                    "changed": false,
                    "verified": true,
                    "before": safe_preview(before),
                    "after": safe_preview(after),
                    "summary": "目标配置已经是期望状态，无需写入"
                });
            }

            let next_content = match serialize_config_str(&root, format) {
                Ok(s) => s,
                Err(e) => return json!({ "ok": false, "error": e }),
            };
            if let Err(e) = parse_config_str(&next_content, format) {
                return json!({ "ok": false, "error": format!("写入前预解析失败: {e}") });
            }
            let backup_path = match atomic_write_with_backup(
                &real_path,
                &next_content,
                meta.permissions().mode(),
                backup,
            ) {
                Ok(b) => b,
                Err(e) => return json!({ "ok": false, "error": format!("原子写入失败: {e}") }),
            };

            // Post-write re-parse & value equality verification
            let verified_res = fs::read_to_string(&real_path)
                .map_err(|e| e.to_string())
                .and_then(|s| parse_config_str(&s, format));
            let verified_val = match verified_res {
                Ok(vroot) => get_value_at(&vroot, &segments).cloned(),
                Err(e) => return json!({ "ok": false, "verified": false, "error": format!("写后回读解析失败: {e}") }),
            };
            let verified = if operation == "delete" {
                verified_val.is_none()
            } else {
                verified_val == after
            };
            if !verified {
                return json!({ "ok": false, "verified": false, "error": "写入后目标值校验失败" });
            }

            json!({
                "ok": true,
                "action": "update",
                "operation": operation,
                "path": real_path.to_string_lossy(),
                "format": format,
                "keyPath": key_path,
                "changed": true,
                "verified": true,
                "backupPath": backup_path.map(|p| p.to_string_lossy().into_owned()),
                "before": safe_preview(before),
                "after": safe_preview(verified_val),
                "summary": format!("已原子更新 {key_path}，并通过重新解析与目标值校验")
            })
        })
        .await
        .map_err(|e| ToolError::Failed(format!("配置管理工具异常: {e}")))?;

        Ok(ToolRawResult::Json(out))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【结构化配置操作失败】\n{}\n【结构化配置结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        let action = v.get("action").and_then(Value::as_str).unwrap_or("");
        let op = v.get("operation").and_then(Value::as_str).unwrap_or("");
        let op_str = if op.is_empty() {
            action.to_string()
        } else {
            format!("{action}/{op}")
        };
        let path = v.get("path").and_then(Value::as_str).unwrap_or("");
        let verified = v.get("verified").and_then(Value::as_bool) == Some(true);
        let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
        let mut out = format!(
            "\n\n【结构化配置结果】\n操作: {op_str}\n文件: {path}\n状态: 成功\n校验: {}\n说明: {summary}",
            if verified { "通过" } else { "未通过" }
        );
        if let Some(kp) = v.get("keyPath").and_then(Value::as_str) {
            out.push_str(&format!("\n配置路径: {kp}"));
        }
        if let Some(val) = v.get("value") {
            out.push_str(&format!("\n值:\n{}", format_preview(val)));
        }
        if let Some(b) = v.get("before") && !b.is_null() {
            out.push_str(&format!("\n修改前:\n{}", format_preview(b)));
        }
        if let Some(a) = v.get("after") && !a.is_null() {
            out.push_str(&format!("\n修改后:\n{}", format_preview(a)));
        }
        if let Some(bp) = v.get("backupPath").and_then(Value::as_str) {
            out.push_str(&format!("\n备份: {bp}"));
        }
        if let Some(c) = v.get("content").and_then(Value::as_str) {
            out.push_str(&format!("\n内容:\n{c}"));
        }
        out.push_str("\n【结构化配置结果结束】\n");
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn blocks_sensitive_files_and_redacts_secret_keys() {
        assert!(is_hard_sensitive_config_path(Path::new("/root/.env")));
        assert!(is_hard_sensitive_config_path(Path::new("/root/.ssh/id_ed25519")));
        assert!(is_hard_sensitive_config_path(Path::new("/root/AN0/data/mobile_client_db/account.db")));
        assert!(!is_hard_sensitive_config_path(Path::new("/root/AN0/config/models_config.yaml")));

        let raw = "providers:\n  - id: p1\n    api_key: sk-secret-1234567890abcdef\n    base_url: https://example.com\n";
        let safe = redact_raw_config_text(raw);
        assert!(!safe.contains("sk-secret-1234567890abcdef"));
        assert!(safe.contains("[REDACTED]"));
        assert!(safe.contains("https://example.com"));

        let obj = json!({
            "providers": [{
                "id": "p1",
                "api_key": "sk-secret-value",
                "nested": { "client_secret": "s3cr3t", "ok": 42 }
            }]
        });
        let redacted = redact_secret_value(&obj);
        assert_eq!(redacted["providers"][0]["api_key"], "[REDACTED]");
        assert_eq!(redacted["providers"][0]["nested"]["client_secret"], "[REDACTED]");
        assert_eq!(redacted["providers"][0]["nested"]["ok"], 42);
    }
}
