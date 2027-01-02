#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_channel::ChannelPlugin;
use an0_plugin_qq_official::{
    QqOfficialApiClient, QqOfficialPlugin, qq_official_bot_capabilities, sign_webhook_validation,
    verify_webhook_signature,
};
use an0_protocol::{ChannelCapabilities, ChannelEvent, MessageSegment, OutboundMessage};
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use ed25519_dalek::Signer;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn webhook_ed25519_validation_dispatch_passive_msg_seq_and_media_upload() {
    let secret = "test-qq-official-secret-1234";

    // 1. Start mock QQ OpenAPI v2 server
    type RecordedPosts = Arc<Mutex<Vec<(String, Value)>>>;
    let recorded_posts: RecordedPosts = Arc::new(Mutex::new(Vec::new()));
    let rec_c = Arc::clone(&recorded_posts);
    let mock_api = Router::new()
        .route(
            "/app/getAppAccessToken",
            post(|| async { Json(json!({ "access_token": "mock-token-abc", "expires_in": 7200 })) }),
        )
        .route(
            "/v2/groups/{gid}/messages",
            post(|State(rec): State<RecordedPosts>, Json(body): Json<Value>| async move {
                rec.lock().unwrap().push(("group_msg".into(), body));
                Json(json!({ "id": "sent-msg-1", "timestamp": "2026-12-31T00:00:00+08:00" }))
            }),
        )
        .route(
            "/v2/groups/{gid}/files",
            post(|State(rec): State<RecordedPosts>, Json(body): Json<Value>| async move {
                rec.lock().unwrap().push(("group_file".into(), body));
                Json(json!({ "file_info": "encoded-file-info-xyz" }))
            }),
        )
        .with_state(rec_c);

    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();
    let api_srv = tokio::spawn(async move {
        let _ = axum::serve(api_listener, mock_api).await;
    });

    let api_client = Arc::new(QqOfficialApiClient::with_endpoints(
        "102000099",
        secret,
        format!("http://{api_addr}"),
        format!("http://{api_addr}/app/getAppAccessToken"),
    ));
    let shutdown = CancellationToken::new();
    let plugin = QqOfficialPlugin::from_api_client(
        "qq-official-eval",
        "102000099",
        "EvalOfficial",
        Arc::clone(&api_client),
        shutdown.clone(),
    );

    // Verify capability pruning: NO_URLS_IN_TEXT + OPAQUE_USER_ID only!
    assert_eq!(plugin.capabilities(), qq_official_bot_capabilities());
    assert!(plugin.capabilities().contains(ChannelCapabilities::NO_URLS_IN_TEXT));
    assert!(plugin.capabilities().contains(ChannelCapabilities::OPAQUE_USER_ID));
    assert!(!plugin.capabilities().contains(ChannelCapabilities::NUMERIC_QQ_VERIFIED));
    assert!(!plugin.capabilities().contains(ChannelCapabilities::QUOTE_IN_GROUP));
    assert!(!plugin.capabilities().contains(ChannelCapabilities::FORWARD_MSG_SEND));

    // 2. Start live Webhook server & verify opcode 13 challenge + signed dispatch event
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let hook_addr = plugin
        .start_webhook_server(
            "127.0.0.1:0",
            "/qq-official/webhook",
            secret.into(),
            Arc::new(HashSet::from(["ABCDEF0123456789ABCDEF0123456789".to_string()])),
            ev_tx,
        )
        .await
        .unwrap();

    let http = reqwest::Client::new();
    let hook_url = format!("http://{hook_addr}/qq-official/webhook");

    // Opcode 13 callback validation
    let val_resp: Value = http
        .post(&hook_url)
        .json(&json!({
            "op": 13,
            "d": { "plain_token": "hello-qq", "event_ts": "1700000001" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let expected_sig = sign_webhook_validation(secret, "1700000001", "hello-qq").unwrap();
    assert_eq!(val_resp["plain_token"], "hello-qq");
    assert_eq!(val_resp["signature"], expected_sig);

    // Signed GROUP_AT_MESSAGE_CREATE dispatch event
    let dispatch_body = serde_json::to_vec(&json!({
        "op": 0,
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "passive-msg-777",
            "group_openid": "11111111222222223333333344444444",
            "content": "你好 <attachmentType=\"image\", width=100>",
            "author": { "member_openid": "abcdef0123456789abcdef0123456789", "username": "Tester" }
        }
    }))
    .unwrap();
    let ts = "1700000002";
    let key = an0_plugin_qq_official::derive_qq_webhook_signing_key(secret).unwrap();
    let mut to_sign = ts.as_bytes().to_vec();
    to_sign.extend_from_slice(&dispatch_body);
    let sig_hex = hex::encode(key.sign(&to_sign).to_bytes());
    assert!(verify_webhook_signature(secret, ts, &sig_hex, &dispatch_body));

    // Unsigned dispatch MUST be rejected fail-closed with 401!
    let unsigned = http
        .post(&hook_url)
        .body(dispatch_body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(unsigned.status(), 401);

    // Tampered signature rejected 401
    let bad = http
        .post(&hook_url)
        .header("X-Signature-Timestamp", ts)
        .header("X-Signature-Ed25519", "00".repeat(64))
        .body(dispatch_body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 401);

    // Valid signature accepted 200 -> normalized ChannelEvent with uppercase prefixed OpenID!
    let ok = http
        .post(&hook_url)
        .header("X-Signature-Timestamp", ts)
        .header("X-Signature-Ed25519", &sig_hex)
        .body(dispatch_body)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);

    let ev = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
        .await
        .unwrap()
        .unwrap();
    match ev {
        ChannelEvent::Message {
            user_id,
            group_id,
            is_master,
            reply_context_token,
            segments,
            ..
        } => {
            assert_eq!(user_id, "102000099:ABCDEF0123456789ABCDEF0123456789");
            assert_eq!(group_id.as_deref(), Some("102000099:11111111222222223333333344444444"));
            assert!(is_master);
            assert_eq!(reply_context_token.as_deref(), Some("passive-msg-777"));
            assert_eq!(segments[0], MessageSegment::Text { text: "你好".into() });
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 3. Two passive replies to same `passive-msg-777` -> monotonic `msg_seq = 1`, then `msg_seq = 2` (with rich media upload!)
    plugin
        .send_message(OutboundMessage {
            target_group_id: Some("102000099:11111111222222223333333344444444".into()),
            target_user_id: None,
            quote_message_id: None,
            reply_context_token: Some("passive-msg-777".into()),
            recall_after_seconds: None,
            segments: vec![MessageSegment::Text { text: "第一条回复".into() }],
        })
        .await
        .unwrap();
    plugin
        .send_message(OutboundMessage {
            target_group_id: Some("102000099:11111111222222223333333344444444".into()),
            target_user_id: None,
            quote_message_id: None,
            reply_context_token: Some("passive-msg-777".into()),
            recall_after_seconds: None,
            segments: vec![MessageSegment::Image {
                url: None,
                base64: Some("AAAA".into()),
                mime_type: Some("image/png".into()),
            }],
        })
        .await
        .unwrap();

    let posts = recorded_posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 3);
    assert_eq!(posts[0].0, "group_msg");
    assert_eq!(posts[0].1["msg_seq"], 1);
    assert_eq!(posts[1].0, "group_file");
    assert_eq!(posts[2].0, "group_msg");
    assert_eq!(posts[2].1["msg_seq"], 2);
    assert_eq!(posts[2].1["msg_type"], 7);
    assert_eq!(posts[2].1["media"]["file_info"], "encoded-file-info-xyz");

    plugin.shutdown().await;
    api_srv.abort();
}
