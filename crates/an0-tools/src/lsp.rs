//! Phase V3-2.3: Lightweight On-Demand Stdio LSP Client (`LspManager`) & `code_intel` Tool.
//!
//! Lazily spawns host-installed language servers (`rust-analyzer`, `kotlin-language-server`,
//! `typescript-language-server`, `pyright-langserver`) on demand over JSON-RPC 2.0 stdio,
//! caches open documents with live disk change sync, and automatically reaps idle servers
//! after `idle_ttl` (default 10 minutes) so zero background memory is wasted when idle.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use url::Url;

use crate::file_access::{
    PathCheckOptions, check_path_allowed, remember_resolved_path, resolve_path_input,
};
use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};

/// Default idle timeout before an unused LSP subprocess is gracefully shut down (10 minutes).
pub const DEFAULT_LSP_IDLE_TTL: Duration = Duration::from_secs(600);
const LSP_INIT_TIMEOUT: Duration = Duration::from_secs(20);
const LSP_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const LSP_PUBLISH_DIAG_WAIT: Duration = Duration::from_millis(1800);
const MAX_LSP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LspLanguage {
    Rust,
    Kotlin,
    TypeScript,
    Python,
}

impl LspLanguage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Kotlin => "kotlin",
            Self::TypeScript => "typescript",
            Self::Python => "python",
        }
    }

    pub fn default_binary(self) -> &'static str {
        match self {
            Self::Rust => "rust-analyzer",
            Self::Kotlin => "kotlin-language-server",
            Self::TypeScript => "typescript-language-server",
            Self::Python => "pyright-langserver",
        }
    }

    pub fn default_args(self) -> &'static [&'static str] {
        match self {
            Self::Rust | Self::Kotlin => &[],
            Self::TypeScript | Self::Python => &["--stdio"],
        }
    }

    pub fn root_markers(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &["Cargo.toml"],
            Self::Kotlin => &[
                "settings.gradle.kts",
                "settings.gradle",
                "build.gradle.kts",
                "build.gradle",
            ],
            Self::TypeScript => &["tsconfig.json", "jsconfig.json", "package.json"],
            Self::Python => &["pyproject.toml", "pyrightconfig.json", "setup.py"],
        }
    }

    pub fn all() -> &'static [Self] {
        &[Self::Rust, Self::Kotlin, Self::TypeScript, Self::Python]
    }

    pub fn detect_from_path(path: &Path) -> Option<(Self, &'static str)> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some((Self::Rust, "rust")),
            "kt" | "kts" => Some((Self::Kotlin, "kotlin")),
            "ts" => Some((Self::TypeScript, "typescript")),
            "tsx" => Some((Self::TypeScript, "typescriptreact")),
            "js" | "mjs" | "cjs" => Some((Self::TypeScript, "javascript")),
            "jsx" => Some((Self::TypeScript, "javascriptreact")),
            "py" => Some((Self::Python, "python")),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LspServerOverride {
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LspDiagnosticItem {
    pub severity: String,
    pub line: u64,
    pub character: u64,
    pub end_line: u64,
    pub end_character: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LspStatusEntry {
    pub language: String,
    pub server_binary: String,
    pub available: bool,
    pub active_sessions: usize,
}

fn find_binary_in_path(binary: &str) -> Option<PathBuf> {
    let candidate = Path::new(binary);
    if candidate.is_absolute() || binary.contains(std::path::MAIN_SEPARATOR) {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(binary);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

fn detect_project_root(file_path: &Path, lang: LspLanguage, fallback_root: &Path) -> PathBuf {
    let start_dir = if file_path.is_dir() {
        file_path
    } else {
        file_path.parent().unwrap_or(fallback_root)
    };
    let mut cur = Some(start_dir);
    let mut best: Option<PathBuf> = None;
    while let Some(dir) = cur {
        if lang.root_markers().iter().any(|m| dir.join(m).exists()) {
            best = Some(dir.to_path_buf());
            // For Cargo workspaces, prefer the outermost Cargo.toml within fallback_root
            if lang != LspLanguage::Rust || dir == fallback_root {
                break;
            }
        }
        if dir == fallback_root {
            break;
        }
        cur = dir.parent();
    }
    best.unwrap_or_else(|| fallback_root.to_path_buf())
}

fn path_to_file_uri(path: &Path) -> Result<String, String> {
    Url::from_file_path(path)
        .map(|u| u.to_string())
        .map_err(|()| format!("无法将路径转换为 file:// URI: {}", path.display()))
}

fn file_uri_to_display(uri: &str, workspace_root: &Path) -> String {
    if let Ok(parsed) = Url::parse(uri)
        && parsed.scheme() == "file"
        && let Ok(p) = parsed.to_file_path()
    {
        if let Ok(rel) = p.strip_prefix(workspace_root) {
            return rel.to_string_lossy().replace('\\', "/");
        }
        return p.to_string_lossy().to_string();
    }
    uri.to_string()
}

async fn write_lsp_message(stdin: &mut ChildStdin, payload: &Value) -> Result<(), String> {
    let body = serde_json::to_vec(payload)
        .map_err(|e| format!("序列化 LSP JSON-RPC 消息失败: {e}"))?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    stdin
        .write_all(header.as_bytes())
        .await
        .map_err(|e| format!("写入 LSP 请求头失败: {e}"))?;
    stdin
        .write_all(&body)
        .await
        .map_err(|e| format!("写入 LSP 请求体失败: {e}"))?;
    stdin
        .flush()
        .await
        .map_err(|e| format!("刷新 LSP 管道失败: {e}"))?;
    Ok(())
}

async fn read_lsp_message<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Value>, String> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();
    loop {
        header_line.clear();
        let n = reader
            .read_line(&mut header_line)
            .await
            .map_err(|e| format!("读取 LSP 响应头失败: {e}"))?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
            && let Ok(len) = v.trim().parse::<usize>()
        {
            content_length = Some(len);
        }
    }
    let len = content_length.ok_or_else(|| "LSP 消息缺少 Content-Length".to_string())?;
    if len == 0 || len > MAX_LSP_MESSAGE_BYTES {
        return Err(format!("LSP 消息大小非法 ({len} 字节)"));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|e| format!("读取 LSP 响应体失败: {e}"))?;
    let val: Value = serde_json::from_slice(&buf)
        .map_err(|e| format!("解析 LSP JSON 失败: {e}"))?;
    Ok(Some(val))
}

fn parse_lsp_diagnostics(arr: &[Value]) -> Vec<LspDiagnosticItem> {
    arr.iter()
        .map(|d| {
            let sev = match d.get("severity").and_then(Value::as_u64).unwrap_or(1) {
                1 => "error",
                2 => "warning",
                3 => "info",
                _ => "hint",
            }
            .to_string();
            let start_line = d
                .pointer("/range/start/line")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            let start_char = d
                .pointer("/range/start/character")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            let end_line = d
                .pointer("/range/end/line")
                .and_then(Value::as_u64)
                .unwrap_or(start_line.saturating_sub(1))
                + 1;
            let end_char = d
                .pointer("/range/end/character")
                .and_then(Value::as_u64)
                .unwrap_or(start_char.saturating_sub(1))
                + 1;
            let code = d.get("code").and_then(|c| match c {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
            let source = d
                .get("source")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let message = d
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            LspDiagnosticItem {
                severity: sev,
                line: start_line,
                character: start_char,
                end_line,
                end_character: end_char,
                code,
                source,
                message,
            }
        })
        .collect()
}

pub struct LspClient {
    language: LspLanguage,
    root_dir: PathBuf,
    writer: Arc<tokio::sync::Mutex<ChildStdin>>,
    child: Arc<tokio::sync::Mutex<Option<Child>>>,
    pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    diagnostics: Arc<DashMap<String, Vec<LspDiagnosticItem>>>,
    diag_notify: Arc<Notify>,
    open_docs: tokio::sync::Mutex<HashMap<String, (i32, String)>>,
    next_id: AtomicU64,
    supports_pull_diagnostics: AtomicBool,
    alive: Arc<AtomicBool>,
    last_used: Mutex<Instant>,
}

impl LspClient {
    async fn spawn_and_initialize(
        language: LspLanguage,
        program: &str,
        args: &[String],
        root_dir: PathBuf,
    ) -> Result<Arc<Self>, String> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&root_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动语言服务器 `{program}` 失败: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "无法获取 LSP stdin 管道".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "无法获取 LSP stdout 管道".to_string())?;

        let writer = Arc::new(tokio::sync::Mutex::new(stdin));
        let pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, String>>>> =
            Arc::new(DashMap::new());
        let diagnostics: Arc<DashMap<String, Vec<LspDiagnosticItem>>> = Arc::new(DashMap::new());
        let diag_notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));

        let client = Arc::new(Self {
            language,
            root_dir: root_dir.clone(),
            writer: Arc::clone(&writer),
            child: Arc::new(tokio::sync::Mutex::new(Some(child))),
            pending: Arc::clone(&pending),
            diagnostics: Arc::clone(&diagnostics),
            diag_notify: Arc::clone(&diag_notify),
            open_docs: tokio::sync::Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            supports_pull_diagnostics: AtomicBool::new(false),
            alive: Arc::clone(&alive),
            last_used: Mutex::new(Instant::now()),
        });

        // Background stdout reader task
        let r_writer = Arc::clone(&writer);
        let r_pending = Arc::clone(&pending);
        let r_diag = Arc::clone(&diagnostics);
        let r_notify = Arc::clone(&diag_notify);
        let r_alive = Arc::clone(&alive);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_lsp_message(&mut reader).await {
                let has_method = msg.get("method").and_then(Value::as_str);
                let has_id = msg.get("id");
                if let (Some(method), Some(id_val)) = (has_method, has_id) {
                    // Server-to-client request: reply null immediately so strict LSPs never stall
                    debug!(lsp_method = method, "auto-acknowledging LSP server request");
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id_val,
                        "result": Value::Null
                    });
                    let mut w = r_writer.lock().await;
                    let _ = write_lsp_message(&mut w, &reply).await;
                    continue;
                }
                if let Some(id_u64) = has_id.and_then(Value::as_u64) {
                    if let Some((_, tx)) = r_pending.remove(&id_u64) {
                        if let Some(err) = msg.get("error") {
                            let emsg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("LSP error")
                                .to_string();
                            let _ = tx.send(Err(emsg));
                        } else {
                            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                    continue;
                }
                if has_method == Some("textDocument/publishDiagnostics")
                    && let Some(params) = msg.get("params")
                    && let Some(uri) = params.get("uri").and_then(Value::as_str)
                {
                    let items = params
                        .get("diagnostics")
                        .and_then(Value::as_array)
                        .map(|arr| parse_lsp_diagnostics(arr))
                        .unwrap_or_default();
                    r_diag.insert(uri.to_string(), items);
                    r_notify.notify_waiters();
                }
            }
            r_alive.store(false, Ordering::SeqCst);
            let keys: Vec<u64> = r_pending.iter().map(|e| *e.key()).collect();
            for k in keys {
                if let Some((_, tx)) = r_pending.remove(&k) {
                    let _ = tx.send(Err("LSP 连接已关闭".into()));
                }
            }
            r_notify.notify_waiters();
        });

        // Standard LSP initialize -> initialized handshake
        let root_uri = path_to_file_uri(&root_dir)?;
        let root_name = root_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace");
        let init_params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "an0-code-intel", "version": "0.1.0" },
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": root_name }],
            "capabilities": {
                "textDocument": {
                    "synchronization": { "didSave": true },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "references": {},
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    "publishDiagnostics": { "relatedInformation": true },
                    "diagnostic": {}
                },
                "workspace": {
                    "symbol": {},
                    "workspaceFolders": true
                }
            }
        });
        let init_res = client
            .request("initialize", init_params, LSP_INIT_TIMEOUT, None)
            .await
            .map_err(|e| format!("LSP `{program}` initialize 握手失败: {e}"))?;
        if init_res
            .pointer("/capabilities/diagnosticProvider")
            .is_some_and(|v| !v.is_null() && *v != Value::Bool(false))
        {
            client.supports_pull_diagnostics.store(true, Ordering::SeqCst);
        }
        client.notify("initialized", json!({})).await?;
        Ok(client)
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn touch(&self) {
        *self.last_used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    pub fn idle_duration(&self) -> Duration {
        self.last_used
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.touch();
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        let mut w = self.writer.lock().await;
        write_lsp_message(&mut w, &msg).await
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, String> {
        self.touch();
        if !self.is_alive() {
            return Err("LSP 服务进程已退出".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);

        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        {
            let mut w = self.writer.lock().await;
            if let Err(err) = write_lsp_message(&mut w, &msg).await {
                self.pending.remove(&id);
                return Err(err);
            }
        }

        let res = match cancel {
            Some(tok) => tokio::select! {
                _ = tok.cancelled() => {
                    self.pending.remove(&id);
                    return Err("请求已取消".into());
                }
                r = tokio::time::timeout(timeout, rx) => r,
            },
            None => tokio::time::timeout(timeout, rx).await,
        };
        match res {
            Ok(Ok(inner)) => inner,
            Ok(Err(_)) => Err("LSP 响应通道已关闭".into()),
            Err(_) => {
                self.pending.remove(&id);
                Err(format!("LSP `{method}` 请求超时 ({}s)", timeout.as_secs()))
            }
        }
    }

    async fn sync_document(&self, real_path: &Path, lang_id: &str) -> Result<String, String> {
        let uri = path_to_file_uri(real_path)?;
        let text = fs::read_to_string(real_path)
            .map_err(|e| format!("读取文件 {} 失败: {e}", real_path.display()))?;

        let mut docs = self.open_docs.lock().await;
        match docs.get_mut(&uri) {
            None => {
                self.diagnostics.remove(&uri);
                self.notify(
                    "textDocument/didOpen",
                    json!({
                        "textDocument": {
                            "uri": uri,
                            "languageId": lang_id,
                            "version": 1,
                            "text": text
                        }
                    }),
                )
                .await?;
                docs.insert(uri.clone(), (1, text));
            }
            Some((ver, prev_text)) => {
                if *prev_text != text {
                    *ver += 1;
                    let next_ver = *ver;
                    self.diagnostics.remove(&uri);
                    self.notify(
                        "textDocument/didChange",
                        json!({
                            "textDocument": { "uri": uri, "version": next_ver },
                            "contentChanges": [{ "text": text }]
                        }),
                    )
                    .await?;
                    *prev_text = text;
                }
            }
        }
        Ok(uri)
    }

    async fn get_diagnostics(
        &self,
        real_path: &Path,
        lang_id: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<LspDiagnosticItem>, String> {
        let uri = self.sync_document(real_path, lang_id).await?;
        if self.supports_pull_diagnostics.load(Ordering::SeqCst)
            && let Ok(res) = self
                .request(
                    "textDocument/diagnostic",
                    json!({ "textDocument": { "uri": uri } }),
                    LSP_REQUEST_TIMEOUT,
                    cancel,
                )
                .await
            && let Some(items) = res.get("items").and_then(Value::as_array)
        {
            let parsed = parse_lsp_diagnostics(items);
            self.diagnostics.insert(uri.clone(), parsed.clone());
            return Ok(parsed);
        }

        // Otherwise wait briefly for `textDocument/publishDiagnostics` push notification
        if let Some(existing) = self.diagnostics.get(&uri) {
            return Ok(existing.clone());
        }
        let deadline = tokio::time::Instant::now() + LSP_PUBLISH_DIAG_WAIT;
        loop {
            let notified = self.diag_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(existing) = self.diagnostics.get(&uri) {
                return Ok(existing.clone());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() || !self.is_alive() {
                break;
            }
            match cancel {
                Some(tok) => tokio::select! {
                    _ = tok.cancelled() => return Err("请求已取消".into()),
                    _ = tokio::time::sleep(remaining) => break,
                    _ = notified.as_mut() => {}
                },
                None => tokio::select! {
                    _ = tokio::time::sleep(remaining) => break,
                    _ = notified.as_mut() => {}
                },
            }
        }
        Ok(self
            .diagnostics
            .get(&uri)
            .map(|e| e.clone())
            .unwrap_or_default())
    }

    pub async fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self
            .request("shutdown", Value::Null, Duration::from_secs(1), None)
            .await;
        let _ = self.notify("exit", Value::Null).await;
        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

type LspSessionMap = HashMap<(LspLanguage, PathBuf), Arc<LspClient>>;

/// Manages lazily-spawned stdio LSP server instances with automatic idle reaping.
pub struct LspManager {
    idle_ttl: Duration,
    sessions: Arc<tokio::sync::Mutex<LspSessionMap>>,
    overrides: Arc<Mutex<HashMap<LspLanguage, LspServerOverride>>>,
    reaper_started: AtomicBool,
    shutdown_token: CancellationToken,
}

impl Default for LspManager {
    fn default() -> Self {
        Self::new(DEFAULT_LSP_IDLE_TTL)
    }
}

impl LspManager {
    pub fn new(idle_ttl: Duration) -> Self {
        Self {
            idle_ttl: idle_ttl.max(Duration::from_millis(50)),
            sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            overrides: Arc::new(Mutex::new(HashMap::new())),
            reaper_started: AtomicBool::new(false),
            shutdown_token: CancellationToken::new(),
        }
    }

    /// Override the executable and args for a language (useful for custom installs or mock LSP tests).
    pub fn set_override(&self, language: LspLanguage, cfg: LspServerOverride) {
        self.overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(language, cfg);
    }

    fn resolve_server_command(&self, language: LspLanguage) -> Option<(String, Vec<String>)> {
        if let Some(ov) = self
            .overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&language)
            .cloned()
        {
            return Some((ov.program, ov.args));
        }
        let bin = language.default_binary();
        find_binary_in_path(bin).map(|p| {
            (
                p.to_string_lossy().to_string(),
                language.default_args().iter().map(|s| (*s).to_string()).collect(),
            )
        })
    }

    fn ensure_reaper_started(&self) {
        if self
            .reaper_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let sessions = Arc::clone(&self.sessions);
        let ttl = self.idle_ttl;
        let stop = self.shutdown_token.clone();
        let interval = (ttl / 2).clamp(Duration::from_millis(50), Duration::from_secs(30));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(interval) => {}
                }
                let expired: Vec<Arc<LspClient>> = {
                    let mut guard = sessions.lock().await;
                    let keys: Vec<(LspLanguage, PathBuf)> = guard
                        .iter()
                        .filter(|(_, c)| !c.is_alive() || c.idle_duration() >= ttl)
                        .map(|(k, _)| k.clone())
                        .collect();
                    keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
                };
                for client in expired {
                    debug!(
                        lang = client.language.as_str(),
                        root = %client.root_dir.display(),
                        "reaping idle LSP server"
                    );
                    client.shutdown().await;
                }
            }
        });
    }

    pub async fn get_or_spawn(
        &self,
        language: LspLanguage,
        root_dir: PathBuf,
    ) -> Result<Arc<LspClient>, LspAcquireError> {
        let key = (language, root_dir.clone());
        {
            let mut guard = self.sessions.lock().await;
            if let Some(existing) = guard.get(&key) {
                if existing.is_alive() {
                    existing.touch();
                    return Ok(Arc::clone(existing));
                }
                guard.remove(&key);
            }
        }

        let Some((program, args)) = self.resolve_server_command(language) else {
            return Err(LspAcquireError::Unavailable {
                language,
                binary: language.default_binary(),
            });
        };

        self.ensure_reaper_started();
        let client = LspClient::spawn_and_initialize(language, &program, &args, root_dir)
            .await
            .map_err(LspAcquireError::Failed)?;

        let mut guard = self.sessions.lock().await;
        // Handle benign race where another concurrent caller initialized the same key
        if let Some(existing) = guard.get(&key)
            && existing.is_alive()
        {
            let winner = Arc::clone(existing);
            drop(guard);
            client.shutdown().await;
            return Ok(winner);
        }
        guard.insert(key, Arc::clone(&client));
        Ok(client)
    }

    pub async fn status(&self) -> Vec<LspStatusEntry> {
        let guard = self.sessions.lock().await;
        LspLanguage::all()
            .iter()
            .map(|&lang| {
                let cmd = self.resolve_server_command(lang);
                let active_sessions = guard
                    .iter()
                    .filter(|((l, _), c)| *l == lang && c.is_alive())
                    .count();
                LspStatusEntry {
                    language: lang.as_str().to_string(),
                    server_binary: cmd
                        .as_ref()
                        .map(|(p, _)| p.clone())
                        .unwrap_or_else(|| lang.default_binary().to_string()),
                    available: cmd.is_some(),
                    active_sessions,
                }
            })
            .collect()
    }

    pub async fn active_session_count(&self) -> usize {
        let guard = self.sessions.lock().await;
        guard.values().filter(|c| c.is_alive()).count()
    }

    pub async fn shutdown_all(&self) {
        self.shutdown_token.cancel();
        let clients: Vec<Arc<LspClient>> = {
            let mut guard = self.sessions.lock().await;
            guard.drain().map(|(_, c)| c).collect()
        };
        for c in clients {
            c.shutdown().await;
        }
    }
}

