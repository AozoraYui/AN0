#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_config::{ConfigStore, MobileWsConfig, ModelGroup, RegistrationMode, RuntimePaths};
use an0_llm::{
    ChatTurn, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse, ModelPoolView,
    ModelTestOutcome, ModelTestTarget, QuickIntentOptions, TokenUsage,
};
use an0_mobile_ws::{MobileWsOptions, MobileWsServer};
use an0_storage::{AccountStore, An0Db, HistoryMediaStore};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;

const ONE_BY_ONE_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=";
const GENERATED_PNG_DATA_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

struct DeterministicLlm {
    delay_ms: u64,
}

#[async_trait]
impl LlmBackend for DeterministicLlm {
    async fn make_request(
        &self,
        _turns: &[ChatTurn],
        opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        if self.delay_ms > 0 && opts.stage.starts_with("mobile_chat") {
            tokio::select! {
                _ = opts.cancel.cancelled() => return Err(LlmError::Cancelled),
                _ = tokio::time::sleep(Duration::from_millis(self.delay_ms)) => {}
            }
        }
        if opts.stage.contains("safety") {
            return Ok(LlmResponse {
                data: r#"{"decision":"allow","confidence":0.99,"categories":[]}"#.into(),
                model_id: "review-model".into(),
                provider_id: "mock".into(),
                finish_reason: Some("stop".into()),
                usage: None,
                elapsed_ms: 1,
                ..Default::default()
            });
        }
        if opts.request_type == LlmRequestType::Image {
            return Ok(LlmResponse {
                data: GENERATED_PNG_DATA_URI.into(),
                model_id: format!("vendor/{}-image-model", opts.model_group.as_str()),
                provider_id: "mock".into(),
                finish_reason: Some("stop".into()),
                usage: Some(TokenUsage {
                    prompt_tokens: Some(15),
                    completion_tokens: Some(9),
                    total_tokens: Some(24),
                    reasoning_tokens: None,
                }),
                elapsed_ms: 5,
                ..Default::default()
            });
        }
        Ok(LlmResponse {
            data: "## 测试回复\n\n**正常响应**".into(),
            model_id: "vendor/final-chat-model".into(),
            provider_id: "mock".into(),
            finish_reason: Some("stop".into()),
            usage: Some(TokenUsage {
                prompt_tokens: Some(42),
                completion_tokens: Some(18),
                total_tokens: Some(60),
                reasoning_tokens: None,
            }),
            elapsed_ms: 5,
            ..Default::default()
        })
    }

    async fn quick_intent_request(
        &self,
        _turns: &[ChatTurn],
        _opts: &QuickIntentOptions,
        _validator: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
    ) -> Result<Option<LlmResponse>, LlmError> {
        Ok(None)
    }

    fn has_intent_models(&self) -> bool {
        false
    }
    fn has_multimodal_intent_model(&self) -> bool {
        false
    }
    fn model_pool_view(&self) -> ModelPoolView {
        ModelPoolView {
            default_group: ModelGroup::Flash,
            available_chat: vec![ModelGroup::Flash, ModelGroup::Pro],
            available_draw: vec![ModelGroup::Flash, ModelGroup::Pro],
            supports_gif_output: BTreeMap::new(),
        }
    }
    fn model_group_status_snapshot(&self) -> Value {
        json!({
            "default_group": "flash",
            "groups": {
                "flash": {
                    "chat": [{
                        "id": "m1", "model_id": "vendor/final-chat-model", "alias": "m1",
                        "provider_id": "p1", "provider": "Mock", "multimodal": true,
                        "disabled": false, "success_count": 1, "fail_count": 0, "avg_latency_ms": 120, "last_used": 1000
                    }],
                    "draw": [{
                        "id": "d1", "model_id": "vendor/flash-image-model", "alias": "d1",
                        "provider_id": "p1", "provider": "Mock", "multimodal": true,
                        "disabled": false, "success_count": 0, "fail_count": 0, "avg_latency_ms": 0, "last_used": 0
                    }]
                },
                "pro": { "chat": [], "draw": [] },
                "ultra": { "chat": [], "draw": [] }
            },
            "providers": []
        })
    }
    fn list_model_test_targets(&self) -> Vec<ModelTestTarget> {
        Vec::new()
    }
    async fn test_model(
        &self,
        reference: &str,
        _request_type: Option<LlmRequestType>,
        _prompt: Option<&str>,
        _timeout_ms: Option<u64>,
        _cancel: CancellationToken,
        _persist_now: bool,
    ) -> ModelTestOutcome {
        ModelTestOutcome {
            success: true,
            cancelled: false,
            ambiguous: false,
            error: None,
            provider: Some("Mock".into()),
            provider_id: Some("p1".into()),
            model_id: Some(reference.into()),
            model_key: Some("m1".into()),
            alias: None,
            request_type: "chat".into(),
            elapsed_ms: 12,
            multimodal: true,
            data: Some("ok".into()),
            usage: None,
            candidates: Vec::new(),
        }
    }
}

struct TestHarness {
    _tmp: TempDir,
    server: MobileWsServer,
    access_token: String,
    secrets: Arc<Mutex<Vec<(String, String)>>>,
}

