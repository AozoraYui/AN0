use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::ssrf::{NetError, UrlPolicyOptions, assert_public_url};

const EXECUTABLE_CANDIDATES: &[&str] = &[
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/snap/bin/chromium",
];

const DEFAULT_BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const STEALTH_INIT_SCRIPT: &str = r#"
try { Object.defineProperty(navigator, 'webdriver', { get: () => undefined, configurable: true }); } catch {}
try { Object.defineProperty(navigator, 'languages', { get: () => ['zh-CN', 'zh', 'en-US', 'en'], configurable: true }); } catch {}
try { Object.defineProperty(navigator, 'platform', { get: () => 'Win32', configurable: true }); } catch {}
try {
    if (!window.chrome) {
        Object.defineProperty(window, 'chrome', { value: { runtime: {}, app: { isInstalled: false } }, configurable: true });
    }
} catch {}
"#;

const DOM_EXTRACT_SCRIPT: &str = r#"
(() => {
    const pageTitle = document.title || '';
    const root = document.body;
    if (root) {
        const removeSelectors = [
            'script', 'style', 'noscript', 'template', 'iframe', 'object', 'embed',
            'svg', 'canvas', 'nav', 'footer', 'header', 'aside', 'form',
            '[hidden]', '[aria-hidden="true"]', 'input[type="hidden"]', 'dialog', '[role="dialog"]'
        ];
        for (const selector of removeSelectors) {
            root.querySelectorAll(selector).forEach(el => el.remove());
        }
        for (const el of [...root.querySelectorAll('*')]) {
            if (!el.isConnected) continue;
            try {
                const style = window.getComputedStyle(el);
                if (style && (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse')) {
                    el.remove();
                }
            } catch {}
        }
    }
    const mainCandidate = document.querySelector('article, main, [role="main"]');
    const mainText = mainCandidate?.innerText?.trim() || '';
    const bodyText = document.body?.innerText?.trim() || '';
    const useMain = mainText.length >= 260 && mainText.length >= bodyText.length * 0.35;
    const chosenText = useMain ? mainText : bodyText;
    const chosenHtml = (useMain ? mainCandidate?.outerHTML : document.body?.outerHTML) || '';
    return JSON.stringify({
        title: pageTitle,
        text: chosenText,
        chosen_html: chosenHtml,
        html: document.documentElement?.outerHTML || '',
        url: location.href
    });
})()
"#;

pub fn resolve_chrome_executable_path() -> Option<PathBuf> {
    for key in ["PUPPETEER_EXECUTABLE_PATH", "CHROME_PATH"] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && Path::new(trimmed).is_file() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    for &cand in EXECUTABLE_CANDIDATES {
        if Path::new(cand).is_file() {
            return Some(PathBuf::from(cand));
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct LocalBrowserConfig {
    pub idle_close_ms: u64,
    pub max_concurrent_pages: usize,
    pub max_pages_per_browser: usize,
    pub max_browser_lifetime_ms: u64,
    pub close_timeout_ms: u64,
    pub unavailable_cooldown_ms: i64,
}

impl Default for LocalBrowserConfig {
    fn default() -> Self {
        Self {
            idle_close_ms: 15_000,
            max_concurrent_pages: 4,
            max_pages_per_browser: 40,
            max_browser_lifetime_ms: 10 * 60 * 1000,
            close_timeout_ms: 3_500,
            unavailable_cooldown_ms: 60_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BrowserPageRequest {
    pub url: String,
    pub user_agent: String,
    pub timeout_ms: u64,
    pub approved_private_origins: Vec<String>,
    pub custom_eval_js: Option<String>,
    pub cancel: CancellationToken,
}

impl BrowserPageRequest {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            user_agent: DEFAULT_BROWSER_UA.to_string(),
            timeout_ms: 30_000,
            approved_private_origins: Vec::new(),
            custom_eval_js: None,
            cancel: CancellationToken::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BrowserPageOutput {
    pub title: String,
    pub text: String,
    pub chosen_html: String,
    pub html: String,
    pub final_url: String,
    pub custom_json: Option<Value>,
}

#[derive(Debug, Clone)]
pub enum BrowserRunOutcome {
    Unavailable,
    Ok {
        provider: String,
        output: BrowserPageOutput,
    },
}

#[async_trait]
pub trait BrowserInstance: Send + Sync {
    fn provider_name(&self) -> &str;
    fn is_connected(&self) -> bool;
    async fn run_page(&self, req: &BrowserPageRequest) -> Result<BrowserPageOutput, NetError>;
    async fn close_gracefully(&self) -> bool;
    async fn force_kill(&self);
}

#[async_trait]
pub trait BrowserLauncher: Send + Sync {
    async fn launch(&self) -> Result<Option<Arc<dyn BrowserInstance>>, String>;
}

struct CdpChromeInstance {
    provider: String,
    ws_url: String,
    child: AsyncMutex<Option<Child>>,
    pid: Option<i32>,
    next_id: AtomicU64,
}

impl CdpChromeInstance {
    fn kill_process_group(&self) {
        #[cfg(unix)]
        if let Some(raw_pid) = self.pid {
            use nix::sys::signal::{Signal, killpg};
            use nix::unistd::Pid;
            let _ = killpg(Pid::from_raw(raw_pid), Signal::SIGKILL);
        }
    }
}

async fn cdp_send_and_wait(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    next_id: &AtomicU64,
    policy: &UrlPolicyOptions,
    method: &str,
    params: Value,
    session_id: Option<&str>,
) -> Result<Value, NetError> {
    let id = next_id.fetch_add(1, Ordering::Relaxed) + 1;
    let mut payload = json!({ "id": id, "method": method, "params": params });
    if let Some(sid) = session_id {
        payload["sessionId"] = Value::String(sid.to_string());
    }
    let msg = Message::Text(payload.to_string().into());
    ws.send(msg)
        .await
        .map_err(|e| NetError::Transport(format!("CDP send failed: {e}")))?;
    while let Some(frame) = ws.next().await {
        let Message::Text(txt) =
            frame.map_err(|e| NetError::Transport(format!("CDP read failed: {e}")))?
        else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&txt) else {
            continue;
        };
        // Intercept subrequests when `Fetch.requestPaused` fires!
        if val["method"].as_str() == Some("Fetch.requestPaused") {
            let req_id = val["params"]["requestId"].as_str().unwrap_or("");
            let sub_url = val["params"]["request"]["url"].as_str().unwrap_or("");
            let res_type = val["params"]["resourceType"].as_str().unwrap_or("");
            let sid = val["sessionId"].as_str();
            let block_heavy = matches!(res_type, "Image" | "Media" | "Font");
            let ssrf_ok = if sub_url.starts_with("http://") || sub_url.starts_with("https://") {
                assert_public_url(sub_url, policy).await.is_ok()
            } else {
                sub_url.starts_with("data:")
                    || sub_url.starts_with("blob:")
                    || sub_url == "about:blank"
            };
            let reply_id = next_id.fetch_add(1, Ordering::Relaxed) + 1;
            let mut action = if block_heavy || !ssrf_ok {
                json!({
                    "id": reply_id,
                    "method": "Fetch.failRequest",
                    "params": { "requestId": req_id, "errorReason": "BlockedByClient" }
                })
            } else {
                json!({
                    "id": reply_id,
                    "method": "Fetch.continueRequest",
                    "params": { "requestId": req_id }
                })
            };
            if let Some(s) = sid {
                action["sessionId"] = Value::String(s.to_string());
            }
            let _ = ws.send(Message::Text(action.to_string().into())).await;
            continue;
        }
        if val["id"].as_u64() == Some(id) {
            if let Some(err) = val.get("error") {
                return Err(NetError::Transport(format!("CDP {method} error: {err}")));
            }
            return Ok(val["result"].clone());
        }
    }
    Err(NetError::Transport(
        "CDP socket closed unexpectedly".into(),
    ))
}

#[async_trait]
impl BrowserInstance for CdpChromeInstance {
    fn provider_name(&self) -> &str {
        &self.provider
    }

    fn is_connected(&self) -> bool {
        self.child
            .try_lock()
            .map(|mut g| {
                g.as_mut()
                    .is_some_and(|c| c.try_wait().ok().flatten().is_none())
            })
            .unwrap_or(true)
    }

    async fn run_page(&self, req: &BrowserPageRequest) -> Result<BrowserPageOutput, NetError> {
        if req.cancel.is_cancelled() {
            return Err(NetError::Cancelled);
        }
        let policy = UrlPolicyOptions {
            approved_private_origins: req.approved_private_origins.clone(),
            reject_url_credentials: true,
            ..Default::default()
        };
        assert_public_url(&req.url, &policy).await?;

        let timeout = Duration::from_millis(req.timeout_ms.clamp(2_000, 60_000));
        let fut = async {
            let (mut ws, _) = tokio_tungstenite::connect_async(&self.ws_url)
                .await
                .map_err(|e| NetError::Transport(format!("CDP 连接失败: {e}")))?;

            let created = cdp_send_and_wait(
                &mut ws,
                &self.next_id,
                &policy,
                "Target.createTarget",
                json!({ "url": "about:blank" }),
                None,
            )
            .await?;
            let target_id = created["targetId"]
                .as_str()
                .ok_or_else(|| NetError::Transport("CDP missing targetId".into()))?
                .to_string();

            let page_res = async {
                let attached = cdp_send_and_wait(
                    &mut ws,
                    &self.next_id,
                    &policy,
                    "Target.attachToTarget",
                    json!({ "targetId": target_id, "flatten": true }),
                    None,
                )
                .await?;
                let sid = attached["sessionId"]
                    .as_str()
                    .ok_or_else(|| NetError::Transport("CDP missing sessionId".into()))?
                    .to_string();

                cdp_send_and_wait(&mut ws, &self.next_id, &policy, "Page.enable", json!({}), Some(&sid)).await?;
                cdp_send_and_wait(&mut ws, &self.next_id, &policy, "Runtime.enable", json!({}), Some(&sid)).await?;
                cdp_send_and_wait(
                    &mut ws,
                    &self.next_id,
                    &policy,
                    "Network.setUserAgentOverride",
                    json!({ "userAgent": req.user_agent, "acceptLanguage": "zh-CN,zh;q=0.9,en-US;q=0.8,en;q=0.7" }),
                    Some(&sid),
                )
                .await?;
                cdp_send_and_wait(
                    &mut ws,
                    &self.next_id,
                    &policy,
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({ "source": STEALTH_INIT_SCRIPT }),
                    Some(&sid),
                )
                .await?;
                cdp_send_and_wait(
                    &mut ws,
                    &self.next_id,
                    &policy,
                    "Fetch.enable",
                    json!({ "patterns": [{ "urlPattern": "*" }] }),
                    Some(&sid),
                )
                .await?;
                cdp_send_and_wait(
                    &mut ws,
                    &self.next_id,
                    &policy,
                    "Page.navigate",
                    json!({ "url": req.url }),
                    Some(&sid),
                )
                .await?;

                // Pump Fetch.requestPaused while giving SPA DOM 900ms to settle
                let settle_deadline = Instant::now() + Duration::from_millis(900);
                while Instant::now() < settle_deadline {
                    let rem = settle_deadline.saturating_duration_since(Instant::now());
                    let Ok(Some(Ok(Message::Text(txt)))) = tokio::time::timeout(rem, ws.next()).await else {
                        break;
                    };
                    if let Ok(val) = serde_json::from_str::<Value>(&txt)
                        && val["method"].as_str() == Some("Fetch.requestPaused")
                    {
                        let req_id = val["params"]["requestId"].as_str().unwrap_or("");
                        let sub_url = val["params"]["request"]["url"].as_str().unwrap_or("");
                        let res_type = val["params"]["resourceType"].as_str().unwrap_or("");
                        let block_heavy = matches!(res_type, "Image" | "Media" | "Font");
                        let ssrf_ok = if sub_url.starts_with("http://") || sub_url.starts_with("https://") {
                            assert_public_url(sub_url, &policy).await.is_ok()
                        } else {
                            sub_url.starts_with("data:") || sub_url.starts_with("blob:") || sub_url == "about:blank"
                        };
                        let reply_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
                        let action = if block_heavy || !ssrf_ok {
                            json!({
                                "id": reply_id,
                                "sessionId": sid,
                                "method": "Fetch.failRequest",
                                "params": { "requestId": req_id, "errorReason": "BlockedByClient" }
                            })
                        } else {
                            json!({
                                "id": reply_id,
                                "sessionId": sid,
                                "method": "Fetch.continueRequest",
                                "params": { "requestId": req_id }
                            })
                        };
                        let _ = ws.send(Message::Text(action.to_string().into())).await;
                    }
                }

                let script = req.custom_eval_js.as_deref().unwrap_or(DOM_EXTRACT_SCRIPT);
                let eval = cdp_send_and_wait(
                    &mut ws,
                    &self.next_id,
                    &policy,
                    "Runtime.evaluate",
                    json!({ "expression": script, "returnByValue": true }),
                    Some(&sid),
                )
                .await?;
                let raw_str = eval["result"]["value"].as_str().unwrap_or("{}");
                let parsed: Value = serde_json::from_str(raw_str).unwrap_or_else(|_| json!({}));
                let final_url = parsed["url"]
                    .as_str()
                    .or_else(|| parsed["finalUrl"].as_str())
                    .unwrap_or(&req.url)
                    .to_string();
                if final_url.starts_with("http://") || final_url.starts_with("https://") {
                    assert_public_url(&final_url, &policy).await?;
                }
                Ok(BrowserPageOutput {
                    title: parsed["title"].as_str().unwrap_or("").to_string(),
                    text: parsed["text"].as_str().unwrap_or("").to_string(),
                    chosen_html: parsed["chosen_html"].as_str().unwrap_or("").to_string(),
                    html: parsed["html"].as_str().unwrap_or("").to_string(),
                    final_url,
                    custom_json: req.custom_eval_js.is_some().then_some(parsed),
                })
            }
            .await;

            let _ = cdp_send_and_wait(
                &mut ws,
                &self.next_id,
                &policy,
                "Target.closeTarget",
                json!({ "targetId": target_id }),
                None,
            )
            .await;
            let _ = ws.close(None).await;
            page_res
        };

        tokio::select! {
            _ = req.cancel.cancelled() => Err(NetError::Cancelled),
            res = tokio::time::timeout(timeout, fut) => match res {
                Err(_) => Err(NetError::Timeout),
                Ok(r) => r,
            }
        }
    }

    async fn close_gracefully(&self) -> bool {
        let mut guard = self.child.lock().await;
        if let Some(mut child) = guard.take() {
            let _ = child.start_kill();
            let ok = tokio::time::timeout(Duration::from_millis(1500), child.wait())
                .await
                .is_ok();
            if !ok {
                self.kill_process_group();
            }
            return ok;
        }
        true
    }

    async fn force_kill(&self) {
        self.kill_process_group();
        let mut guard = self.child.lock().await;
        if let Some(mut child) = guard.take() {
            let _ = child.kill().await;
        }
    }
}

struct DefaultChromeLauncher;

#[async_trait]
impl BrowserLauncher for DefaultChromeLauncher {
    async fn launch(&self) -> Result<Option<Arc<dyn BrowserInstance>>, String> {
        let Some(exe) = resolve_chrome_executable_path() else {
            return Ok(None);
        };
        let no_sandbox = env::var("AI_PLUGIN_PUPPETEER_NO_SANDBOX").as_deref() == Ok("1")
            || nix::unistd::geteuid().is_root();
        let mut cmd = Command::new(&exe);
        if no_sandbox {
            cmd.args(["--no-sandbox", "--disable-setuid-sandbox"]);
        }
        cmd.args([
            "--headless=new",
            "--remote-debugging-port=0",
            "--disable-dev-shm-usage",
            "--disable-gpu",
            "--disable-blink-features=AutomationControlled",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-sync",
            "--mute-audio",
            "about:blank",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动本地浏览器进程失败: {e}"))?;
        let pid = child.id().map(|id| id as i32);
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "无法读取浏览器 stderr".to_string())?;

        let mut lines = BufReader::new(stderr).lines();
        let ws_url = tokio::time::timeout(Duration::from_secs(8), async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(idx) = line.find("ws://127.0.0.1:") {
                    return Some(line[idx..].trim().to_string());
                }
            }
            None
        })
        .await
        .ok()
        .flatten();

        let Some(ws_url) = ws_url else {
            let _ = child.kill().await;
            return Err("等待 Chrome DevTools WebSocket 端口超时".into());
        };
        // Keep draining stderr in background so pipe never blocks
        tokio::spawn(async move {
            while let Ok(Some(_)) = lines.next_line().await {}
        });

        let base_name = exe
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("chromium");
        Ok(Some(Arc::new(CdpChromeInstance {
            provider: format!("local-chrome ({base_name})"),
            ws_url,
            child: AsyncMutex::new(Some(child)),
            pid,
            next_id: AtomicU64::new(0),
        })))
    }
}

struct ActiveBrowserState {
    instance: Option<Arc<dyn BrowserInstance>>,
    pages_opened: usize,
    launched_at: Option<Instant>,
    idle_generation: u64,
}

pub struct LocalBrowserPool {
    cfg: LocalBrowserConfig,
    semaphore: Arc<Semaphore>,
    launcher: Arc<dyn BrowserLauncher>,
    state: Arc<AsyncMutex<ActiveBrowserState>>,
    unavailable_until_ms: AtomicI64,
    active_pages: Arc<AtomicUsize>,
    total_launches: AtomicUsize,
    total_closes: AtomicUsize,
}

impl LocalBrowserPool {
    pub fn new(cfg: LocalBrowserConfig) -> Self {
        Self::with_launcher(cfg, Arc::new(DefaultChromeLauncher))
    }

    pub fn with_launcher(cfg: LocalBrowserConfig, launcher: Arc<dyn BrowserLauncher>) -> Self {
        let slots = cfg.max_concurrent_pages.max(1);
        Self {
            cfg,
            semaphore: Arc::new(Semaphore::new(slots)),
            launcher,
            state: Arc::new(AsyncMutex::new(ActiveBrowserState {
                instance: None,
                pages_opened: 0,
                launched_at: None,
                idle_generation: 0,
            })),
            unavailable_until_ms: AtomicI64::new(0),
            active_pages: Arc::new(AtomicUsize::new(0)),
            total_launches: AtomicUsize::new(0),
            total_closes: AtomicUsize::new(0),
        }
    }

    pub fn total_launches(&self) -> usize {
        self.total_launches.load(Ordering::Acquire)
    }

    pub fn total_closes(&self) -> usize {
        self.total_closes.load(Ordering::Acquire)
    }

    pub async fn is_available(&self) -> bool {
        let now = Utc::now().timestamp_millis();
        if now < self.unavailable_until_ms.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.state.lock().await;
        if guard.instance.as_ref().is_some_and(|i| i.is_connected()) {
            return true;
        }
        resolve_chrome_executable_path().is_some()
    }

    async fn close_instance(&self, inst: Arc<dyn BrowserInstance>, reason: &str) {
        self.total_closes.fetch_add(1, Ordering::AcqRel);
        let timeout = Duration::from_millis(self.cfg.close_timeout_ms.max(200));
        let graceful = matches!(
            tokio::time::timeout(timeout, inst.close_gracefully()).await,
            Ok(true)
        );
        if !graceful {
            inst.force_kill().await;
        }
        debug!(reason, graceful, "local browser instance released");
    }

    pub async fn close(&self, reason: &str) -> bool {
        let inst = {
            let mut guard = self.state.lock().await;
            guard.idle_generation += 1;
            guard.pages_opened = 0;
            guard.launched_at = None;
            guard.instance.take()
        };
        if let Some(i) = inst {
            self.close_instance(i, reason).await;
            true
        } else {
            false
        }
    }

    pub async fn run_page(
        self: &Arc<Self>,
        req: &BrowserPageRequest,
    ) -> Result<BrowserRunOutcome, NetError> {
        if req.cancel.is_cancelled() {
            return Err(NetError::Cancelled);
        }
        let permit = tokio::select! {
            _ = req.cancel.cancelled() => return Err(NetError::Cancelled),
            p = self.semaphore.acquire() => p.map_err(|_| NetError::Transport("browser semaphore closed".into()))?,
        };
        self.active_pages.fetch_add(1, Ordering::AcqRel);

        let inst_opt = {
            let mut guard = self.state.lock().await;
            guard.idle_generation += 1;
            let existing = guard.instance.as_ref().cloned();
            match existing {
                Some(inst) if inst.is_connected() => {
                    guard.pages_opened += 1;
                    Some(inst)
                }
                Some(_) => {
                    guard.instance = None;
                    None
                }
                None => None,
            }
        };

        let instance = match inst_opt {
            Some(i) => Some(i),
            None => {
                let now = Utc::now().timestamp_millis();
                if now < self.unavailable_until_ms.load(Ordering::Acquire) {
                    None
                } else {
                    let mut guard = self.state.lock().await;
                    if let Some(existing) = guard.instance.as_ref().cloned() {
                        guard.pages_opened += 1;
                        Some(existing)
                    } else {
                        match self.launcher.launch().await {
                            Ok(Some(launched)) => {
                                self.total_launches.fetch_add(1, Ordering::AcqRel);
                                self.unavailable_until_ms.store(0, Ordering::Release);
                                guard.pages_opened = 1;
                                guard.launched_at = Some(Instant::now());
                                guard.instance = Some(Arc::clone(&launched));
                                Some(launched)
                            }
                            Ok(None) => {
                                self.unavailable_until_ms.store(
                                    now + self.cfg.unavailable_cooldown_ms,
                                    Ordering::Release,
                                );
                                None
                            }
                            Err(err) => {
                                warn!(error = %err, "failed to launch local headless browser; falling back to HTTP");
                                self.unavailable_until_ms.store(
                                    now + self.cfg.unavailable_cooldown_ms,
                                    Ordering::Release,
                                );
                                None
                            }
                        }
                    }
                }
            }
        };

        let res = match instance {
            None => Ok(BrowserRunOutcome::Unavailable),
            Some(ref inst) => {
                let provider = inst.provider_name().to_string();
                inst.run_page(req)
                    .await
                    .map(|output| BrowserRunOutcome::Ok { provider, output })
            }
        };

        let remaining_active = self.active_pages.fetch_sub(1, Ordering::AcqRel) - 1;
        drop(permit);

        if remaining_active == 0 {
            let (recycle_inst, schedule_gen) = {
                let mut guard = self.state.lock().await;
                let recycle = guard.pages_opened >= self.cfg.max_pages_per_browser
                    || guard
                        .launched_at
                        .is_some_and(|t| t.elapsed().as_millis() as u64 >= self.cfg.max_browser_lifetime_ms)
                    || self.cfg.idle_close_ms == 0;
                if recycle {
                    guard.idle_generation += 1;
                    guard.pages_opened = 0;
                    guard.launched_at = None;
                    (guard.instance.take(), None)
                } else if guard.instance.is_some() {
                    guard.idle_generation += 1;
                    (None, Some(guard.idle_generation))
                } else {
                    (None, None)
                }
            };
            if let Some(inst) = recycle_inst {
                self.close_instance(inst, "recycle").await;
            } else if let Some(expected_gen) = schedule_gen {
                let pool = Arc::clone(self);
                let delay = Duration::from_millis(self.cfg.idle_close_ms);
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    if pool.active_pages.load(Ordering::Acquire) > 0 {
                        return;
                    }
                    let inst = {
                        let mut guard = pool.state.lock().await;
                        if guard.idle_generation == expected_gen
                            && pool.active_pages.load(Ordering::Acquire) == 0
                        {
                            guard.pages_opened = 0;
                            guard.launched_at = None;
                            guard.instance.take()
                        } else {
                            None
                        }
                    };
                    if let Some(i) = inst {
                        pool.close_instance(i, "idle").await;
                    }
                });
            }
        }

        res
    }
}
