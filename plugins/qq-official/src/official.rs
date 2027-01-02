use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use an0_channel::{
    ChannelError, ChannelPlugin, ChannelSendResult, format_official_id_for_storage,
    normalize_platform_id_for_storage, strip_qq_official_attachment_tags,
};
use an0_protocol::{
    ChannelCapabilities, ChannelEvent, ChannelRegistration, MessageSegment, OutboundMessage,
    PlatformSource,
};
use crate::config::QqOfficialInstanceConfig;
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use dashmap::DashMap;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const PROD_API_BASE: &str = "https://api.sgroup.qq.com";
const SANDBOX_API_BASE: &str = "https://sandbox.api.sgroup.qq.com";
const TOKEN_ENDPOINT: &str = "https://bots.qq.com/app/getAppAccessToken";
const MSG_SEQ_TTL: Duration = Duration::from_secs(10 * 60);

/// Derives QQ Open Platform's 32-byte Ed25519 seed by repeating `client_secret` bytes to length 32.
pub fn derive_qq_webhook_signing_key(client_secret: &str) -> Result<SigningKey, ChannelError> {
    if client_secret.is_empty() {
        return Err(ChannelError::InvalidRequest(
            "QQ official client_secret must not be empty".into(),
        ));
    }
    let mut seed = [0u8; 32];
    let bytes = client_secret.as_bytes();
    for (i, slot) in seed.iter_mut().enumerate() {
        *slot = bytes[i % bytes.len()];
    }
    Ok(SigningKey::from_bytes(&seed))
}

/// Signs QQ Open Platform Webhook opcode `13` callback validation (`event_ts + plain_token`).
pub fn sign_webhook_validation(
    client_secret: &str,
    event_ts: &str,
    plain_token: &str,
) -> Result<String, ChannelError> {
    let key = derive_qq_webhook_signing_key(client_secret)?;
    let msg = format!("{event_ts}{plain_token}");
    let sig = key.sign(msg.as_bytes());
    Ok(hex::encode(sig.to_bytes()))
}

/// Verifies `X-Signature-Ed25519` + `X-Signature-Timestamp` on inbound QQ Official Webhook POSTs.
pub fn verify_webhook_signature(
    client_secret: &str,
    timestamp: &str,
    signature_hex: &str,
    body: &[u8],
) -> bool {
    let Ok(signing_key) = derive_qq_webhook_signing_key(client_secret) else {
        return false;
    };
    let Ok(sig_bytes) = hex::decode(signature_hex.trim()) else {
        return false;
    };
    let Ok(sig_arr): Result<[u8; 64], _> = sig_bytes.try_into() else {
        return false;
    };
    let sig = Signature::from_bytes(&sig_arr);
    let mut payload = Vec::with_capacity(timestamp.len() + body.len());
    payload.extend_from_slice(timestamp.as_bytes());
    payload.extend_from_slice(body);
    signing_key.verifying_key().verify(&payload, &sig).is_ok()
}

/// Per-`msg_id` passive reply `msg_seq` allocator (monotonically 1, 2, 3... with automatic TTL pruning).
#[derive(Default)]
pub struct PassiveMsgSeqTracker {
    entries: DashMap<String, (AtomicU32, Instant)>,
}

impl PassiveMsgSeqTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_seq(&self, msg_id: &str) -> u32 {
        if self.entries.len() > 2048 {
            self.entries
                .retain(|_, (_, created)| created.elapsed() < MSG_SEQ_TTL);
        }
        let entry = self
            .entries
            .entry(msg_id.to_string())
            .or_insert_with(|| (AtomicU32::new(0), Instant::now()));
        entry.0.fetch_add(1, Ordering::AcqRel) + 1
    }
}

