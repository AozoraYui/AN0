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
        if self.delay_ms > 0 && opts.stage == "mobile_chat" {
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
    assert_eq!(hello["features"].as_object().unwrap().len(), 40);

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