#[derive(Debug)]
pub enum LspAcquireError {
    Unavailable {
        language: LspLanguage,
        binary: &'static str,
    },
    Failed(String),
}

fn read_line_preview(path: &Path, line_1based: u64) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let idx = line_1based.saturating_sub(1) as usize;
    raw.lines().nth(idx).map(|l| l.trim().chars().take(180).collect())
}

fn normalize_locations(result: &Value, workspace_root: &Path, limit: usize) -> Vec<Value> {
    let mut items = Vec::new();
    let arr: Vec<&Value> = match result {
        Value::Null => Vec::new(),
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => vec![result],
        _ => Vec::new(),
    };
    for loc in arr.into_iter().take(limit) {
        let uri = loc
            .get("uri")
            .or_else(|| loc.get("targetUri"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if uri.is_empty() {
            continue;
        }
        let range = loc
            .get("range")
            .or_else(|| loc.get("targetSelectionRange"))
            .or_else(|| loc.get("targetRange"));
        let start_line = range
            .and_then(|r| r.pointer("/start/line"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let start_char = range
            .and_then(|r| r.pointer("/start/character"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let end_line = range
            .and_then(|r| r.pointer("/end/line"))
            .and_then(Value::as_u64)
            .unwrap_or(start_line.saturating_sub(1))
            + 1;
        let preview = Url::parse(uri)
            .ok()
            .and_then(|u| u.to_file_path().ok())
            .and_then(|p| read_line_preview(&p, start_line));
        items.push(json!({
            "file": file_uri_to_display(uri, workspace_root),
            "line": start_line,
            "character": start_char,
            "end_line": end_line,
            "preview": preview
        }));
    }
    items
}

fn symbol_kind_label(kind: u64) -> &'static str {
    match kind {
        1 => "file",
        2 => "module",
        3 => "namespace",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        22 => "enum_member",
        23 => "struct",
        _ => "symbol",
    }
}

fn flatten_document_symbols(
    arr: &[Value],
    parent_name: Option<&str>,
    workspace_root: &Path,
    out: &mut Vec<Value>,
    limit: usize,
) {
    for item in arr {
        if out.len() >= limit {
            break;
        }
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let kind = symbol_kind_label(item.get("kind").and_then(Value::as_u64).unwrap_or(0));
        let detail = item.get("detail").and_then(Value::as_str);
        let full_name = match parent_name {
            Some(p) if !p.is_empty() => format!("{p}::{name}"),
            _ => name.to_string(),
        };
        let (file, line) = if let Some(loc) = item.get("location") {
            let uri = loc.get("uri").and_then(Value::as_str).unwrap_or("");
            let ln = loc
                .pointer("/range/start/line")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            (Some(file_uri_to_display(uri, workspace_root)), ln)
        } else {
            let ln = item
                .pointer("/selectionRange/start/line")
                .or_else(|| item.pointer("/range/start/line"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            (None, ln)
        };
        out.push(json!({
            "name": full_name,
            "kind": kind,
            "line": line,
            "file": file,
            "detail": detail
        }));
        if let Some(children) = item.get("children").and_then(Value::as_array) {
            flatten_document_symbols(children, Some(&full_name), workspace_root, out, limit);
        }
    }
}

fn extract_hover_text(result: &Value) -> Option<String> {
    let contents = result.get("contents")?;
    match contents {
        Value::String(s) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
        Value::Object(obj) => obj
            .get("value")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        Value::Array(arr) => {
            let joined: Vec<String> = arr
                .iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some(s.trim().to_string()),
                    Value::Object(o) => o
                        .get("value")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string()),
                    _ => None,
                })
                .filter(|s| !s.is_empty())
                .collect();
            (!joined.is_empty()).then(|| joined.join("\n\n"))
        }
        _ => None,
    }
}

/// Read-only semantic code intelligence tool backed by on-demand host LSP servers.
pub struct CodeIntelTool;

#[async_trait]
impl Tool for CodeIntelTool {
    fn name(&self) -> &str {
        "code_intel"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn description(&self) -> &str {
        "按需对接宿主语言服务器（rust-analyzer / kotlin-language-server / typescript-language-server / pyright-langserver）获取语义诊断、跳转定义、引用追踪、文档/工作区符号与类型悬停信息；若宿主未安装对应 LSP 则安全降级提示。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "code_intel",
                "description": "轻量按需 LSP 代码智能（只读）：支持 diagnostics（实时编译/类型诊断）、definition（定义跳转）、references（引用查找）、document_symbols（文件符号表）、workspace_symbols（工作区符号搜索）、hover（类型/文档悬停）与 status（探测宿主可用 LSP）。line 与 character 均为 1-based。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["diagnostics", "definition", "references", "document_symbols", "workspace_symbols", "hover", "status"],
                            "description": "代码智能查询动作"
                        },
                        "path": { "type": "string", "description": "目标源文件路径（diagnostics/definition/references/document_symbols/hover 必填；workspace_symbols 可选作为项目根提示）" },
                        "line": { "type": "integer", "description": "1-based 行号（definition/references/hover 必填）" },
                        "character": { "type": "integer", "description": "1-based 列号，默认 1" },
                        "query": { "type": "string", "description": "符号搜索词（workspace_symbols 使用）" },
                        "language": { "type": "string", "enum": ["rust", "kotlin", "typescript", "python"], "description": "可选，workspace_symbols 未传 path 时显式指定语言" },
                        "limit": { "type": "integer", "description": "返回最大条数，默认 50，最大 200" }
                    },
                    "required": ["action"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(50)
            .clamp(1, 200);

        let manager = ctx.effective_lsp_manager();

        if action == "status" {
            let entries = manager.status().await;
            let avail: Vec<&str> = entries
                .iter()
                .filter(|e| e.available)
                .map(|e| e.server_binary.as_str())
                .collect();
            return Ok(ToolRawResult::Json(json!({
                "ok": true,
                "action": "status",
                "servers": entries,
                "summary": if avail.is_empty() {
                    "宿主当前未检测到受支持的 LSP 语言服务器（可继续使用 workspace_search / workspace_verify）。".to_string()
                } else {
                    format!("宿主可用 LSP 语言服务器：{}", avail.join(", "))
                }
            })));
        }

        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let workspace_dir = ctx.effective_workspace_dir();
        let ro_opts = PathCheckOptions {
            enforce_workspace_roots: true,
            block_sensitive: true,
            allowed_roots: ctx.effective_allowed_workspace_roots(),
            allowed_read_only_roots: ctx.effective_read_only_roots(),
        };

        // Resolve file/project target & language
        let (real_file_opt, lang, lang_id, project_root) = if !raw_path.is_empty() {
            let resolved = resolve_path_input(raw_path, ctx);
            let chk = check_path_allowed(&resolved, &ctx.paths, &ro_opts);
            if !chk.allowed {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "error": chk.reason.unwrap_or_else(|| "目标路径不在允许的工作区范围内".into()),
                    "recoverable": true
                })));
            }
            let real_path = chk.real_path;
            remember_resolved_path(ctx, &real_path);
            let detected = LspLanguage::detect_from_path(&real_path)
                .or_else(|| {
                    args.get("language")
                        .and_then(Value::as_str)
                        .and_then(parse_explicit_language)
                })
                .or_else(|| {
                    real_path
                        .is_dir()
                        .then(|| infer_workspace_language(&real_path))
                        .flatten()
                });
            let Some((lang, lang_id)) = detected else {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "status": "unsupported_language",
                    "path": real_path.to_string_lossy(),
                    "error": "无法从文件扩展名识别受支持的 LSP 语言（支持 .rs / .kt / .ts / .tsx / .js / .jsx / .py）。",
                    "recoverable": true
                })));
            };
            let root = detect_project_root(&real_path, lang, &workspace_dir);
            let file_opt = real_path.is_file().then_some(real_path);
            (file_opt, lang, lang_id, root)
        } else if action == "workspace_symbols" {
            let lang_opt = args
                .get("language")
                .and_then(Value::as_str)
                .and_then(parse_explicit_language)
                .or_else(|| infer_workspace_language(&workspace_dir));
            let Some((lang, lang_id)) = lang_opt else {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "error": "workspace_symbols 需传 path 或 language（rust/kotlin/typescript/python）。",
                    "recoverable": true
                })));
            };
            let root = detect_project_root(&workspace_dir, lang, &workspace_dir);
            (None, lang, lang_id, root)
        } else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("动作 `{action}` 必须提供目标文件路径 path。"),
                "recoverable": true
            })));
        };

        let client = match manager.get_or_spawn(lang, project_root.clone()).await {
            Ok(c) => c,
            Err(LspAcquireError::Unavailable { language, binary }) => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "status": "lsp_unavailable",
                    "language": language.as_str(),
                    "server_binary": binary,
                    "error": format!(
                        "宿主未安装 `{binary}`，跳过 LSP 代码智能；请改用 workspace_search 或 workspace_verify。"
                    ),
                    "recoverable": true
                })));
            }
            Err(LspAcquireError::Failed(err)) => {
                warn!(language = lang.as_str(), error = %err, "LSP server acquire failed");
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "status": "lsp_error",
                    "language": lang.as_str(),
                    "error": err,
                    "recoverable": true
                })));
            }
        };

        let line_0 = args
            .get("line")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .saturating_sub(1);
        let char_0 = args
            .get("character")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .saturating_sub(1);

        match action.as_str() {
            "diagnostics" => {
                let Some(real_file) = real_file_opt else {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": "diagnostics 目标必须是普通源文件。",
                        "recoverable": true
                    })));
                };
                match client
                    .get_diagnostics(&real_file, lang_id, Some(&ctx.cancel))
                    .await
                {
                    Ok(mut diags) => {
                        let total = diags.len();
                        diags.truncate(limit);
                        let errors = diags.iter().filter(|d| d.severity == "error").count();
                        let warnings = diags.iter().filter(|d| d.severity == "warning").count();
                        Ok(ToolRawResult::Json(json!({
                            "ok": true,
                            "verified": true,
                            "action": "diagnostics",
                            "language": lang.as_str(),
                            "path": real_file.to_string_lossy(),
                            "count": total,
                            "errorCount": errors,
                            "warningCount": warnings,
                            "diagnostics": diags,
                            "summary": format!(
                                "LSP 诊断 {}：{} 错误，{} 警告（共 {} 条）",
                                real_file.display(),
                                errors,
                                warnings,
                                total
                            )
                        })))
                    }
                    Err(err) => Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "action": "diagnostics",
                        "error": err,
                        "recoverable": true
                    }))),
                }
            }
            "definition" => {
                let Some(real_file) = real_file_opt else {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": "definition 目标必须是普通源文件。",
                        "recoverable": true
                    })));
                };
                let uri = match client.sync_document(&real_file, lang_id).await {
                    Ok(u) => u,
                    Err(err) => {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": err,
                            "recoverable": true
                        })));
                    }
                };
                let res = client
                    .request(
                        "textDocument/definition",
                        json!({
                            "textDocument": { "uri": uri },
                            "position": { "line": line_0, "character": char_0 }
                        }),
                        LSP_REQUEST_TIMEOUT,
                        Some(&ctx.cancel),
                    )
                    .await;
                match res {
                    Ok(val) => {
                        let locs = normalize_locations(&val, &project_root, limit);
                        Ok(ToolRawResult::Json(json!({
                            "ok": true,
                            "verified": true,
                            "action": "definition",
                            "language": lang.as_str(),
                            "count": locs.len(),
                            "locations": locs,
                            "summary": format!("LSP 定义跳转命中 {} 处", locs.len())
                        })))
                    }
                    Err(err) => Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "action": "definition",
                        "error": err,
                        "recoverable": true
                    }))),
                }
            }
            "references" => {
                let Some(real_file) = real_file_opt else {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": "references 目标必须是普通源文件。",
                        "recoverable": true
                    })));
                };
                let uri = match client.sync_document(&real_file, lang_id).await {
                    Ok(u) => u,
                    Err(err) => {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": err,
                            "recoverable": true
                        })));
                    }
                };
                let res = client
                    .request(
                        "textDocument/references",
                        json!({
                            "textDocument": { "uri": uri },
                            "position": { "line": line_0, "character": char_0 },
                            "context": { "includeDeclaration": true }
                        }),
                        LSP_REQUEST_TIMEOUT,
                        Some(&ctx.cancel),
                    )
                    .await;
                match res {
                    Ok(val) => {
                        let locs = normalize_locations(&val, &project_root, limit);
                        Ok(ToolRawResult::Json(json!({
                            "ok": true,
                            "verified": true,
                            "action": "references",
                            "language": lang.as_str(),
                            "count": locs.len(),
                            "locations": locs,
                            "summary": format!("LSP 引用查找命中 {} 处", locs.len())
                        })))
                    }
                    Err(err) => Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "action": "references",
                        "error": err,
                        "recoverable": true
                    }))),
                }
            }
            "document_symbols" => {
                let Some(real_file) = real_file_opt else {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": "document_symbols 目标必须是普通源文件。",
                        "recoverable": true
                    })));
                };
                let uri = match client.sync_document(&real_file, lang_id).await {
                    Ok(u) => u,
                    Err(err) => {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": err,
                            "recoverable": true
                        })));
                    }
                };
                let res = client
                    .request(
                        "textDocument/documentSymbol",
                        json!({ "textDocument": { "uri": uri } }),
                        LSP_REQUEST_TIMEOUT,
                        Some(&ctx.cancel),
                    )
                    .await;
                match res {
                    Ok(val) => {
                        let mut symbols = Vec::new();
                        if let Some(arr) = val.as_array() {
                            flatten_document_symbols(arr, None, &project_root, &mut symbols, limit);
                        }
                        Ok(ToolRawResult::Json(json!({
                            "ok": true,
                            "verified": true,
                            "action": "document_symbols",
                            "language": lang.as_str(),
                            "path": real_file.to_string_lossy(),
                            "count": symbols.len(),
                            "symbols": symbols,
                            "summary": format!("提取到 {} 个文档符号", symbols.len())
                        })))
                    }
                    Err(err) => Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "action": "document_symbols",
                        "error": err,
                        "recoverable": true
                    }))),
                }
            }
            "workspace_symbols" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let res = client
                    .request(
                        "workspace/symbol",
                        json!({ "query": query }),
                        LSP_REQUEST_TIMEOUT,
                        Some(&ctx.cancel),
                    )
                    .await;
                match res {
                    Ok(val) => {
                        let mut symbols = Vec::new();
                        if let Some(arr) = val.as_array() {
                            flatten_document_symbols(arr, None, &project_root, &mut symbols, limit);
                        }
                        Ok(ToolRawResult::Json(json!({
                            "ok": true,
                            "verified": true,
                            "action": "workspace_symbols",
                            "language": lang.as_str(),
                            "query": query,
                            "count": symbols.len(),
                            "symbols": symbols,
                            "summary": format!("工作区符号搜索「{query}」命中 {} 项", symbols.len())
                        })))
                    }
                    Err(err) => Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "action": "workspace_symbols",
                        "error": err,
                        "recoverable": true
                    }))),
                }
            }
            "hover" => {
                let Some(real_file) = real_file_opt else {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": "hover 目标必须是普通源文件。",
                        "recoverable": true
                    })));
                };
                let uri = match client.sync_document(&real_file, lang_id).await {
                    Ok(u) => u,
                    Err(err) => {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": err,
                            "recoverable": true
                        })));
                    }
                };
                let res = client
                    .request(
                        "textDocument/hover",
                        json!({
                            "textDocument": { "uri": uri },
                            "position": { "line": line_0, "character": char_0 }
                        }),
                        LSP_REQUEST_TIMEOUT,
                        Some(&ctx.cancel),
                    )
                    .await;
                match res {
                    Ok(val) => {
                        let text = extract_hover_text(&val);
                        Ok(ToolRawResult::Json(json!({
                            "ok": true,
                            "verified": true,
                            "action": "hover",
                            "language": lang.as_str(),
                            "hover": text,
                            "summary": if text.is_some() {
                                "已获取符号类型/文档悬停信息".to_string()
                            } else {
                                "该位置无悬停信息".to_string()
                            }
                        })))
                    }
                    Err(err) => Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "action": "hover",
                        "error": err,
                        "recoverable": true
                    }))),
                }
            }
            other => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("不支持的 code_intel action: `{other}`"),
                "recoverable": true
            }))),
        }
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【代码智能 code_intel 未就绪】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
        let mut out = format!("\n\n【代码智能 code_intel】\n{summary}\n");
        if let Some(diags) = v.get("diagnostics").and_then(Value::as_array) {
            for d in diags {
                let sev = d.get("severity").and_then(Value::as_str).unwrap_or("error");
                let line = d.get("line").and_then(Value::as_u64).unwrap_or(1);
                let col = d.get("character").and_then(Value::as_u64).unwrap_or(1);
                let code = d.get("code").and_then(Value::as_str).unwrap_or("");
                let msg = d.get("message").and_then(Value::as_str).unwrap_or("");
                if code.is_empty() {
                    out.push_str(&format!("- [{sev}] L{line}:{col} {msg}\n"));
                } else {
                    out.push_str(&format!("- [{sev} {code}] L{line}:{col} {msg}\n"));
                }
            }
        }
        if let Some(locs) = v.get("locations").and_then(Value::as_array) {
            for loc in locs {
                let file = loc.get("file").and_then(Value::as_str).unwrap_or("");
                let line = loc.get("line").and_then(Value::as_u64).unwrap_or(1);
                let col = loc.get("character").and_then(Value::as_u64).unwrap_or(1);
                let prev = loc.get("preview").and_then(Value::as_str).unwrap_or("");
                if prev.is_empty() {
                    out.push_str(&format!("- {file}:{line}:{col}\n"));
                } else {
                    out.push_str(&format!("- {file}:{line}:{col} | {prev}\n"));
                }
            }
        }
        if let Some(syms) = v.get("symbols").and_then(Value::as_array) {
            for s in syms {
                let name = s.get("name").and_then(Value::as_str).unwrap_or("");
                let kind = s.get("kind").and_then(Value::as_str).unwrap_or("symbol");
                let line = s.get("line").and_then(Value::as_u64).unwrap_or(1);
                let file = s.get("file").and_then(Value::as_str).unwrap_or("");
                if file.is_empty() {
                    out.push_str(&format!("- [{kind}] {name} (L{line})\n"));
                } else {
                    out.push_str(&format!("- [{kind}] {name} ({file}:{line})\n"));
                }
            }
        }
        if let Some(hover) = v.get("hover").and_then(Value::as_str) {
            out.push_str(hover);
            out.push('\n');
        }
        if let Some(servers) = v.get("servers").and_then(Value::as_array) {
            for s in servers {
                let lang = s.get("language").and_then(Value::as_str).unwrap_or("");
                let bin = s.get("server_binary").and_then(Value::as_str).unwrap_or("");
                let avail = s.get("available").and_then(Value::as_bool).unwrap_or(false);
                let active = s.get("active_sessions").and_then(Value::as_u64).unwrap_or(0);
                out.push_str(&format!(
                    "- {lang}: {bin} (available={avail}, active={active})\n"
                ));
            }
        }
        out.push_str("【code_intel 结束】\n");
        out
    }
}

fn parse_explicit_language(raw: &str) -> Option<(LspLanguage, &'static str)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some((LspLanguage::Rust, "rust")),
        "kotlin" | "kt" => Some((LspLanguage::Kotlin, "kotlin")),
        "typescript" | "ts" | "javascript" | "js" => Some((LspLanguage::TypeScript, "typescript")),
        "python" | "py" => Some((LspLanguage::Python, "python")),
        _ => None,
    }
}

fn infer_workspace_language(root: &Path) -> Option<(LspLanguage, &'static str)> {
    if root.join("Cargo.toml").is_file() {
        return Some((LspLanguage::Rust, "rust"));
    }
    if root.join("settings.gradle.kts").is_file() || root.join("build.gradle.kts").is_file() {
        return Some((LspLanguage::Kotlin, "kotlin"));
    }
    if root.join("tsconfig.json").is_file() || root.join("package.json").is_file() {
        return Some((LspLanguage::TypeScript, "typescript"));
    }
    if root.join("pyproject.toml").is_file() || root.join("pyrightconfig.json").is_file() {
        return Some((LspLanguage::Python, "python"));
    }
    None
}