async fn start_harness(cfg_fn: impl FnOnce(&mut MobileWsConfig), llm_delay_ms: u64) -> TestHarness {
    let tmp = TempDir::new().unwrap();
    let mut paths = RuntimePaths::from_root(tmp.path());
    paths.config_template_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    let config_store = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let account_store = Arc::new(AccountStore::open(tmp.path().join("account.db")).unwrap());
    let db = Arc::new(An0Db::open(tmp.path().join("an0.db")).unwrap());
    let media_store = Arc::new(HistoryMediaStore::new(
        tmp.path().join("pictures"),
        tmp.path().join("ai_pictures"),
    ));

    let mut cfg = MobileWsConfig {
        enabled: true,
        port: 0,
        draw_image_enabled: true,
        max_auth_per_minute: 120,
        max_handshakes_per_minute: 120,
        registration_mode: RegistrationMode::Open,
        registration_enabled: true,
        ..MobileWsConfig::default()
    };
    cfg_fn(&mut cfg);

    let secrets: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let sec_cb = Arc::clone(&secrets);
    let server = MobileWsServer::start(
        config_store,
        Arc::new(DeterministicLlm { delay_ms: llm_delay_ms }),
        account_store,
        db,
        media_store,
        MobileWsOptions {
            config_override: Some(cfg),
            mobile_ws_config_file: Some(tmp.path().join("mobile_ws.yaml")),
            secret_writer: Some(Arc::new(move |label, secret| {
                sec_cb.lock().unwrap().push((label.to_string(), secret.to_string()));
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let access_token = server.initial_access_key().created_token.clone().unwrap();
    TestHarness { _tmp: tmp, server, access_token, secrets }
}

async fn ws_connect(
    url: &str,
    bearer: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::Error,
> {
    let mut req = url.into_client_request().unwrap();
    if let Some(tok) = bearer {
        req.headers_mut()
            .insert("Authorization", format!("Bearer {tok}").parse().unwrap());
    }
    for (k, v) in extra_headers {
        req.headers_mut().insert(
            http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    let (ws, _) = tokio_tungstenite::connect_async(req).await?;
    Ok(ws)
}

async fn recv_json(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for frame")
        .expect("stream ended")
        .expect("ws error");
    let Message::Text(txt) = msg else {
        panic!("expected text frame, got {msg:?}");
    };
    serde_json::from_str(&txt).unwrap()
}

#[tokio::test]
async fn upgrade_security_enforces_401_403_and_trust_proxy() {
    let h = start_harness(|c| c.trust_proxy = true, 0).await;
    let url = h.server.ws_url();

    // Missing proxy headers -> 403 invalid_proxy
    let err = ws_connect(&url, Some(&h.access_token), &[]).await.unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
        panic!("expected HTTP rejection, got {err:?}");
    };
    assert_eq!(resp.status(), 403);
    assert_eq!(resp.headers()["x-an0-reject-reason"], "invalid_proxy");

    // Comma-chained XFF -> 403 invalid_proxy
    let err = ws_connect(
        &url,
        Some(&h.access_token),
        &[("x-forwarded-proto", "https"), ("x-forwarded-for", "1.1.1.1, 2.2.2.2")],
    )
    .await
    .unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
        panic!("expected HTTP 403");
    };
    assert_eq!(resp.status(), 403);

    // Wrong bearer -> 401 server_access_denied + WWW-Authenticate
    let err = ws_connect(
        &url,
        Some("wrong-token"),
        &[("x-forwarded-proto", "https"), ("x-forwarded-for", "203.0.113.5")],
    )
    .await
    .unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
        panic!("expected HTTP 401");
    };
    assert_eq!(resp.status(), 401);
    assert_eq!(resp.headers()["x-an0-reject-reason"], "server_access_denied");
    assert!(resp.headers().contains_key("www-authenticate"));

    // Disallowed Origin -> 403 invalid_endpoint
    let err = ws_connect(
        &url,
        Some(&h.access_token),
        &[
            ("origin", "https://evil.example"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-for", "203.0.113.5"),
        ],
    )
    .await
    .unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
        panic!("expected HTTP 403");
    };
    assert_eq!(resp.status(), 403);
    assert_eq!(resp.headers()["x-an0-reject-reason"], "invalid_endpoint");

    // Valid trusted proxy + valid bearer -> 101 + server.hello
    let mut ws = ws_connect(
        &url,
        Some(&h.access_token),
        &[("x-forwarded-proto", "https"), ("x-forwarded-for", "203.0.113.5")],
    )
    .await
    .unwrap();
    let hello = recv_json(&mut ws).await;
    assert_eq!(hello["type"], "server.hello");
    assert_eq!(hello["protocol"], 3);
    assert_eq!(hello["limits"]["max_output_image_bytes"], 16_777_216);
    assert_eq!(hello["features"].as_object().unwrap().len(), 46);
    assert_eq!(hello["features"]["structured_interaction"], false);

    h.server.shutdown().await;
}

#[tokio::test]
async fn end_to_end_chunked_upload_chat_draw_only_history_sync_and_admin_enrollment() {
    let h = start_harness(|_| {}, 0).await;
    let url = h.server.ws_url();

    let mut ws = ws_connect(&url, Some(&h.access_token), &[]).await.unwrap();
    let _hello = recv_json(&mut ws).await;

    // Strict schema check: explicit null rejected with invalid_field_type
    ws.send(Message::Text(r#"{"type":"chat.send","request_id":"r0","text":null}"#.into()))
        .await
        .unwrap();
    let bad = recv_json(&mut ws).await;
    assert_eq!(bad["type"], "chat.error");
    assert_eq!(bad["code"], "invalid_field_type");

    // Register
    ws.send(Message::Text(
        json!({
            "type": "account.register",
            "request_id": "reg-1",
            "username": "alice_rust",
            "password": "StrongPassword#2026",
            "device_name": "Pixel"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let authed = recv_json(&mut ws).await;
    assert_eq!(authed["type"], "account.authenticated");
    assert_eq!(authed["account"]["role"], "user");

    // Chunked image upload + draw_only
    let png_bytes = BASE64_STD.decode(ONE_BY_ONE_PNG_B64).unwrap();
    ws.send(Message::Text(
        json!({
            "type": "chat.image_upload.start",
            "request_id": "draw-1",
            "images": [{ "mime_type": "image/png", "size_bytes": png_bytes.len() }]
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let ready = recv_json(&mut ws).await;
    assert_eq!(ready["type"], "chat.image_upload.ready");
    let upload_id = ready["upload_id"].as_str().unwrap().to_string();

    ws.send(Message::Text(
        json!({
            "type": "chat.image_upload.chunk",
            "request_id": "draw-1",
            "upload_id": upload_id,
            "image_index": 0,
            "offset": 0,
            "data": ONE_BY_ONE_PNG_B64
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let completed = recv_json(&mut ws).await;
    assert_eq!(completed["type"], "chat.image_upload.completed");

    ws.send(Message::Text(
        json!({
            "type": "chat.send",
            "request_id": "draw-1",
            "text": "画樱花",
            "upload_id": upload_id,
            "draw_only": true,
            "draw_model_group": "pro"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let mut saw_image_end = false;
    let mut done_frame = Value::Null;
    for _ in 0..16 {
        let f = recv_json(&mut ws).await;
        if f["type"] == "chat.image.end" {
            saw_image_end = true;
        }
        if f["type"] == "chat.done" {
            done_frame = f;
            break;
        }
    }
    assert!(saw_image_end);
    assert_eq!(done_frame["draw_only"], true);
    assert_eq!(done_frame["model_id"], "vendor/pro-image-model");
    assert_eq!(done_frame["usage"]["input_tokens"], 15);
    assert_eq!(done_frame["usage"]["output_tokens"], 9);

    // Sync manifest & range
    ws.send(Message::Text(
        json!({ "type": "chat.history.sync_manifest", "request_id": "sm-1", "scope": "all" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let manifest = recv_json(&mut ws).await;
    assert_eq!(manifest["type"], "chat.history.sync_manifest");
    assert_eq!(manifest["total_count"], 2);
    assert_eq!(manifest["bucket_size"], 200);
    assert_eq!(manifest["buckets"].as_array().unwrap().len(), 1);

    // Admin enrollment flow
    ws.send(Message::Text(
        json!({ "type": "admin.enrollment.request", "request_id": "enr-1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let pending = recv_json(&mut ws).await;
    assert_eq!(pending["type"], "admin.enrollment.pending");
    let code = h.secrets.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(code.len(), 12);

    ws.send(Message::Text(
        json!({ "type": "admin.enrollment.confirm", "request_id": "enr-2", "code": code })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let mut got_completed = false;
    let mut got_role_changed = false;
    for _ in 0..2 {
        let f = recv_json(&mut ws).await;
        if f["type"] == "account.role_changed" {
            assert_eq!(f["account"]["role"], "admin");
            got_role_changed = true;
        }
        if f["type"] == "admin.enrollment.completed" {
            assert_eq!(f["account"]["role"], "admin");
            got_completed = true;
        }
    }
    assert!(got_role_changed && got_completed);

    // Create invite & connect using onboarding temporary access code
    ws.send(Message::Text(
        json!({ "type": "admin.invite.create", "request_id": "inv-1", "note": "friend", "max_uses": 1 })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let inv_created = recv_json(&mut ws).await;
    assert_eq!(inv_created["type"], "admin.invite.created");
    let inv_access = inv_created["invite"]["access_code"].as_str().unwrap().to_string();
    let inv_code = inv_created["invite"]["invite_code"].as_str().unwrap().to_string();

    let mut ws2 = ws_connect(&url, Some(&inv_access), &[]).await.unwrap();
    let hello2 = recv_json(&mut ws2).await;
    assert_eq!(hello2["onboarding_only"], true);
    assert_eq!(hello2["authentication"], json!(["account.login", "account.register"]));

    ws2.send(Message::Text(
        json!({
            "type": "account.register",
            "request_id": "reg-2",
            "username": "bob_invited",
            "password": "BobPassword#2026",
            "invite_code": inv_code
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let bob_auth = recv_json(&mut ws2).await;
    assert_eq!(bob_auth["type"], "account.authenticated");
    assert!(bob_auth["client_access_code"].as_str().unwrap().len() >= 32);

    h.server.shutdown().await;
}

#[tokio::test]
async fn disconnect_grace_reattaches_in_flight_task_and_syncs_token_version() {
    let h = start_harness(|_| {}, 400).await;
    let url = h.server.ws_url();

    let mut ws = ws_connect(&url, Some(&h.access_token), &[]).await.unwrap();
    let _ = recv_json(&mut ws).await;
    ws.send(Message::Text(
        json!({
            "type": "account.register",
            "request_id": "reg-g",
            "username": "grace_user",
            "password": "GracePassword#2026"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let authed = recv_json(&mut ws).await;
    let tok1 = authed["session"]["token"].as_str().unwrap().to_string();

    // Start slow chat, wait for chat.started, then abruptly drop socket!
    ws.send(Message::Text(
        json!({ "type": "chat.send", "request_id": "slow-1", "text": "slow question" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let started = recv_json(&mut ws).await;
    assert_eq!(started["type"], "chat.started");
    drop(ws);

    // Reconnect and resume session (rotates token_version 1 -> 2) before slow task finishes!
    tokio::time::sleep(Duration::from_millis(60)).await;
    let mut ws2 = ws_connect(&url, Some(&h.access_token), &[]).await.unwrap();
    let _ = recv_json(&mut ws2).await;
    ws2.send(Message::Text(
        json!({ "type": "account.session", "request_id": "res-1", "token": tok1 })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let resumed = recv_json(&mut ws2).await;
    assert_eq!(resumed["type"], "account.authenticated");

    // Reattached task MUST deliver `chat.done` on the new socket using updated token_version!
    let mut done = Value::Null;
    for _ in 0..8 {
        let f = recv_json(&mut ws2).await;
        if f["type"] == "chat.done" {
            done = f;
            break;
        }
    }
    assert_eq!(done["type"], "chat.done");
    assert_eq!(done["request_id"], "slow-1");
    assert_eq!(done["saved"], true);

    h.server.shutdown().await;
}

#[tokio::test]
async fn unauth_ping_does_not_extend_auth_timeout_and_cancel_interrupts_in_flight() {
    // 1. Auth timeout = 1s: sending ping at 400ms MUST NOT extend auth deadline!
    let h_timeout = start_harness(|c| c.auth_timeout_seconds = 1, 0).await;
    let mut ws = ws_connect(&h_timeout.server.ws_url(), Some(&h_timeout.access_token), &[])
        .await
        .unwrap();
    let _ = recv_json(&mut ws).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    ws.send(Message::Text(json!({ "type": "ping", "id": "p1" }).to_string().into()))
        .await
        .unwrap();
    let pong = recv_json(&mut ws).await;
    assert_eq!(pong["type"], "pong");
    assert_eq!(pong["id"], "p1");
    let timeout_err = recv_json(&mut ws).await;
    assert_eq!(timeout_err["type"], "error");
    assert_eq!(timeout_err["code"], "authentication_timeout");
    h_timeout.server.shutdown().await;

    // 2. Instant chat.cancel + draw presets broadcast + models.group_status + admin.models.test streaming
    let h = start_harness(|_| {}, 2000).await;
    let url = h.server.ws_url();
    let mut ws_a = ws_connect(&url, Some(&h.access_token), &[]).await.unwrap();
    let _ = recv_json(&mut ws_a).await;
    ws_a.send(Message::Text(
        json!({
            "type": "account.register",
            "request_id": "reg-a",
            "username": "admin_alice",
            "password": "AdminPassword#2026"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_a).await;

    // Start slow chat and cancel immediately
    ws_a.send(Message::Text(
        json!({ "type": "chat.send", "request_id": "cancel-me", "text": "slow prompt" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert_eq!(recv_json(&mut ws_a).await["type"], "chat.started");
    ws_a.send(Message::Text(
        json!({ "type": "chat.cancel", "request_id": "cancel-me" }).to_string().into(),
    ))
    .await
    .unwrap();
    let cancelled = recv_json(&mut ws_a).await;
    assert_eq!(cancelled["type"], "chat.cancelled");
    assert_eq!(cancelled["request_id"], "cancel-me");

    // Promote ws_a to admin, verify models.group_status & admin.models.test streaming + draw preset broadcast to ws_b
    ws_a.send(Message::Text(
        json!({ "type": "admin.enrollment.request", "request_id": "e1" }).to_string().into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_a).await;
    let code = h.secrets.lock().unwrap().last().unwrap().1.clone();
    ws_a.send(Message::Text(
        json!({ "type": "admin.enrollment.confirm", "request_id": "e2", "code": code })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_a).await;
    let _ = recv_json(&mut ws_a).await;

    // Connect second user ws_b to observe draw.presets broadcast
    let mut ws_b = ws_connect(&url, Some(&h.access_token), &[]).await.unwrap();
    let _ = recv_json(&mut ws_b).await;
    ws_b.send(Message::Text(
        json!({
            "type": "account.register",
            "request_id": "reg-b",
            "username": "viewer_bob",
            "password": "ViewerPassword#2026"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_b).await;

    // Upsert draw preset as admin -> ws_a gets admin.draw_preset.saved, ws_b gets broadcast draw.presets!
    ws_a.send(Message::Text(
        json!({
            "type": "admin.draw_preset.upsert",
            "request_id": "dp-1",
            "command": "ruststyle",
            "name": "Rust 赛博风格",
            "aliases": ["rs"],
            "prompt": "cyberpunk crab watercolor"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let saved = recv_json(&mut ws_a).await;
    assert_eq!(saved["type"], "admin.draw_preset.saved", "unexpected frame: {saved}");
    assert_eq!(saved["action"], "created");
    let broadcast = recv_json(&mut ws_b).await;
    assert_eq!(broadcast["type"], "draw.presets");
    assert!(
        broadcast["presets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["command"] == "ruststyle")
    );

    // Streaming admin.models.test
    ws_a.send(Message::Text(
        json!({ "type": "admin.models.test", "request_id": "mt-1", "category": "chat", "group": "flash" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let mut saw_started = false;
    let mut saw_result = false;
    let mut saw_done = false;
    for _ in 0..8 {
        let f = recv_json(&mut ws_a).await;
        match f["type"].as_str().unwrap_or("") {
            "admin.models.test.started" => saw_started = true,
            "admin.models.test.result" => saw_result = true,
            "admin.models.test.done" => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_started && saw_result && saw_done);

    h.server.shutdown().await;
}

struct AgentFlowLlm {
    final_turn_saw_obs: Arc<std::sync::atomic::AtomicBool>,
    final_turn_saw_vector: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl LlmBackend for AgentFlowLlm {
    async fn make_request(
        &self,
        turns: &[ChatTurn],
        opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        let mk = |text: String| LlmResponse {
            data: text,
            model_id: "vendor/agent-model".into(),
            provider_id: "mock".into(),
            finish_reason: Some("stop".into()),
            usage: Some(TokenUsage {
                prompt_tokens: Some(30),
                completion_tokens: Some(15),
                total_tokens: Some(45),
                reasoning_tokens: None,
            }),
            elapsed_ms: 4,
            ..Default::default()
        };
        if opts.stage.contains("safety") {
            return Ok(mk(r#"{"decision":"allow","confidence":0.99,"categories":[]}"#.into()));
        }
        if opts.stage.starts_with("tool_discovery") {
            return Ok(mk(
                r#"{"mode":"task","tools":["shell_exec"],"confidence":0.95,"should_ask_user":false,"reason":"need shell"}"#
                    .into(),
            ));
        }
        if opts.stage.starts_with("mobile_tool_plan") {
            return Ok(mk(
                r#"{"need_tools":true,"task_kind":"single_step","requires_followup_check":false,"tool_plan":[{"tool":"shell_exec","params":{"command":"echo m2_ws_ok"}}]}"#
                    .into(),
            ));
        }
        if opts.stage.contains("observer") || opts.stage.contains("verify") {
            return Ok(mk(
                r#"{"completion_status":"ready","summary":"命令执行完成","last_observation":"echo m2_ws_ok 输出成功"}"#
                    .into(),
            ));
        }
        // Native ReAct mode: on step 1 (when tools are offered and no tool_result yet), emit native shell_exec tool_call.
        if opts.stage.starts_with("mobile_chat_native") {
            let tool_results: Vec<String> = turns
                .iter()
                .flat_map(|t| t.parts.iter())
                .filter_map(|p| match p {
                    an0_llm::ContentPart::ToolResult(tr) => Some(tr.content.clone()),
                    _ => None,
                })
                .collect();
            if tool_results.is_empty() && !opts.tools.is_empty() {
                let mut r = mk(String::new());
                r.finish_reason = Some("tool_calls".into());
                r.tool_calls = vec![an0_llm::ToolCallBlock {
                    id: "call_m2_shell".into(),
                    name: "shell_exec".into(),
                    arguments_json: r#"{"command":"echo m2_ws_ok"}"#.into(),
                    provider_extra: None,
                }];
                return Ok(r);
            }
            let joined_tool_results = tool_results.join("\n");
            let joined_text = turns
                .iter()
                .flat_map(|t| t.parts.iter())
                .filter_map(|p| match p {
                    an0_llm::ContentPart::Text(s) => Some(s.as_str()),
                    an0_llm::ContentPart::ToolResult(tr) => Some(tr.content.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if joined_tool_results.contains("m2_ws_ok")
                && !joined_tool_results.contains("已拒绝")
                && !joined_tool_results.contains("未批准")
            {
                self.final_turn_saw_obs
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            if joined_text.contains("东京机房主节点") {
                self.final_turn_saw_vector
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            let reply = if joined_tool_results.contains("已拒绝")
                || joined_tool_results.contains("未批准")
            {
                "收到，你已拒绝执行该服务器命令，我已中止操作。".to_string()
            } else {
                "命令已执行完成，输出为 `m2_ws_ok`。".to_string()
            };
            return Ok(mk(reply));
        }

        // Final chat reply (legacy mode): verify observations & semantic memory were injected!
        let joined = turns
            .iter()
            .flat_map(|t| t.parts.iter())
            .filter_map(|p| match p {
                an0_llm::ContentPart::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if joined.contains("工具：shell_exec（ok）") && joined.contains("m2_ws_ok") {
            self.final_turn_saw_obs
                .store(true, std::sync::atomic::Ordering::Release);
        }
        if joined.contains("东京机房主节点") {
            self.final_turn_saw_vector
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let reply = if joined.contains("已拒绝") || joined.contains("未批准") {
            "收到，你已拒绝执行该服务器命令，我已中止操作。".to_string()
        } else {
            "命令已执行完成，输出为 `m2_ws_ok`。".to_string()
        };
        Ok(mk(reply))
    }

    async fn quick_intent_request(
        &self,
        _turns: &[ChatTurn],
        _opts: &QuickIntentOptions,
        _validator: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
    ) -> Result<Option<LlmResponse>, LlmError> {
        Ok(None)
    }

    fn has_intent_models(&self) -> bool {
        false
    }
    fn has_multimodal_intent_model(&self) -> bool {
        false
    }
    fn model_pool_view(&self) -> ModelPoolView {
        ModelPoolView {
            default_group: ModelGroup::Flash,
            available_chat: vec![ModelGroup::Flash, ModelGroup::Pro],
            available_draw: vec![ModelGroup::Flash],
            supports_gif_output: BTreeMap::new(),
        }
    }
    fn model_group_status_snapshot(&self) -> Value {
        json!({ "default_group": "flash", "groups": {}, "providers": [] })
    }
    fn list_model_test_targets(&self) -> Vec<ModelTestTarget> {
        Vec::new()
    }
    async fn test_model(
        &self,
        reference: &str,
        _request_type: Option<LlmRequestType>,
        _prompt: Option<&str>,
        _timeout_ms: Option<u64>,
        _cancel: CancellationToken,
        _persist_now: bool,
    ) -> ModelTestOutcome {
        ModelTestOutcome {
            success: true,
            cancelled: false,
            ambiguous: false,
            error: None,
            provider: Some("Mock".into()),
            provider_id: Some("p1".into()),
            model_id: Some(reference.into()),
            model_key: Some("m1".into()),
            alias: None,
            request_type: "chat".into(),
            elapsed_ms: 5,
            multimodal: true,
            data: Some("ok".into()),
            usage: None,
            candidates: Vec::new(),
        }
    }
}

#[tokio::test]
async fn m2_interactive_approval_agent_tools_and_parallel_vector_recall() {
    let tmp = TempDir::new().unwrap();
    let mut paths = RuntimePaths::from_root(tmp.path());
    paths.config_template_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(
        paths.config_file("models_config.yaml"),
        r#"
providers:
  - id: p1
    name: Mock
    base_url: "http://127.0.0.1:1/v1"
    api_key: "sk-test"
models:
  - id: m1
    provider: p1
model_groups:
  flash:
    chat_models: [m1]
---
enable_shell_exec: true
vector_memory:
  enabled: true
"#,
    )
    .unwrap();

    let config_store = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let account_store = Arc::new(AccountStore::open(tmp.path().join("account.db")).unwrap());
    let db = Arc::new(An0Db::open(tmp.path().join("an0.db")).unwrap());
    let media_store = Arc::new(HistoryMediaStore::new(
        tmp.path().join("pictures"),
        tmp.path().join("ai_pictures"),
    ));
    let vec_store = Arc::new(an0_vector::VectorStore::open(tmp.path().join("vectors.db")).unwrap());
    let embedder = Arc::new(an0_vector::DeterministicHashEmbedder::new("eval-m2", 64));
    let vector_engine = Arc::new(an0_vector::VectorMemoryEngine::new(
        Arc::clone(&config_store),
        Arc::clone(&db),
        vec_store,
        Some(embedder),
    ));

    let saw_obs = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_vec = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let llm = Arc::new(AgentFlowLlm {
        final_turn_saw_obs: Arc::clone(&saw_obs),
        final_turn_saw_vector: Arc::clone(&saw_vec),
    });

    let secrets: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let sec_cb = Arc::clone(&secrets);
    let cfg = MobileWsConfig {
        enabled: true,
        port: 0,
        registration_mode: RegistrationMode::Open,
        registration_enabled: true,
        max_auth_per_minute: 120,
        max_handshakes_per_minute: 120,
        ..MobileWsConfig::default()
    };

    let server = MobileWsServer::start(
        config_store,
        llm,
        account_store,
        Arc::clone(&db),
        media_store,
        MobileWsOptions {
            config_override: Some(cfg),
            mobile_ws_config_file: Some(tmp.path().join("mobile_ws.yaml")),
            secret_writer: Some(Arc::new(move |l, s| {
                sec_cb.lock().unwrap().push((l.to_string(), s.to_string()));
            })),
            vector: Some(Arc::clone(&vector_engine)),
            enable_agent_tools: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let access_token = server.initial_access_key().created_token.clone().unwrap();

    let mut ws = ws_connect(&server.ws_url(), Some(&access_token), &[])
        .await
        .unwrap();
    let _ = recv_json(&mut ws).await;

    // Register & promote to admin
    ws.send(Message::Text(
        json!({
            "type": "account.register",
            "request_id": "m2-reg",
            "username": "m2_admin",
            "password": "AdminPassword#2026"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let authed = recv_json(&mut ws).await;
    let account_id = authed["account"]["id"].as_str().unwrap().to_string();
    let owner_key = format!("mobile_{account_id}");

    // Seed a semantic memory record for this admin user
    db.upsert_user_profile(&owner_key, "运维偏好：东京机房主节点位于 ap-northeast-1")
        .await
        .unwrap();
    vector_engine
        .migrate_from_sqlite(an0_vector::MigrationOptions::default())
        .await
        .unwrap();

    ws.send(Message::Text(
        json!({ "type": "admin.enrollment.request", "request_id": "m2-e1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws).await;
    let code = secrets.lock().unwrap().last().unwrap().1.clone();
    ws.send(Message::Text(
        json!({ "type": "admin.enrollment.confirm", "request_id": "m2-e2", "code": code })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws).await;
    let _ = recv_json(&mut ws).await;

    // 1. Send admin chat with approval_mode="ask" -> expect chat.approval.required -> approve -> execute shell -> chat.done
    ws.send(Message::Text(
        json!({
            "type": "chat.send",
            "request_id": "m2-ask-1",
            "text": "请帮我执行 shell 命令检查东京机房主节点状态",
            "approval_mode": "ask"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let mut approval_id = String::new();
    let mut saw_resolved = false;
    let mut saw_memory_step = false;
    let mut done_frame = Value::Null;
    for _ in 0..30 {
        let f = recv_json(&mut ws).await;
        match f["type"].as_str().unwrap_or("") {
            "chat.approval.required" => {
                assert_eq!(f["tool"], "shell_exec");
                assert_eq!(f["timeout_ms"], 180_000);
                approval_id = f["approval_id"].as_str().unwrap().to_string();
                ws.send(Message::Text(
                    json!({
                        "type": "chat.approval.decision",
                        "request_id": "m2-ask-1",
                        "approval_id": approval_id,
                        "decision": "approve"
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
            "chat.approval.resolved" => {
                assert_eq!(f["approval_id"], approval_id);
                assert_eq!(f["decision"], "approve");
                saw_resolved = true;
            }
            "chat.progress" => {
                if f["step"]["kind"] == "memory" {
                    saw_memory_step = true;
                }
            }
            "chat.done" => {
                done_frame = f;
                break;
            }
            _ => {}
        }
    }
    assert!(!approval_id.is_empty(), "expected chat.approval.required frame");
    assert!(saw_resolved, "expected chat.approval.resolved frame");
    assert!(saw_memory_step, "expected parallel vector memory process step");
    assert_eq!(done_frame["type"], "chat.done");
    assert_eq!(done_frame["saved"], true);
    let done_steps = done_frame["process_steps"].as_array().unwrap();
    assert!(!done_steps.is_empty());
    assert!(
        done_steps.iter().any(|s| {
            s["kind"] == "memory"
                && s["entries"]
                    .as_array()
                    .is_some_and(|e| e.iter().any(|x| x["content"].as_str().unwrap_or("").contains("东京机房主节点")))
        }),
        "expected untruncated semantic memory entries in process_steps: {done_frame}"
    );
    assert!(
        done_steps.iter().any(|s| {
            s["tool"] == "shell_exec"
                && s["status"] == "completed"
                && s["approval_status"] == "approved"
                && s["approval_id"] == approval_id
                && s["result_preview"].as_str().unwrap_or("").contains("m2_ws_ok")
        }),
        "expected rich approval metadata & result_preview on tool step: {done_frame}"
    );
    assert!(saw_obs.load(std::sync::atomic::Ordering::Acquire), "final chat turn must receive shell_exec observation");
    assert!(saw_vec.load(std::sync::atomic::Ordering::Acquire), "final chat turn must receive parallel vector memory");

    // 2. Reject flow: approval_mode="ask" -> reject -> command NOT executed, chat.done still completes cleanly
    saw_obs.store(false, std::sync::atomic::Ordering::Release);
    ws.send(Message::Text(
        json!({
            "type": "chat.send",
            "request_id": "m2-ask-2",
            "text": "再执行一次 shell 命令检查状态",
            "approval_mode": "ask"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let mut reject_done = Value::Null;
    for _ in 0..30 {
        let f = recv_json(&mut ws).await;
        match f["type"].as_str().unwrap_or("") {
            "chat.approval.required" => {
                let aid = f["approval_id"].as_str().unwrap().to_string();
                ws.send(Message::Text(
                    json!({
                        "type": "chat.approval.decision",
                        "request_id": "m2-ask-2",
                        "approval_id": aid,
                        "decision": "reject"
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
            "chat.done" => {
                reject_done = f;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(reject_done["type"], "chat.done");
    assert!(!saw_obs.load(std::sync::atomic::Ordering::Acquire), "rejected shell_exec must NOT execute");
    assert!(
        reject_done["process_steps"]
            .as_array()
            .is_some_and(|steps| steps.iter().any(|s| s["tool"] == "shell_exec" && s["status"] == "rejected")),
        "expected rejected shell_exec step in process_steps: {reject_done}"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn m4_multi_device_task_hub_cross_device_approval_draft_sync_and_workspace_file_io() {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct M4HubLlm {
        saw_workspace_attachment: Arc<AtomicBool>,
    }

    #[async_trait]
    impl LlmBackend for M4HubLlm {
        async fn make_request(
            &self,
            turns: &[ChatTurn],
            opts: &LlmRequestOptions,
        ) -> Result<LlmResponse, LlmError> {
            let joined: String = turns
                .iter()
                .flat_map(|t| t.parts.iter())
                .filter_map(|p| match p {
                    an0_llm::ContentPart::Text(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if opts.stage.starts_with("mobile_chat_native") {
                let has_tool_result = turns.iter().any(|t| {
                    t.parts
                        .iter()
                        .any(|p| matches!(p, an0_llm::ContentPart::ToolResult(_)))
                });
                if !has_tool_result && !opts.tools.is_empty() && joined.contains("需要审批") {
                    return Ok(LlmResponse {
                        data: String::new(),
                        model_id: "m4-mock".into(),
                        provider_id: "mock".into(),
                        finish_reason: Some("tool_calls".into()),
                        usage: None,
                        elapsed_ms: 2,
                        tool_calls: vec![an0_llm::ToolCallBlock {
                            id: "call_m4_shell".into(),
                            name: "shell_exec".into(),
                            arguments_json: r#"{"command":"echo m4_cross_device_ok"}"#.into(),
                            provider_extra: None,
                        }],
                        reasoning_content: None,
                    });
                }
                if joined.contains(".an0_mobile_io/") && joined.contains("reports/metrics.csv") {
                    self.saw_workspace_attachment.store(true, Ordering::Release);
                }
                return Ok(LlmResponse {
                    data: "M4 协同与文件 I/O 执行完成。".to_string(),
                    model_id: "m4-mock".into(),
                    provider_id: "mock".into(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                    elapsed_ms: 2,
                    ..Default::default()
                });
            }
            let data = if opts.stage.contains("safety") {
                r#"{"decision":"allow","confidence":0.99,"categories":[]}"#.to_string()
            } else if opts.stage.starts_with("tool_discovery") {
                if joined.contains("需要审批") {
                    r#"{"mode":"task","tools":["shell_exec"],"confidence":0.95,"should_ask_user":false,"reason":"need shell"}"#.to_string()
                } else {
                    r#"{"mode":"chat","tools":[],"confidence":0.95,"should_ask_user":false,"reason":"chat"}"#.to_string()
                }
            } else if opts.stage.starts_with("mobile_tool_plan") {
                if joined.contains("需要审批") {
                    r#"{"need_tools":true,"task_kind":"single_step","requires_followup_check":false,"tool_plan":[{"tool":"shell_exec","params":{"command":"echo m4_cross_device_ok"}}]}"#.to_string()
                } else {
                    r#"{"need_tools":false,"task_kind":"chat","requires_followup_check":false,"tool_plan":[]}"#.to_string()
                }
            } else if opts.stage.contains("observer") || opts.stage.contains("verify") {
                r#"{"completion_status":"ready","summary":"done","last_observation":"m4_cross_device_ok"}"#.to_string()
            } else {
                if joined.contains(".an0_mobile_io/") && joined.contains("reports/metrics.csv") {
                    self.saw_workspace_attachment.store(true, Ordering::Release);
                }
                "M4 协同与文件 I/O 执行完成。".to_string()
            };
            Ok(LlmResponse {
                data,
                model_id: "m4-mock".into(),
                provider_id: "mock".into(),
                finish_reason: Some("stop".into()),
                usage: None,
                elapsed_ms: 2,
                ..Default::default()
            })
        }

        async fn quick_intent_request(
            &self,
            _turns: &[ChatTurn],
            _opts: &QuickIntentOptions,
            _validator: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
        ) -> Result<Option<LlmResponse>, LlmError> {
            Ok(None)
        }

        fn has_intent_models(&self) -> bool {
            false
        }
        fn has_multimodal_intent_model(&self) -> bool {
            false
        }
        fn model_pool_view(&self) -> ModelPoolView {
            ModelPoolView {
                default_group: ModelGroup::Flash,
                available_chat: vec![ModelGroup::Flash, ModelGroup::Pro],
                available_draw: vec![],
                supports_gif_output: BTreeMap::new(),
            }
        }
        fn model_group_status_snapshot(&self) -> Value {
            json!({})
        }
        fn list_model_test_targets(&self) -> Vec<ModelTestTarget> {
            Vec::new()
        }
        async fn test_model(
            &self,
            reference: &str,
            _request_type: Option<LlmRequestType>,
            _prompt: Option<&str>,
            _timeout_ms: Option<u64>,
            _cancel: CancellationToken,
            _persist_now: bool,
        ) -> ModelTestOutcome {
            DeterministicLlm { delay_ms: 0 }
                .test_model(reference, None, None, None, CancellationToken::new(), false)
                .await
        }
    }

    let tmp = TempDir::new().unwrap();
    let mut paths = RuntimePaths::from_root(tmp.path());
    paths.config_template_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(
        paths.config_file("models_config.yaml"),
        r#"providers:
  - id: p1
    name: Mock
    base_url: "http://127.0.0.1:1/v1"
    api_key: "sk-test"
models:
  - id: m1
    provider: p1
model_groups:
  flash:
    chat_models: [m1]
---
enable_shell_exec: true
"#,
    )
    .unwrap();
    let config_store = Arc::new(ConfigStore::load(paths).unwrap());
    let db = Arc::new(An0Db::open(tmp.path().join("an0.db")).unwrap());
    let account_store = Arc::new(AccountStore::open(tmp.path().join("account.db")).unwrap());
    let media_store = Arc::new(HistoryMediaStore::new(
        tmp.path().join("pictures"),
        tmp.path().join("ai_pictures"),
    ));
    let saw_ws_attach = Arc::new(AtomicBool::new(false));
    let llm: Arc<dyn LlmBackend> = Arc::new(M4HubLlm {
        saw_workspace_attachment: Arc::clone(&saw_ws_attach),
    });

    let secrets: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let secrets_c = Arc::clone(&secrets);
    let ws_cfg = MobileWsConfig {
        enabled: true,
        port: 0,
        registration_mode: RegistrationMode::Open,
        registration_enabled: true,
        max_connections_per_account: 4,
        ..Default::default()
    };

    let server = MobileWsServer::start(
        Arc::clone(&config_store),
        llm,
        Arc::clone(&account_store),
        Arc::clone(&db),
        media_store,
        MobileWsOptions {
            config_override: Some(ws_cfg),
            mobile_ws_config_file: Some(tmp.path().join("mobile_ws.yaml")),
            secret_writer: Some(Arc::new(move |label, secret| {
                secrets_c
                    .lock()
                    .unwrap()
                    .push((label.to_string(), secret.to_string()));
            })),
            enable_agent_tools: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let access_key = server
        .initial_access_key()
        .created_token
        .clone()
        .unwrap();

    // Connect Device A (admin), Device B (same admin), and Device C (regular non-admin user)
    let mut ws_a = ws_connect(&server.ws_url(), Some(&access_key), &[]).await.unwrap();
    let hello_a = recv_json(&mut ws_a).await;
    assert_eq!(hello_a["protocol"], 3);
    assert_eq!(hello_a["features"]["multi_device_sync"], true);
    assert_eq!(hello_a["features"]["cross_device_approval"], true);
    assert_eq!(hello_a["features"]["draft_sync"], true);
    assert_eq!(hello_a["features"]["workspace_file_io"], true);

    ws_a.send(Message::Text(
        json!({
            "type": "account.register",
            "request_id": "m4-reg-a",
            "username": "m4_admin",
            "password": "AdminPassword#2027",
            "device_name": "Phone-A"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_a).await;

    // Enroll m4_admin as admin
    ws_a.send(Message::Text(
        json!({ "type": "admin.enrollment.request", "request_id": "m4-enr-1" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_a).await;
    let enr_code = secrets.lock().unwrap().last().unwrap().1.clone();
    ws_a.send(Message::Text(
        json!({ "type": "admin.enrollment.confirm", "request_id": "m4-enr-2", "code": enr_code })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_a).await;
    let _ = recv_json(&mut ws_a).await;

    // Device B logs into the SAME admin account and subscribes to TaskHub
    let mut ws_b = ws_connect(&server.ws_url(), Some(&access_key), &[]).await.unwrap();
    let _ = recv_json(&mut ws_b).await;
    ws_b.send(Message::Text(
        json!({
            "type": "account.login",
            "request_id": "m4-login-b",
            "username": "m4_admin",
            "password": "AdminPassword#2027",
            "device_name": "Tablet-B"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_b).await;
    ws_b.send(Message::Text(
        json!({ "type": "sync.task.subscribe", "request_id": "m4-sub-b" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let sub_b = recv_json(&mut ws_b).await;
    assert_eq!(sub_b["type"], "sync.task.subscribed");

    // Device C registers as a NON-admin separate account and also subscribes (must NEVER see Account A!)
    let mut ws_c = ws_connect(&server.ws_url(), Some(&access_key), &[]).await.unwrap();
    let _ = recv_json(&mut ws_c).await;
    ws_c.send(Message::Text(
        json!({
            "type": "account.register",
            "request_id": "m4-reg-c",
            "username": "m4_regular",
            "password": "UserPassword#2027",
            "device_name": "Other-C"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_c).await;
    ws_c.send(Message::Text(
        json!({ "type": "sync.task.subscribe", "request_id": "m4-sub-c" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let _ = recv_json(&mut ws_c).await;

    // 1. Cross-Device Draft Sync (Device A updates -> Device B receives sync.draft.changed)
    ws_a.send(Message::Text(
        json!({
            "type": "sync.draft.update",
            "request_id": "m4-dr-1",
            "text": "待发送的长草稿内容",
            "model_group": "pro",
            "cursor_pos": 9
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let dr_a = recv_json(&mut ws_a).await;
    assert_eq!(dr_a["type"], "sync.draft.state");
    assert_eq!(dr_a["draft"]["revision"], 1);
    let dr_b = recv_json(&mut ws_b).await;
    assert_eq!(dr_b["type"], "sync.draft.changed");
    assert_eq!(dr_b["draft"]["text"], "待发送的长草稿内容");
    assert_eq!(dr_b["draft"]["updated_by_device"], "Phone-A");

    // 2. Cross-Device Live Task Progress & Interactive Approval (Device A starts -> Device B approves!)
    ws_a.send(Message::Text(
        json!({
            "type": "chat.send",
            "request_id": "m4-task-1",
            "text": "请帮我执行 shell 命令，需要审批",
            "approval_mode": "ask"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    // Device B waits for `chat.approval.required` and approves from Device B!
    let mut b_saw_started = false;
    let mut b_approval_id = String::new();
    let mut b_saw_resolved = false;
    let mut b_done = Value::Null;
    for _ in 0..30 {
        let f = recv_json(&mut ws_b).await;
        match f["type"].as_str().unwrap_or("") {
            "chat.started" => {
                assert_eq!(f["request_id"], "m4-task-1");
                b_saw_started = true;
            }
            "chat.approval.required" => {
                assert_eq!(f["tool"], "shell_exec");
                b_approval_id = f["approval_id"].as_str().unwrap().to_string();
                ws_b.send(Message::Text(
                    json!({
                        "type": "chat.approval.decision",
                        "request_id": "m4-task-1",
                        "approval_id": b_approval_id,
                        "decision": "approve"
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
            "chat.approval.resolved" => {
                assert_eq!(f["approval_id"], b_approval_id);
                assert_eq!(f["decision"], "approve");
                b_saw_resolved = true;
            }
            "chat.done" => {
                b_done = f;
                break;
            }
            _ => {}
        }
    }
    assert!(b_saw_started, "Device B must receive mirrored chat.started");
    assert!(!b_approval_id.is_empty(), "Device B must receive chat.approval.required");
    assert!(b_saw_resolved, "Device B must receive chat.approval.resolved");
    assert_eq!(b_done["type"], "chat.done");

    // Device A MUST also have received `chat.approval.resolved` and `chat.done`!
    let mut a_saw_resolved = false;
    let mut a_done = Value::Null;
    for _ in 0..30 {
        let f = recv_json(&mut ws_a).await;
        match f["type"].as_str().unwrap_or("") {
            "chat.approval.resolved" => a_saw_resolved = true,
            "chat.done" => {
                a_done = f;
                break;
            }
            _ => {}
        }
    }
    assert!(a_saw_resolved, "Originating Device A must see cross-device approval resolution");
    assert_eq!(a_done["type"], "chat.done");
    assert!(
        a_done["process_steps"]
            .as_array()
            .is_some_and(|steps| steps.iter().any(|s| {
                s["tool"] == "shell_exec"
                    && s["status"] == "completed"
                    && s["result_preview"].as_str().unwrap_or("").contains("m4_cross_device_ok")
            })),
        "shell_exec approved from Device B must execute and reflect in process_steps: {a_done}"
    );

    // 3. Non-admin Device C MUST be rejected from workspace file I/O (and received ZERO leaked frames from Account A!)
    ws_c.send(Message::Text(
        json!({
            "type": "workspace.file.list",
            "request_id": "m4-c-forbid"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let c_resp = recv_json(&mut ws_c).await;
    assert_eq!(c_resp["type"], "error");
    assert_eq!(c_resp["request_id"], "m4-c-forbid");
    assert_eq!(c_resp["code"], "forbidden");

    // 4. Admin Mobile Workspace File I/O: chunked upload -> list -> traversal/sensitive rejection -> chat attach -> download -> delete
    // Security checks: traversal & sensitive config files MUST fail on both upload and workspace download
    for (idx, bad_path) in ["../escape.txt", ".env", "models_config.yaml", "channels.yaml"]
        .iter()
        .enumerate()
    {
        ws_a.send(Message::Text(
            json!({
                "type": "workspace.file.upload.start",
                "request_id": format!("bad-path-{idx}"),
                "path": bad_path,
                "size_bytes": 10
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let err_f = recv_json(&mut ws_a).await;
        assert_eq!(err_f["type"], "error");
        assert_eq!(err_f["code"], "invalid_workspace_path", "must block {bad_path}");
    }
    ws_a.send(Message::Text(
        json!({
            "type": "workspace.file.download",
            "request_id": "bad-dl-cfg",
            "path": "config/models_config.yaml",
            "scope": "workspace"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let bad_dl = recv_json(&mut ws_a).await;
    assert_eq!(bad_dl["type"], "error");
    assert_eq!(bad_dl["code"], "invalid_workspace_path");

    // Chunked upload of `reports/metrics.csv` in 2 chunks
    let payload = b"node,cpu_pct,mem_mb\ntokyo-1,42.5,2048\nosaka-2,18.0,1024\n";
    let expected_sha = hex::encode(Sha256::digest(payload));
    let split = 20usize;

    ws_a.send(Message::Text(
        json!({
            "type": "workspace.file.upload.start",
            "request_id": "m4-up-1",
            "path": "reports/metrics.csv",
            "size_bytes": payload.len() as u64,
            "overwrite": true
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let up_ready = recv_json(&mut ws_a).await;
    assert_eq!(up_ready["type"], "workspace.file.upload.ready");
    let up_id = up_ready["upload_id"].as_str().unwrap().to_string();

    ws_a.send(Message::Text(
        json!({
            "type": "workspace.file.upload.chunk",
            "request_id": "m4-up-c1",
            "upload_id": up_id,
            "offset": 0,
            "data": BASE64_STD.encode(&payload[..split])
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let acc1 = recv_json(&mut ws_a).await;
    assert_eq!(acc1["type"], "workspace.file.upload.chunk_accepted");
    assert_eq!(acc1["next_offset"], split as u64);

    ws_a.send(Message::Text(
        json!({
            "type": "workspace.file.upload.chunk",
            "request_id": "m4-up-c2",
            "upload_id": up_id,
            "offset": split as u64,
            "data": BASE64_STD.encode(&payload[split..])
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let comp = recv_json(&mut ws_a).await;
    assert_eq!(comp["type"], "workspace.file.upload.completed");
    assert_eq!(comp["sha256"], expected_sha);

    // Uploading again to the same path with overwrite=false MUST return workspace_file_exists
    ws_a.send(Message::Text(
        json!({
            "type": "workspace.file.upload.start",
            "request_id": "m4-up-dup",
            "path": "reports/metrics.csv",
            "size_bytes": 10,
            "overwrite": false
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let dup_err = recv_json(&mut ws_a).await;
    assert_eq!(dup_err["type"], "error");
    assert_eq!(dup_err["code"], "workspace_file_exists");

    // List sandbox subdirectory
    ws_a.send(Message::Text(
        json!({
            "type": "workspace.file.list",
            "request_id": "m4-ls-1",
            "dir": "reports"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let ls = recv_json(&mut ws_a).await;
    assert_eq!(ls["type"], "workspace.file.list");
    assert_eq!(ls["files"].as_array().unwrap().len(), 1);
    assert_eq!(ls["files"][0]["path"], "reports/metrics.csv");

    // Attach uploaded file to `chat.send` -> model prompt sees authorized workspace path
    ws_a.send(Message::Text(
        json!({
            "type": "chat.send",
            "request_id": "m4-chat-file",
            "text": "请分析我上传的指标文件",
            "workspace_files": ["reports/metrics.csv"]
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        let f = recv_json(&mut ws_a).await;
        if f["type"] == "chat.done" {
            break;
        }
    }
    assert!(
        saw_ws_attach.load(Ordering::Acquire),
        "chat turn must include authorized sandbox workspace file reference"
    );

    // Download the file back via chunked streaming and verify exact bytes & SHA-256
    ws_a.send(Message::Text(
        json!({
            "type": "workspace.file.download",
            "request_id": "m4-dl-1",
            "path": "reports/metrics.csv"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let mut dl_bytes = Vec::new();
    let mut dl_sha = String::new();
    loop {
        let f = recv_json(&mut ws_a).await;
        match f["type"].as_str().unwrap_or("") {
            "workspace.file.download.start" => {
                assert_eq!(f["size_bytes"], payload.len() as u64);
                dl_sha = f["sha256"].as_str().unwrap().to_string();
            }
            "workspace.file.download.chunk" => {
                let raw = BASE64_STD.decode(f["data"].as_str().unwrap()).unwrap();
                dl_bytes.extend_from_slice(&raw);
            }
            "workspace.file.download.end" => {
                assert_eq!(f["sha256"], expected_sha);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(dl_bytes, payload);
    assert_eq!(dl_sha, expected_sha);

    // Delete file cleanly — server returns sandbox-relative path matching `workspace.file.list`
    ws_a.send(Message::Text(
        json!({
            "type": "workspace.file.delete",
            "request_id": "m4-del-1",
            "path": "reports/metrics.csv"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let del = recv_json(&mut ws_a).await;
    assert_eq!(del["type"], "workspace.file.deleted");
    assert_eq!(del["path"], "reports/metrics.csv");

    // Phase V3-0: No fixed 64 MiB upload cap — >64 MiB upload handshake succeeds when disk has space
    ws_a.send(Message::Text(
        json!({
            "type": "workspace.file.upload.start",
            "request_id": "m4-up-large",
            "path": "big_archive.tar.zst",
            "size_bytes": 100_u64 * 1024 * 1024,
            "overwrite": true
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let large_ready = recv_json(&mut ws_a).await;
    assert_eq!(large_ready["type"], "workspace.file.upload.ready");

    server.shutdown().await;
}

#[tokio::test]
async fn system_events_admin_stream_query_ack_and_non_admin_guard() {
    let tmp = TempDir::new().unwrap();
    let mut paths = RuntimePaths::from_root(tmp.path());
    paths.config_template_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    let mut cfg = MobileWsConfig {
        enabled: true,
        port: 0,
        draw_image_enabled: false,
        max_auth_per_minute: 120,
        max_handshakes_per_minute: 120,
        registration_mode: RegistrationMode::Open,
        registration_enabled: true,
        ..MobileWsConfig::default()
    };
    let config_store = Arc::new(ConfigStore::load(paths).unwrap());
    let account_store = Arc::new(AccountStore::open(tmp.path().join("account.db")).unwrap());
    let db = Arc::new(An0Db::open(tmp.path().join("an0.db")).unwrap());
    let media_store = Arc::new(HistoryMediaStore::new(
        tmp.path().join("pics"),
        tmp.path().join("ai_pics"),
    ));
    let event_bus = an0_storage::SystemEventBus::open_in_memory().unwrap();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let admin_acct = account_store
        .register("evadmin", "AdminPass123!", "AdminPhone", "test", now_ms)
        .await
        .unwrap();
    cfg.admin_account_ids = vec![admin_acct.account.id.clone()];

    let server = MobileWsServer::start(
        config_store,
        Arc::new(DeterministicLlm { delay_ms: 0 }),
        account_store,
        db,
        media_store,
        MobileWsOptions {
            config_override: Some(cfg),
            mobile_ws_config_file: Some(tmp.path().join("mobile_ws.yaml")),
            secret_writer: Some(Arc::new(|_, _| {})),
            event_bus: Some(Arc::clone(&event_bus)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let access_token = server.initial_access_key().created_token.clone().unwrap();

    // Connect admin + normal user
    let mut ws_admin = ws_connect(&server.ws_url(), Some(&access_token), &[]).await.unwrap();
    let hello = recv_json(&mut ws_admin).await;
    assert_eq!(hello["type"], "server.hello");
    assert_eq!(hello["features"]["system_events"], true);

    ws_admin
        .send(Message::Text(
            json!({
                "type": "account.login",
                "request_id": "adm-login",
                "username": "evadmin",
                "password": "AdminPass123!",
                "device_name": "AdminPhone"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let login_ok = recv_json(&mut ws_admin).await;
    assert_eq!(login_ok["type"], "account.authenticated");

    let mut ws_user = ws_connect(&server.ws_url(), Some(&access_token), &[]).await.unwrap();
    let _ = recv_json(&mut ws_user).await;
    ws_user
        .send(Message::Text(
            json!({
                "type": "account.register",
                "request_id": "usr-reg",
                "username": "evuser",
                "password": "UserPass123!",
                "device_name": "UserPhone"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let usr_ok = recv_json(&mut ws_user).await;
    assert_eq!(usr_ok["type"], "account.authenticated");

    // Non-admin must be rejected with admin_required
    ws_user
        .send(Message::Text(
            json!({ "type": "admin.events.list", "request_id": "usr-ev-list" })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let denied = recv_json(&mut ws_user).await;
    assert_eq!(denied["type"], "error");
    assert_eq!(denied["code"], "forbidden");

    // Emit a critical event -> admin receives real-time `system.event` push
    event_bus.emit(
        an0_storage::NewSystemEvent::new(
            an0_storage::EventCategory::LlmFailover,
            an0_storage::EventSeverity::Critical,
            "an0-llm",
            "全部模型候选耗尽",
        )
        .with_dedup_key("test:pool_exhausted"),
    );

    let mut saw_critical_push = false;
    let mut critical_id = 0_i64;
    for _ in 0..8 {
        let f = recv_json(&mut ws_admin).await;
        if f["type"] == "system.event"
            && f["event"]["severity"] == "critical"
            && f["event"]["summary"] == "全部模型候选耗尽"
        {
            saw_critical_push = true;
            critical_id = f["event"]["id"].as_i64().unwrap();
            assert!(f["unacked_alert_count"].as_i64().unwrap() >= 1);
            break;
        }
    }
    assert!(saw_critical_push, "admin must receive live system.event push");

    // Admin queries filtered events
    ws_admin
        .send(Message::Text(
            json!({
                "type": "admin.events.list",
                "request_id": "adm-ev-list",
                "category": "llm_failover",
                "unacked_only": true,
                "limit": 20
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let list_res = loop {
        let f = recv_json(&mut ws_admin).await;
        if f["type"] == "admin.events.list.result" {
            break f;
        }
    };
    assert_eq!(list_res["events"].as_array().unwrap().len(), 1);
    assert_eq!(list_res["events"][0]["id"], critical_id);
    // 2 unacked alerts: 1 security warn from non-admin probe + 1 critical llm_failover
    assert_eq!(list_res["unacked_alert_count"], 2);

    // Admin acks the critical event
    ws_admin
        .send(Message::Text(
            json!({
                "type": "admin.events.ack",
                "request_id": "adm-ev-ack",
                "event_id": critical_id
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let ack_res = loop {
        let f = recv_json(&mut ws_admin).await;
        if f["type"] == "admin.events.ack.result" {
            break f;
        }
    };
    assert_eq!(ack_res["acked_count"], 1);
    assert_eq!(ack_res["unacked_alert_count"], 1);

    // Admin acks all remaining events
    ws_admin
        .send(Message::Text(
            json!({
                "type": "admin.events.ack",
                "request_id": "adm-ev-ack-all",
                "ack_all": true
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let ack_all_res = loop {
        let f = recv_json(&mut ws_admin).await;
        if f["type"] == "admin.events.ack.result" {
            break f;
        }
    };
    assert!(ack_all_res["acked_count"].as_u64().unwrap() >= 1);
    assert_eq!(ack_all_res["unacked_alert_count"], 0);

    server.shutdown().await;
}

#[tokio::test]
async fn mobile_ws_accepts_svg_ico_webp_and_apng_uploads_end_to_end() {
    let h = start_harness(|_| {}, 0).await;
    let mut ws = ws_connect(&h.server.ws_url(), Some(&h.access_token), &[])
        .await
        .unwrap();
    let _hello = recv_json(&mut ws).await;

    // Register & authenticate a standard user
    ws.send(Message::Text(
        json!({
            "type": "account.register",
            "request_id": "reg-img-formats",
            "username": "imgtester",
            "password": "StrongPassword!123",
            "device_name": "Xiaomi"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let authed = recv_json(&mut ws).await;
    assert_eq!(authed["type"], "account.authenticated");

    // 1. SVG
    let svg_bytes = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><circle cx="16" cy="16" r="14" fill="#10B981"/></svg>"##.to_vec();

    // 2. ICO (16x16 RGBA encoded via `image` crate)
    let rgba = image::RgbaImage::from_pixel(16, 16, image::Rgba([40, 180, 255, 255]));
    let dyn_img = image::DynamicImage::ImageRgba8(rgba);
    let mut ico_bytes = Vec::new();
    dyn_img
        .write_to(&mut std::io::Cursor::new(&mut ico_bytes), image::ImageFormat::Ico)
        .unwrap();

    // 3. WebP (static RGBA)
    let mut webp_bytes = Vec::new();
    dyn_img
        .write_to(&mut std::io::Cursor::new(&mut webp_bytes), image::ImageFormat::WebP)
        .unwrap();

    // 4. PNG declared with `image/apng` alias (verifies alias normalization end-to-end)
    let png_bytes = BASE64_STD.decode(ONE_BY_ONE_PNG_B64).unwrap();

    let test_images: Vec<(&str, Vec<u8>)> = vec![
        ("image/svg+xml", svg_bytes),
        ("image/vnd.microsoft.icon", ico_bytes),
        ("image/webp", webp_bytes),
        ("image/apng", png_bytes),
    ];

    // Chunked upload all 4 formats in a single turn
    let decls: Vec<Value> = test_images
        .iter()
        .map(|(mime, b)| json!({ "mime_type": mime, "size_bytes": b.len() }))
        .collect();
    ws.send(Message::Text(
        json!({
            "type": "chat.image_upload.start",
            "request_id": "multi-fmt-1",
            "images": decls
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let ready = recv_json(&mut ws).await;
    assert_eq!(ready["type"], "chat.image_upload.ready");
    let upload_id = ready["upload_id"].as_str().unwrap().to_string();

    for (idx, (_mime, bytes)) in test_images.iter().enumerate() {
        ws.send(Message::Text(
            json!({
                "type": "chat.image_upload.chunk",
                "request_id": "multi-fmt-1",
                "upload_id": upload_id,
                "image_index": idx,
                "offset": 0,
                "data": BASE64_STD.encode(bytes)
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let ack = recv_json(&mut ws).await;
        if idx + 1 == test_images.len() {
            assert_eq!(ack["type"], "chat.image_upload.completed");
        } else {
            assert_eq!(ack["type"], "chat.image_upload.chunk_accepted");
        }
    }

    // Submit chat referencing all 4 uploaded images
    ws.send(Message::Text(
        json!({
            "type": "chat.send",
            "request_id": "multi-fmt-1",
            "text": "看看这四张不同格式的图片",
            "upload_id": upload_id,
            "model_group": "flash"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let mut done_frame = Value::Null;
    for _ in 0..24 {
        let f = recv_json(&mut ws).await;
        assert_ne!(f["type"], "chat.error", "unexpected chat.error: {f}");
        if f["type"] == "chat.done" {
            done_frame = f;
            break;
        }
    }
    assert_eq!(done_frame["type"], "chat.done");
    assert!(
        !done_frame["text"].as_str().unwrap_or_default().is_empty(),
        "chat.done should return assistant text"
    );

    // Fetch history via sync_range and verify all 4 images were stored cleanly as universally renderable formats
    ws.send(Message::Text(
        json!({
            "type": "chat.history.sync_range",
            "request_id": "hist-multi-fmt",
            "start_id": 1,
            "end_id": 200,
            "scope": "all"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let hist = loop {
        let f = recv_json(&mut ws).await;
        if f["type"] == "chat.history.sync_range" {
            break f;
        }
    };
    let items = hist["items"].as_array().unwrap();
    let user_item = items.iter().find(|it| it["role"] == "user").unwrap();
    let saved_imgs = user_item["images"].as_array().unwrap();
    assert_eq!(saved_imgs.len(), 4);
    assert_eq!(saved_imgs[0]["mime_type"], "image/png"); // SVG normalized to PNG
    assert_eq!(saved_imgs[1]["mime_type"], "image/png"); // ICO normalized to PNG
    assert_eq!(saved_imgs[2]["mime_type"], "image/webp"); // WebP preserved
    assert_eq!(saved_imgs[3]["mime_type"], "image/png"); // APNG stored as PNG

    h.server.shutdown().await;
}