/// Parses a QQ Open Platform v2 dispatch payload (`t` + `d`) into a normalized `ChannelEvent`.
/// Enforces Redline #15: every OpenID is normalized to uppercase and scoped to `bot_id`.
pub fn parse_qq_official_dispatch_event(
    event_name: &str,
    data: &Value,
    plugin_id: &str,
    bot_id: &str,
    master_open_ids: &HashSet<String>,
) -> Option<ChannelEvent> {
    let is_group = matches!(event_name, "GROUP_AT_MESSAGE_CREATE");
    let is_c2c = matches!(event_name, "C2C_MESSAGE_CREATE");
    if !is_group && !is_c2c {
        return None;
    }

    let raw_msg_id = data
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let raw_user_openid = data
        .get("author")
        .and_then(|a| {
            a.get("member_openid")
                .or_else(|| a.get("user_openid"))
                .or_else(|| a.get("id"))
        })
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw_user_openid.is_empty() {
        return None;
    }

    let norm_user = normalize_platform_id_for_storage(raw_user_openid);
    let prefixed_user = format_official_id_for_storage(&norm_user, bot_id, PlatformSource::QqOfficialBot);
    let group_id = if is_group {
        data.get("group_openid")
            .or_else(|| data.get("group_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|g| format_official_id_for_storage(g, bot_id, PlatformSource::QqOfficialBot))
    } else {
        None
    };

    let content_raw = data.get("content").and_then(Value::as_str).unwrap_or("");
    let cleaned_text = strip_qq_official_attachment_tags(content_raw);
    let mut segments = Vec::new();
    if !cleaned_text.is_empty() {
        segments.push(MessageSegment::Text { text: cleaned_text });
    }
    if let Some(atts) = data.get("attachments").and_then(Value::as_array) {
        for att in atts {
            let url = att
                .get("url")
                .and_then(Value::as_str)
                .map(|u| {
                    if u.starts_with("//") {
                        format!("https:{u}")
                    } else if u.starts_with("http://") || u.starts_with("https://") {
                        u.to_string()
                    } else {
                        format!("https://{u}")
                    }
                });
            let ctype = att
                .get("content_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            if ctype.starts_with("image/") || url.is_some() {
                segments.push(MessageSegment::Image {
                    url,
                    base64: None,
                    mime_type: (!ctype.is_empty()).then(|| ctype.to_string()),
                });
            }
        }
    }

    let is_master = master_open_ids.contains(&norm_user) || master_open_ids.contains(&prefixed_user);
    let nickname = data
        .get("author")
        .and_then(|a| a.get("username"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&norm_user)
        .to_string();

    let ts_ms = data
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());

    Some(ChannelEvent::Message {
        plugin_id: plugin_id.to_string(),
        bot_id: bot_id.to_string(),
        platform: PlatformSource::QqOfficialBot,
        message_id: raw_msg_id.clone(),
        group_id,
        user_id: prefixed_user,
        nickname,
        is_master,
        sender_role: None,
        timestamp_ms: ts_ms,
        segments,
        reply_context_token: (!raw_msg_id.is_empty()).then_some(raw_msg_id),
    })
}

struct CachedAccessToken {
    token: String,
    expires_at: Instant,
}

/// QQ Open Platform v2 HTTP API client (OAuth2 token cache, `msg_seq`, rich media upload, passive replies).
pub struct QqOfficialApiClient {
    app_id: String,
    client_secret: String,
    api_base: String,
    token_url: String,
    http: reqwest::Client,
    cached_token: Mutex<Option<CachedAccessToken>>,
    seq_tracker: PassiveMsgSeqTracker,
}

impl QqOfficialApiClient {
    pub fn new(
        app_id: impl Into<String>,
        client_secret: impl Into<String>,
        sandbox: bool,
    ) -> Self {
        Self::with_endpoints(
            app_id,
            client_secret,
            if sandbox { SANDBOX_API_BASE } else { PROD_API_BASE },
            TOKEN_ENDPOINT,
        )
    }

    pub fn with_endpoints(
        app_id: impl Into<String>,
        client_secret: impl Into<String>,
        api_base: impl Into<String>,
        token_url: impl Into<String>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .use_rustls_tls()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            app_id: app_id.into(),
            client_secret: client_secret.into(),
            api_base: api_base.into().trim_end_matches('/').to_string(),
            token_url: token_url.into(),
            http,
            cached_token: Mutex::new(None),
            seq_tracker: PassiveMsgSeqTracker::new(),
        }
    }

    pub fn seq_tracker(&self) -> &PassiveMsgSeqTracker {
        &self.seq_tracker
    }

    pub async fn get_access_token(&self) -> Result<String, ChannelError> {
        {
            let guard = self.cached_token.lock().await;
            if let Some(ref c) = *guard
                && Instant::now() < c.expires_at
            {
                return Ok(c.token.clone());
            }
        }
        let resp = self
            .http
            .post(&self.token_url)
            .json(&json!({
                "appId": self.app_id,
                "clientSecret": self.client_secret,
            }))
            .send()
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        let tok = val
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ChannelError::Other(format!("failed to obtain QQ official access_token: {val}"))
            })?
            .to_string();
        let expires_in = val
            .get("expires_in")
            .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(7200);
        let safe_ttl = expires_in.saturating_sub(60).max(30);
        *self.cached_token.lock().await = Some(CachedAccessToken {
            token: tok.clone(),
            expires_at: Instant::now() + Duration::from_secs(safe_ttl),
        });
        Ok(tok)
    }

    pub async fn get_gateway_url(&self) -> Result<String, ChannelError> {
        let tok = self.get_access_token().await?;
        let resp = self
            .http
            .get(format!("{}/gateway", self.api_base))
            .header("Authorization", format!("QQBot {tok}"))
            .send()
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        val.get("url")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| ChannelError::Other(format!("missing gateway url: {val}")))
    }

    fn strip_prefix<'a>(&self, target: &'a str) -> &'a str {
        target
            .strip_prefix(&format!("{}:", self.app_id))
            .or_else(|| target.strip_prefix(&format!("{}-", self.app_id)))
            .unwrap_or(target)
    }

    /// Uploads rich media (`file_type = 1` image) via `/v2/{groups,users}/{id}/files`.
    pub async fn upload_image_media(
        &self,
        is_group: bool,
        target_id: &str,
        image_url: Option<&str>,
        image_b64: Option<&str>,
    ) -> Result<String, ChannelError> {
        let tok = self.get_access_token().await?;
        let raw_target = self.strip_prefix(target_id);
        let scope = if is_group { "groups" } else { "users" };
        let endpoint = format!("{}/v2/{scope}/{raw_target}/files", self.api_base);
        let mut body = json!({
            "file_type": 1,
            "srv_send_msg": false,
        });
        if let Some(u) = image_url.filter(|s| !s.is_empty()) {
            body["url"] = json!(u);
        } else if let Some(b) = image_b64.filter(|s| !s.is_empty()) {
            body["file_data"] = json!(b);
        } else {
            return Err(ChannelError::InvalidRequest(
                "upload_image_media requires url or file_data".into(),
            ));
        }

        let resp = self
            .http
            .post(&endpoint)
            .header("Authorization", format!("QQBot {tok}"))
            .json(&body)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        val.get("file_info")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| ChannelError::Other(format!("media upload failed: {val}")))
    }

    pub async fn send_openapi_message(
        &self,
        msg: &OutboundMessage,
    ) -> Result<ChannelSendResult, ChannelError> {
        let tok = self.get_access_token().await?;
        let (is_group, target) = if let Some(g) = msg.target_group_id.as_deref().filter(|s| !s.is_empty()) {
            (true, self.strip_prefix(g))
        } else if let Some(u) = msg.target_user_id.as_deref().filter(|s| !s.is_empty()) {
            (false, self.strip_prefix(u))
        } else {
            return Err(ChannelError::InvalidRequest(
                "QQ official send_message requires group_openid or user_openid".into(),
            ));
        };

        let scope = if is_group { "groups" } else { "users" };
        let endpoint = format!("{}/v2/{scope}/{target}/messages", self.api_base);
        let passive_msg_id = msg
            .reply_context_token
            .as_deref()
            .or(msg.quote_message_id.as_deref())
            .filter(|s| !s.trim().is_empty());

        let text_body: String = msg
            .segments
            .iter()
            .filter_map(|s| match s {
                MessageSegment::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");

        let first_image = msg.segments.iter().find_map(|s| match s {
            MessageSegment::Image { url, base64, .. } => Some((url.as_deref(), base64.as_deref())),
            _ => None,
        });

        let mut payload = if let Some((img_url, img_b64)) = first_image {
            let file_info = self
                .upload_image_media(is_group, target, img_url, img_b64)
                .await?;
            json!({
                "msg_type": 7,
                "content": if text_body.is_empty() { " " } else { &text_body },
                "media": { "file_info": file_info }
            })
        } else {
            json!({
                "msg_type": 0,
                "content": text_body
            })
        };

        if let Some(mid) = passive_msg_id {
            let seq = self.seq_tracker.next_seq(mid);
            payload["msg_id"] = json!(mid);
            payload["msg_seq"] = json!(seq);
        }

        let resp = self
            .http
            .post(&endpoint)
            .header("Authorization", format!("QQBot {tok}"))
            .json(&payload)
            .send()
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .unwrap_or_else(|_| json!({ "status": "error", "http_status": status.as_u16() }));
        if !status.is_success() {
            return Ok(ChannelSendResult::from_raw(json!({
                "status": "failed",
                "retcode": status.as_u16(),
                "error": val,
            })));
        }
        Ok(ChannelSendResult::from_raw(val))
    }
}

/// Declarative capability matrix for QQ Official Bot adapters.
pub const fn qq_official_bot_capabilities() -> ChannelCapabilities {
    ChannelCapabilities::NO_URLS_IN_TEXT.union(ChannelCapabilities::OPAQUE_USER_ID)
}

/// Complete QQ Official Bot `ChannelPlugin` implementation.
pub struct QqOfficialPlugin {
    reg: ChannelRegistration,
    api: Arc<QqOfficialApiClient>,
    shutdown: CancellationToken,
    bg_task: Mutex<Option<JoinHandle<()>>>,
    bound_webhook_addr: Mutex<Option<SocketAddr>>,
}

impl QqOfficialPlugin {
    pub fn from_api_client(
        plugin_id: impl Into<String>,
        bot_id: impl Into<String>,
        display_name: impl Into<String>,
        api: Arc<QqOfficialApiClient>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            reg: ChannelRegistration {
                plugin_id: plugin_id.into(),
                bot_id: bot_id.into(),
                display_name: display_name.into(),
                platform: PlatformSource::QqOfficialBot,
                capabilities: qq_official_bot_capabilities().bits(),
                protocol_version: 2,
                exposed_tools: Vec::new(),
                tool_definitions: Vec::new(),
                skills: Vec::new(),
                prompt_instructions: vec![
                    "QQ 官方机器人平台禁止在消息中发送网址链接；引用网页来源时只写网站/媒体名称和文章标题，绝对不要输出 http://、https:// 或任何裸域名链接。".to_string(),
                ],
            },
            api,
            shutdown,
            bg_task: Mutex::new(None),
            bound_webhook_addr: Mutex::new(None),
        }
    }

    pub async fn bound_webhook_addr(&self) -> Option<SocketAddr> {
        *self.bound_webhook_addr.lock().await
    }

    pub fn api(&self) -> &Arc<QqOfficialApiClient> {
        &self.api
    }

    pub async fn start_from_config(
        cfg: QqOfficialInstanceConfig,
        event_tx: mpsc::UnboundedSender<ChannelEvent>,
        shutdown: CancellationToken,
    ) -> Result<Self, ChannelError> {
        let secret = cfg.effective_client_secret();
        if cfg.app_id.trim().is_empty() || secret.is_empty() {
            return Err(ChannelError::InvalidRequest(
                "QQ official bot requires non-empty `app_id` and `client_secret`".into(),
            ));
        }
        let bot_id = if cfg.bot_id.trim().is_empty() {
            cfg.app_id.trim().to_string()
        } else {
            cfg.bot_id.trim().to_string()
        };
        let api = Arc::new(QqOfficialApiClient::new(
            cfg.app_id.trim(),
            &secret,
            cfg.sandbox,
        ));
        let plugin = Self::from_api_client(
            if cfg.plugin_id.trim().is_empty() {
                "qq-official".to_string()
            } else {
                cfg.plugin_id.clone()
            },
            bot_id.clone(),
            if cfg.display_name.trim().is_empty() {
                "QQ Official Bot".to_string()
            } else {
                cfg.display_name.clone()
            },
            Arc::clone(&api),
            shutdown.clone(),
        );

        let master_set: HashSet<String> = cfg
            .master_open_ids
            .iter()
            .map(|s| normalize_platform_id_for_storage(s))
            .filter(|s| !s.is_empty())
            .collect();

        if cfg.mode.eq_ignore_ascii_case("webhook") {
            plugin
                .start_webhook_server(
                    &cfg.webhook_bind,
                    &cfg.webhook_path,
                    secret,
                    Arc::new(master_set),
                    event_tx,
                )
                .await?;
        } else {
            plugin
                .start_ws_gateway(Arc::new(master_set), event_tx)
                .await;
        }
        Ok(plugin)
    }

    pub async fn start_webhook_server(
        &self,
        bind: &str,
        path: &str,
        client_secret: String,
        master_set: Arc<HashSet<String>>,
        event_tx: mpsc::UnboundedSender<ChannelEvent>,
    ) -> Result<SocketAddr, ChannelError> {
        let listener = TcpListener::bind(bind)
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        *self.bound_webhook_addr.lock().await = Some(local_addr);

        #[derive(Clone)]
        struct HookState {
            plugin_id: String,
            bot_id: String,
            client_secret: String,
            master_set: Arc<HashSet<String>>,
            event_tx: mpsc::UnboundedSender<ChannelEvent>,
        }

        async fn webhook_handler(
            State(st): State<HookState>,
            headers: HeaderMap,
            body: Bytes,
        ) -> impl IntoResponse {
            let sig = headers
                .get("x-signature-ed25519")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .unwrap_or("");
            let ts = headers
                .get("x-signature-timestamp")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .unwrap_or("");

            let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
                return (StatusCode::BAD_REQUEST, "invalid json").into_response();
            };
            let op = payload.get("op").and_then(Value::as_u64).unwrap_or(0);

            // Fail-closed Ed25519 signature verification:
            // - Whenever signature header is present, it MUST verify cleanly.
            // - For ALL non-challenge payloads (`op != 13`), signature headers are MANDATORY.
            let require_sig = op != 13 || !sig.is_empty();
            if require_sig
                && (sig.is_empty()
                    || ts.is_empty()
                    || !verify_webhook_signature(&st.client_secret, ts, sig, &body))
            {
                return (StatusCode::UNAUTHORIZED, "invalid or missing signature").into_response();
            }

            // Opcode 13: QQ Open Platform Webhook callback URL validation
            if op == 13 {
                let d = payload.get("d").unwrap_or(&Value::Null);
                let plain_token = d.get("plain_token").and_then(Value::as_str).unwrap_or("");
                let event_ts = d.get("event_ts").and_then(Value::as_str).unwrap_or("");
                match sign_webhook_validation(&st.client_secret, event_ts, plain_token) {
                    Ok(signature) => {
                        return (
                            StatusCode::OK,
                            axum::Json(json!({
                                "plain_token": plain_token,
                                "signature": signature
                            })),
                        )
                            .into_response();
                    }
                    Err(_) => {
                        return (StatusCode::INTERNAL_SERVER_ERROR, "signing error").into_response();
                    }
                }
            }

            if op == 0
                && let Some(event_name) = payload.get("t").and_then(Value::as_str)
                && let Some(d) = payload.get("d")
                && let Some(ev) = parse_qq_official_dispatch_event(
                    event_name,
                    d,
                    &st.plugin_id,
                    &st.bot_id,
                    &st.master_set,
                )
            {
                let _ = st.event_tx.send(ev);
            }
            (StatusCode::OK, axum::Json(json!({ "op": 12, "d": 0 }))).into_response()
        }

        let route_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        let state = HookState {
            plugin_id: self.reg.plugin_id.clone(),
            bot_id: self.reg.bot_id.clone(),
            client_secret,
            master_set,
            event_tx,
        };
        let app = Router::new()
            .route(&route_path, post(webhook_handler))
            .with_state(state);
        let stop = self.shutdown.clone();
        let handle = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.cancelled().await })
                .await
            {
                warn!(error = %err, "QQ official webhook server exited with error");
            }
        });
        *self.bg_task.lock().await = Some(handle);
        info!(addr = %local_addr, path = %route_path, "QQ official bot webhook server listening");
        Ok(local_addr)
    }

    async fn start_ws_gateway(
        &self,
        master_set: Arc<HashSet<String>>,
        event_tx: mpsc::UnboundedSender<ChannelEvent>,
    ) {
        let api = Arc::clone(&self.api);
        let plugin_id = self.reg.plugin_id.clone();
        let bot_id = self.reg.bot_id.clone();
        let stop = self.shutdown.clone();

        let handle = tokio::spawn(async move {
            let mut backoff_secs = 2u64;
            while !stop.is_cancelled() {
                let gw_url = match api.get_gateway_url().await {
                    Ok(u) => u,
                    Err(err) => {
                        debug!(error = %err, backoff_secs, "QQ official get_gateway failed; retrying");
                        tokio::select! {
                            _ = stop.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                        }
                        backoff_secs = (backoff_secs * 2).min(30);
                        continue;
                    }
                };
                let tok = match api.get_access_token().await {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                match tokio_tungstenite::connect_async(&gw_url).await {
                    Ok((ws, _)) => {
                        backoff_secs = 2;
                        info!(bot_id = %bot_id, "QQ official WS gateway connected");
                        let (mut sink, mut stream) = ws.split();
                        let mut seq: Option<u64> = None;
                        let mut hb_ms = 41_250u64;
                        let mut identified = false;
                        let mut hb_interval = tokio::time::interval(Duration::from_millis(hb_ms));

                        loop {
                            tokio::select! {
                                _ = stop.cancelled() => break,
                                _ = hb_interval.tick(), if identified => {
                                    let hb = json!({ "op": 1, "d": seq });
                                    if sink.send(TungMsg::Text(hb.to_string().into())).await.is_err() {
                                        break;
                                    }
                                }
                                msg = stream.next() => {
                                    let Some(Ok(TungMsg::Text(txt))) = msg else { break };
                                    let Ok(val) = serde_json::from_str::<Value>(&txt) else { continue };
                                    if let Some(s) = val.get("s").and_then(Value::as_u64) {
                                        seq = Some(s);
                                    }
                                    match val.get("op").and_then(Value::as_u64).unwrap_or(99) {
                                        10 => {
                                            hb_ms = val
                                                .get("d")
                                                .and_then(|d| d.get("heartbeat_interval"))
                                                .and_then(Value::as_u64)
                                                .unwrap_or(41_250)
                                                .max(5000);
                                            hb_interval = tokio::time::interval(Duration::from_millis(hb_ms));
                                            // Identify with GROUP_AND_C2C_EVENT intent (1 << 25)
                                            let ident = json!({
                                                "op": 2,
                                                "d": {
                                                    "token": format!("QQBot {tok}"),
                                                    "intents": 1u64 << 25,
                                                    "shard": [0, 1]
                                                }
                                            });
                                            if sink.send(TungMsg::Text(ident.to_string().into())).await.is_err() {
                                                break;
                                            }
                                            identified = true;
                                        }
                                        0 => {
                                            if let Some(ev_name) = val.get("t").and_then(Value::as_str)
                                                && let Some(d) = val.get("d")
                                                && let Some(ev) = parse_qq_official_dispatch_event(
                                                    ev_name, d, &plugin_id, &bot_id, &master_set
                                                )
                                            {
                                                let _ = event_tx.send(ev);
                                            }
                                        }
                                        7 | 9 => break,
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        debug!(error = %err, backoff_secs, "QQ official WS connect failed; retrying");
                    }
                }
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        });
        *self.bg_task.lock().await = Some(handle);
    }
}

#[async_trait]
impl ChannelPlugin for QqOfficialPlugin {
    fn registration(&self) -> ChannelRegistration {
        self.reg.clone()
    }

    async fn send_message(&self, msg: OutboundMessage) -> Result<ChannelSendResult, ChannelError> {
        self.api.send_openapi_message(&msg).await
    }

    async fn call_action(&self, action: &str, _params: Value) -> Result<Value, ChannelError> {
        Err(ChannelError::Unsupported(format!(
            "QQ Official Bot does not support arbitrary OneBot action `{action}`"
        )))
    }

    async fn shutdown(&self) {
        self.shutdown.cancel();
        if let Some(h) = self.bg_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
    }
}
