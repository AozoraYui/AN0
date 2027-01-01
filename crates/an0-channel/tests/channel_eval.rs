#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_channel::{
    AccessCheckInput, AccessDecision, ChannelDeliveryService, ChannelError, ChannelGatewayClient,
    ChannelPlugin, ChannelPluginGateway, ChannelRouter, ChannelRouterDeps, ChannelSendResult,
    DeliveryKeyParams, DeliveryStatus, SendReplyRequest, build_delivery_key,
    capture_and_persist_group_aliases, evaluate_access, extract_message_send_error,
    remember_group_alias_target, resolve_fast_chat_trigger, resolve_memory_user_id,
    sanitize_qq_official_urls, split_reply_text,
};
use an0_config::{
    AccessControlConfig, AccessControlMode, ChannelGatewayConfig, ConfigStore, ModelGroup,
    RuntimePaths,
};
use an0_llm::{
    ChatTurn, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse, ModelPoolView,
    ModelTestOutcome, ModelTestTarget, QuickIntentOptions,
};
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_protocol::{
    ChannelCapabilities, ChannelEvent, ChannelRegistration, ForwardNode, MessageSegment,
    OutboundMessage, PlatformSource,
};
use an0_storage::{AccountStore, An0Db, DeliveryStateRow, HistoryMediaStore, StateStore};
use an0_tools::build_core_tool_registry;
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct MockLlm;

#[async_trait]
impl LlmBackend for MockLlm {
    async fn make_request(
        &self,
        _turns: &[ChatTurn],
        opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        let data = if opts.stage.contains("safety") {
            r#"{"decision":"allow","confidence":0.99,"categories":[]}"#.to_string()
        } else if opts.stage == "channel_rejected_reply_rewrite" {
            "这是改写后的中性安全回复内容。".to_string()
        } else {
            "收到，这是测试回复（https://example.com/a，使用 Node.js 24.22.1）。".to_string()
        };
        Ok(LlmResponse {
            data,
            model_id: "mock-chat".into(),
            provider_id: "mock".into(),
            finish_reason: Some("stop".into()),
            usage: None,
            elapsed_ms: 1,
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
            available_chat: vec![ModelGroup::Flash],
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
        ModelTestOutcome {
            success: true,
            cancelled: false,
            ambiguous: false,
            error: None,
            provider: None,
            provider_id: None,
            model_id: Some(reference.into()),
            model_key: None,
            alias: None,
            request_type: "chat".into(),
            elapsed_ms: 1,
            multimodal: false,
            data: None,
            usage: None,
            candidates: Vec::new(),
        }
    }
}

struct MockPlugin {
    reg: ChannelRegistration,
    sent_messages: Arc<Mutex<Vec<OutboundMessage>>>,
    send_calls: Arc<AtomicUsize>,
    forward_mode: Mutex<&'static str>,
    reject_first_plain: Arc<AtomicUsize>,
}

impl MockPlugin {
    fn new(plugin_id: &str, bot_id: &str, platform: PlatformSource, caps: ChannelCapabilities) -> Self {
        Self {
            reg: ChannelRegistration {
                plugin_id: plugin_id.into(),
                bot_id: bot_id.into(),
                display_name: plugin_id.into(),
                platform,
                capabilities: caps.bits(),
                protocol_version: 1,
                exposed_tools: Vec::new(),
            },
            sent_messages: Arc::new(Mutex::new(Vec::new())),
            send_calls: Arc::new(AtomicUsize::new(0)),
            forward_mode: Mutex::new("ok"),
            reject_first_plain: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl ChannelPlugin for MockPlugin {
    fn registration(&self) -> ChannelRegistration {
        self.reg.clone()
    }

    async fn send_message(&self, msg: OutboundMessage) -> Result<ChannelSendResult, ChannelError> {
        self.send_calls.fetch_add(1, Ordering::AcqRel);
        let rem = self.reject_first_plain.load(Ordering::Acquire);
        if rem > 0 {
            self.reject_first_plain.fetch_sub(1, Ordering::AcqRel);
            return Ok(ChannelSendResult::from_raw(json!({
                "status": "failed",
                "retcode": 1200,
                "msg": "消息触发风控拦截 content rejected"
            })));
        }
        self.sent_messages.lock().unwrap().push(msg);
        // Simulate OneBot quirk `{ message_id, error: [] }` -> MUST count as success!
        Ok(ChannelSendResult::from_raw(json!({
            "message_id": format!("m-{}", self.send_calls.load(Ordering::Acquire)),
            "error": []
        })))
    }

    async fn send_forward(
        &self,
        _group_id: Option<&str>,
        _user_id: Option<&str>,
        _nodes: Vec<ForwardNode>,
    ) -> Result<ChannelSendResult, ChannelError> {
        let mode = *self.forward_mode.lock().unwrap();
        match mode {
            "transport" => Err(ChannelError::Transport("socket hang up timeout".into())),
            "invalid" => Err(ChannelError::InvalidRequest("forward unsupported".into())),
            _ => Ok(ChannelSendResult::ok_with_id("fwd-100")),
        }
    }

    async fn call_action(&self, _action: &str, _params: Value) -> Result<Value, ChannelError> {
        Ok(json!({ "ok": true }))
    }
}

fn make_router(dir: &TempDir) -> (Arc<ChannelRouter>, Arc<An0Db>, Arc<AccountStore>, Arc<StateStore>) {
    let mut paths = RuntimePaths::from_root(dir.path());
    paths.config_template_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    let config_store = Arc::new(ConfigStore::load(paths).unwrap());
    let db = Arc::new(An0Db::open(dir.path().join("an0.db")).unwrap());
    let state = Arc::new(StateStore::new(Arc::clone(&db)));
    let account_store = Arc::new(AccountStore::open(dir.path().join("account.db")).unwrap());
    let media_store = Arc::new(HistoryMediaStore::new(
        dir.path().join("pictures"),
        dir.path().join("ai_pictures"),
    ));
    let browser_pool = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    let router = Arc::new(ChannelRouter::new(ChannelRouterDeps {
        config_store,
        db: Arc::clone(&db),
        state: Arc::clone(&state),
        account_store: Arc::clone(&account_store),
        media_store,
        llm: Arc::new(MockLlm),
        vector: None,
        event_bus: None,
        web_fetcher: Arc::new(WebFetchClient::new(browser_pool)),
        web_search: Arc::new(WebSearchClient::new()),
        tool_registry: build_core_tool_registry(),
        mobile_bridge: None,
        remote_tool_binder: None,
        shutdown_token: CancellationToken::new(),
    }));
    (router, db, account_store, state)
}

#[test]
fn redline_15_cross_bot_openid_acl_isolation_and_5_step_url_sanitizer() {
    let open_id = "ABCDEF0123456789ABCDEF0123456789";
    let acl = AccessControlConfig {
        mode: AccessControlMode::Whitelist,
        whitelist_groups: vec![format!("102000001:{open_id}")],
        whitelist_users: vec![format!("102000001:{open_id}")],
        blacklist_groups: vec![],
        blacklist_users: vec![],
    };

    // Bot A (`102000001`) matches its own prefixed OpenID
    let allow_a = evaluate_access(
        &acl,
        "诺亚",
        &AccessCheckInput {
            bot_id: "102000001",
            platform: PlatformSource::QqOfficialBot,
            group_id: Some(open_id),
            user_id: open_id,
            is_master: false,
        },
        false,
    );
    assert_eq!(allow_a, AccessDecision::Allowed);

    // Bot B (`102000002`) MUST NOT match Bot A's prefixed OpenID (Redline #15!)
    let deny_b = evaluate_access(
        &acl,
        "诺亚",
        &AccessCheckInput {
            bot_id: "102000002",
            platform: PlatformSource::QqOfficialBot,
            group_id: Some(open_id),
            user_id: open_id,
            is_master: false,
        },
        false,
    );
    assert_eq!(deny_b, AccessDecision::DeniedSilent);

    // 5-step QQ Official URL sanitizer protects Node.js, versions, and emails
    let input = "参考 [官方文档](https://docs.rs/tokio) 和 网易新闻（https://news.163.com/abc），使用 Node.js 24.22.1，联系 dev@example.com，或访问 github.com/rust-lang";
    let clean = sanitize_qq_official_urls(input);
    assert!(!clean.contains("https://"));
    assert!(clean.contains("官方文档"));
    assert!(clean.contains("Node.js 24.22.1"));
    assert!(clean.contains("dev@example.com"));
    assert!(clean.contains("github·com"));
    assert!(!clean.contains("（）"));
}

#[tokio::test]
async fn redline_14_idempotent_delivery_restart_recovery_forward_safety_and_rewrite() {
    let tmp = TempDir::new().unwrap();
    let db = Arc::new(An0Db::open(tmp.path().join("an0.db")).unwrap());
    let state = Arc::new(StateStore::new(Arc::clone(&db)));
    let delivery = ChannelDeliveryService::new(Arc::clone(&db), Arc::clone(&state));

    // Quirk check: `{ message_id, error: [] }` is NOT an error!
    assert_eq!(
        extract_message_send_error(&json!({ "message_id": 123, "error": [] })),
        ""
    );

    // 1. Simulate crash leaving a `pending` row in SQLite -> MUST recover as `ambiguous` and NEVER resend!
    let now_ms = Utc::now().timestamp_millis();
    let crash_key = build_delivery_key(&DeliveryKeyParams {
        scope: "plain",
        request_id: "crash-req",
        target_id: "g1",
        method: "plain",
        segment_index: 0,
        message: "hello before crash",
        ..Default::default()
    });
    db.upsert_delivery_state(DeliveryStateRow {
        delivery_key: crash_key.clone(),
        status: "pending".into(),
        result_json: String::new(),
        error: String::new(),
        created_at: now_ms - 5000,
        updated_at: now_ms - 5000,
        expires_at: now_ms + 60_000,
    })
    .await
    .unwrap();

    let called = Arc::new(AtomicUsize::new(0));
    let called_c = Arc::clone(&called);
    let (status, _, _, _, cached, persisted) = delivery
        .execute_idempotent(&crash_key, || async move {
            called_c.fetch_add(1, Ordering::AcqRel);
            Ok(ChannelSendResult::ok_with_id("should-never-send"))
        })
        .await;
    assert_eq!(status, DeliveryStatus::Ambiguous);
    assert!(cached && persisted);
    assert_eq!(called.load(Ordering::Acquire), 0);

    // 2. Forward transport failure MUST NOT downgrade to plain chunks (Redline #14!)
    let plugin = MockPlugin::new(
        "nap",
        "10001",
        PlatformSource::QqOneBot,
        ChannelCapabilities::napcat_onebot11(),
    );
    *plugin.forward_mode.lock().unwrap() = "transport";
    let huge_text = "测试长文本。".repeat(800); // > 3500 bytes
    assert!(split_reply_text(&huge_text, 3500, 3500).len() >= 2);
    let out = delivery
        .send_text_reply(
            &plugin,
            Some(&MockLlm),
            SendReplyRequest {
                request_id: "fwd-t".into(),
                task_id: String::new(),
                group_id: Some("9001".into()),
                user_id: Some("20001".into()),
                quote_message_id: None,
                reply_context_token: None,
                ai_name: "诺亚".into(),
                response_text: huge_text.clone(),
                footer_info: String::new(),
                max_chars: 3500,
                max_bytes: 3500,
                allow_forward: true,
                allow_rewrite_on_reject: true,
            },
            CancellationToken::new(),
        )
        .await;
    assert_eq!(out.status, DeliveryStatus::Transport);
    assert_eq!(plugin.send_calls.load(Ordering::Acquire), 0);

    // 3. Forward `InvalidRequest` DOES downgrade safely to plain chunks
    *plugin.forward_mode.lock().unwrap() = "invalid";
    let out2 = delivery
        .send_text_reply(
            &plugin,
            Some(&MockLlm),
            SendReplyRequest {
                request_id: "fwd-inv".into(),
                task_id: String::new(),
                group_id: Some("9001".into()),
                user_id: Some("20001".into()),
                quote_message_id: None,
                reply_context_token: None,
                ai_name: "诺亚".into(),
                response_text: huge_text,
                footer_info: String::new(),
                max_chars: 3500,
                max_bytes: 3500,
                allow_forward: true,
                allow_rewrite_on_reject: true,
            },
            CancellationToken::new(),
        )
        .await;
    assert_eq!(out2.status, DeliveryStatus::Sent);
    assert_eq!(out2.method, "plain-fallback");

    // 4. ContentRejected triggers 1x neutral rewrite & succeeds cleanly
    plugin.reject_first_plain.store(1, Ordering::Release);
    let out3 = delivery
        .send_text_reply(
            &plugin,
            Some(&MockLlm),
            SendReplyRequest {
                request_id: "rew-1".into(),
                task_id: String::new(),
                group_id: Some("9001".into()),
                user_id: Some("20001".into()),
                quote_message_id: None,
                reply_context_token: None,
                ai_name: "诺亚".into(),
                response_text: "原始触发风控内容".into(),
                footer_info: String::new(),
                max_chars: 3500,
                max_bytes: 3500,
                allow_forward: false,
                allow_rewrite_on_reject: true,
            },
            CancellationToken::new(),
        )
        .await;
    assert_eq!(out3.status, DeliveryStatus::Sent);
    assert!(out3.delivered_text.contains("中性安全回复"));
}

#[tokio::test]
async fn fast_chat_triggers_alias_capture_official_identity_and_gateway_rpc() {
    let tmp = TempDir::new().unwrap();
    let (router, db, account_store, state) = make_router(&tmp);

    // 1. FastChat trigger denoise + third-party mention suppression
    let kw = vec!["诺亚".to_string()];
    let suppressed = resolve_fast_chat_trigger("照着诺亚刚才说的做就行", false, &kw, 0, false);
    assert!(!suppressed.triggered);
    assert_eq!(suppressed.reason, "keyword_reference");
    let direct = resolve_fast_chat_trigger("诺亚帮我看看这个问题", false, &kw, 0, false);
    assert!(direct.triggered);
    let url_only = resolve_fast_chat_trigger("https://example.com/诺亚", false, &kw, 0, false);
    assert!(!url_only.triggered);

    // 2. Explicit & followup pronoun group member alias capture
    let segs = vec![
        MessageSegment::At {
            user_id: "33333".into(),
            nickname: Some("小明".into()),
        },
        MessageSegment::Text {
            text: " 的外号是 卷王".into(),
        },
    ];
    let saved = capture_and_persist_group_aliases(
        &db, &state, "g888", &segs, "", "44444", "小红", "10001",
    )
    .await;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].alias, "卷王");

    remember_group_alias_target(&state, "g888", "44444", "55555").await;
    let followup = capture_and_persist_group_aliases(
        &db,
        &state,
        "g888",
        &[MessageSegment::Text {
            text: "我们平时都叫他 老王".into(),
        }],
        "我们平时都叫他 老王",
        "44444",
        "小红",
        "10001",
    )
    .await;
    assert_eq!(followup.len(), 1);
    assert_eq!(followup[0].target_user_id, "55555");
    assert_eq!(followup[0].alias, "老王");

    // 3. Official Bot identity resolution (Redline #15: isolated per bot_id & unified memory lookup!)
    let now_ms = Utc::now().timestamp_millis();
    let (tok, _) = account_store
        .create_official_identity_token("777777", now_ms)
        .await
        .unwrap();
    let open_id = "11112222333344445555666677778888";
    let bound_qq = account_store
        .bind_official_open_id("botA", open_id, &tok, now_ms)
        .await
        .unwrap();
    assert_eq!(bound_qq, "777777");
    assert_eq!(
        resolve_memory_user_id(&account_store, PlatformSource::QqOfficialBot, "botA", open_id)
            .await,
        "777777"
    );
    // Different bot (`botB`) MUST NOT resolve `botA`'s OpenID binding!
    assert_eq!(
        resolve_memory_user_id(&account_store, PlatformSource::QqOfficialBot, "botB", open_id)
            .await,
        open_id
    );

    // 4. Plug-and-play ChannelPluginGateway (WS + UDS JSON-RPC 2.0 roundtrip!)
    let uds_sock = tmp.path().join("plugins.sock");
    let gw_cfg = ChannelGatewayConfig {
        enabled: true,
        ws_bind: "127.0.0.1:0".into(),
        ws_path: "/an0/channel-plugin".into(),
        unix_socket: uds_sock.to_string_lossy().into_owned(),
        auth_token: "test-plugin-token-12345".into(),
    };
    let gw = ChannelPluginGateway::start(&gw_cfg, Arc::clone(&router))
        .await
        .unwrap();
    let ws_url = format!("ws://{}/an0/channel-plugin", gw.ws_addr().unwrap());

    let remote_plugin = Arc::new(MockPlugin::new(
        "remote-napcat",
        "999001",
        PlatformSource::QqOneBot,
        ChannelCapabilities::napcat_onebot11(),
    ));
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let bridge_cancel = CancellationToken::new();
    let plugin_for_bridge = Arc::clone(&remote_plugin);
    let bc = bridge_cancel.clone();
    let bridge_task = tokio::spawn(async move {
        let _ = ChannelGatewayClient::run_ws_bridge(
            &ws_url,
            "test-plugin-token-12345",
            plugin_for_bridge,
            ev_rx,
            bc,
        )
        .await;
    });

    // Wait briefly for `channel.register` handshake
    for _ in 0..30 {
        if router.plugins().get("remote-napcat", "999001").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(router.plugins().get("remote-napcat", "999001").is_some());

    // Push `#ai帮助` event from plugin -> core processes -> calls back `channel.send_message` over WS RPC!
    ev_tx
        .send(ChannelEvent::Message {
            plugin_id: "remote-napcat".into(),
            bot_id: "999001".into(),
            platform: PlatformSource::QqOneBot,
            message_id: "msg-rpc-1".into(),
            group_id: None,
            user_id: "123456".into(),
            nickname: "Master".into(),
            is_master: true,
            sender_role: None,
            timestamp_ms: now_ms,
            segments: vec![MessageSegment::Text {
                text: "#ai帮助".into(),
            }],
            reply_context_token: None,
        })
        .unwrap();

    for _ in 0..40 {
        if !remote_plugin.sent_messages.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let received = remote_plugin.sent_messages.lock().unwrap().clone();
    assert_eq!(received.len(), 1);
    let MessageSegment::Text { ref text } = received[0].segments[0] else {
        panic!("expected text segment");
    };
    assert!(text.contains("AN0 Rust 独立后端"));

    bridge_cancel.cancel();
    let _ = bridge_task.await;
    gw.shutdown().await;
}

#[tokio::test]
async fn self_bind_gating_unified_memory_cmd_group_ban_and_uds_gateway() {
    let tmp = TempDir::new().unwrap();
    let (router, db, account_store, _state) = make_router(&tmp);
    let now_ms = Utc::now().timestamp_millis();

    // Register a mobile account + create a QQ self-bind challenge for QQ 55512345
    let reg = account_store
        .register("m3_user", "StrongPass#2026", "Pixel", "", now_ms)
        .await
        .unwrap();
    let (bind_code, _) = account_store
        .create_qq_bind_challenge(&reg.account.id, "55512345", now_ms)
        .await
        .unwrap();

    // Seed memory under QQ 55512345
    db.upsert_user_profile("55512345", "喜欢 Rust 和抹茶")
        .await
        .unwrap();

    // 1. Mount a QQ Official Bot plugin AND a NapCat plugin
    let off_plugin = Arc::new(MockPlugin::new(
        "off-bot",
        "102000777",
        PlatformSource::QqOfficialBot,
        ChannelCapabilities::qq_official_bot(),
    ));
    let nap_plugin = Arc::new(MockPlugin::new(
        "nap-bot",
        "10002",
        PlatformSource::QqOneBot,
        ChannelCapabilities::napcat_onebot11(),
    ));
    router.register_plugin(off_plugin.clone()).await;
    router.register_plugin(nap_plugin.clone()).await;

    // `#an0绑定` MUST be rejected on QQ Official Bot (cannot verify numeric QQ!)
    router
        .handle_event(ChannelEvent::Message {
            plugin_id: "off-bot".into(),
            bot_id: "102000777".into(),
            platform: PlatformSource::QqOfficialBot,
            message_id: "off-m1".into(),
            group_id: None,
            user_id: "102000777:AAAABBBBCCCCDDDDEEEEFFFF00001111".into(),
            nickname: "OffUser".into(),
            is_master: true,
            sender_role: None,
            timestamp_ms: now_ms,
            segments: vec![MessageSegment::Text {
                text: format!("#an0绑定 m3_user {bind_code}"),
            }],
            reply_context_token: None,
        })
        .await;
    {
        let msgs = off_plugin.sent_messages.lock().unwrap();
        assert_eq!(msgs.len(), 1);
        let MessageSegment::Text { ref text } = msgs[0].segments[0] else {
            panic!("expected text");
        };
        assert!(text.contains("官方机器人通道无法核验真实 QQ 号"));
    }

    // `#an0绑定` SUCCEEDS on normal QQ OneBot (even in a group chat!)
    router
        .handle_event(ChannelEvent::Message {
            plugin_id: "nap-bot".into(),
            bot_id: "10002".into(),
            platform: PlatformSource::QqOneBot,
            message_id: "nap-m1".into(),
            group_id: Some("999000".into()),
            user_id: "55512345".into(),
            nickname: "RealQQ".into(),
            is_master: true,
            sender_role: None,
            timestamp_ms: now_ms,
            segments: vec![MessageSegment::Text {
                text: format!("#an0绑定 m3_user {bind_code}"),
            }],
            reply_context_token: None,
        })
        .await;
    assert!(account_store.has_bound_mobile_account("55512345").await.unwrap());

    // 2. Bind Official Bot OpenID to QQ 55512345 -> `#ai记忆状态` reads bound QQ's profile (fixing legacy JS bug!)
    let (off_tok, _) = account_store
        .create_official_identity_token("55512345", now_ms)
        .await
        .unwrap();
    account_store
        .bind_official_open_id(
            "102000777",
            "AAAABBBBCCCCDDDDEEEEFFFF00001111",
            &off_tok,
            now_ms,
        )
        .await
        .unwrap();
    router
        .handle_event(ChannelEvent::Message {
            plugin_id: "off-bot".into(),
            bot_id: "102000777".into(),
            platform: PlatformSource::QqOfficialBot,
            message_id: "off-m2".into(),
            group_id: None,
            user_id: "102000777:AAAABBBBCCCCDDDDEEEEFFFF00001111".into(),
            nickname: "OffUser".into(),
            is_master: true,
            sender_role: None,
            timestamp_ms: now_ms,
            segments: vec![MessageSegment::Text {
                text: "#导出记忆".into(),
            }],
            reply_context_token: None,
        })
        .await;
    {
        let msgs = off_plugin.sent_messages.lock().unwrap();
        let MessageSegment::Text { ref text } = msgs.last().unwrap().segments[0] else {
            panic!("expected text");
        };
        assert!(text.contains("55512345") && text.contains("喜欢 Rust 和抹茶"));
    }

    // 3. `GroupBan` on the bot immediately suppresses replies in that group!
    let prev_nap_count = nap_plugin.sent_messages.lock().unwrap().len();
    router
        .handle_event(ChannelEvent::GroupBan {
            plugin_id: "nap-bot".into(),
            bot_id: "10002".into(),
            group_id: "999000".into(),
            user_id: "10002".into(),
            duration_seconds: 600,
        })
        .await;
    router
        .handle_event(ChannelEvent::Message {
            plugin_id: "nap-bot".into(),
            bot_id: "10002".into(),
            platform: PlatformSource::QqOneBot,
            message_id: "nap-muted-1".into(),
            group_id: Some("999000".into()),
            user_id: "55512345".into(),
            nickname: "RealQQ".into(),
            is_master: true,
            sender_role: None,
            timestamp_ms: now_ms,
            segments: vec![MessageSegment::Text {
                text: "#ai帮助".into(),
            }],
            reply_context_token: None,
        })
        .await;
    assert_eq!(nap_plugin.sent_messages.lock().unwrap().len(), prev_nap_count);

    // 4. UDS ChannelPluginGateway JSON-RPC 2.0 roundtrip (Linux/Unix)
    #[cfg(unix)]
    {
        let uds_sock = tmp.path().join("uds_eval.sock");
        let gw = ChannelPluginGateway::start(
            &ChannelGatewayConfig {
                enabled: true,
                ws_bind: String::new(),
                ws_path: "/an0/channel-plugin".into(),
                unix_socket: uds_sock.to_string_lossy().into_owned(),
                auth_token: String::new(),
            },
            Arc::clone(&router),
        )
        .await
        .unwrap();

        let uds_plugin = Arc::new(MockPlugin::new(
            "uds-napcat",
            "888001",
            PlatformSource::QqOneBot,
            ChannelCapabilities::napcat_onebot11(),
        ));
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let bc = CancellationToken::new();
        let p_c = Arc::clone(&uds_plugin);
        let bc_c = bc.clone();
        let sock_c = uds_sock.clone();
        let bridge = tokio::spawn(async move {
            let _ = ChannelGatewayClient::run_uds_bridge(&sock_c, p_c, ev_rx, bc_c).await;
        });

        for _ in 0..30 {
            if router.plugins().get("uds-napcat", "888001").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(router.plugins().get("uds-napcat", "888001").is_some());

        ev_tx
            .send(ChannelEvent::Message {
                plugin_id: "uds-napcat".into(),
                bot_id: "888001".into(),
                platform: PlatformSource::QqOneBot,
                message_id: "uds-m1".into(),
                group_id: None,
                user_id: "123456".into(),
                nickname: "Master".into(),
                is_master: true,
                sender_role: None,
                timestamp_ms: now_ms,
                segments: vec![MessageSegment::Text {
                    text: "#ai帮助".into(),
                }],
                reply_context_token: None,
            })
            .unwrap();
        for _ in 0..40 {
            if !uds_plugin.sent_messages.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(uds_plugin.sent_messages.lock().unwrap().len(), 1);
        bc.cancel();
        let _ = bridge.await;
        gw.shutdown().await;
    }

    // 5. GroupMemberIncrease & GroupJoinRequest persist directly into zero-Redis SQLite tables
    router
        .handle_event(ChannelEvent::GroupMemberIncrease {
            plugin_id: "nap-bot".into(),
            bot_id: "10002".into(),
            group_id: "999000".into(),
            user_id: "666777".into(),
            operator_id: Some("55512345".into()),
            nickname: Some("新人".into()),
            timestamp_ms: now_ms,
        })
        .await;
    router
        .handle_event(ChannelEvent::GroupJoinRequest {
            plugin_id: "nap-bot".into(),
            bot_id: "10002".into(),
            group_id: "999000".into(),
            user_id: "888999".into(),
            flag: "flag-abc".into(),
            sub_type: "add".into(),
            comment: "申请入群".into(),
            nickname: Some("申请者".into()),
            timestamp_ms: now_ms,
        })
        .await;
    assert_eq!(
        db.get_group_member_joins("999000", now_ms, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.get_group_join_requests(Some("999000"), now_ms, 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

struct CancellableSlowLlm {
    started: Arc<tokio::sync::Notify>,
    was_cancelled: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl LlmBackend for CancellableSlowLlm {
    async fn make_request(
        &self,
        _turns: &[ChatTurn],
        opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        if opts.stage.contains("safety") {
            return Ok(LlmResponse {
                data: r#"{"decision":"allow","confidence":0.99,"categories":[]}"#.into(),
                model_id: "mock".into(),
                provider_id: "mock".into(),
                finish_reason: Some("stop".into()),
                usage: None,
                elapsed_ms: 1,
                ..Default::default()
            });
        }
        self.started.notify_one();
        tokio::select! {
            _ = opts.cancel.cancelled() => {
                self.was_cancelled.store(true, Ordering::Release);
                Err(LlmError::Cancelled)
            }
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                Ok(LlmResponse {
                    data: "late reply".into(),
                    model_id: "mock".into(),
                    provider_id: "mock".into(),
                    finish_reason: Some("stop".into()),
                    usage: None,
                    elapsed_ms: 5000,
                    ..Default::default()
                })
            }
        }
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
            available_chat: vec![ModelGroup::Flash],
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
        MockLlm
            .test_model(reference, None, None, None, CancellationToken::new(), false)
            .await
    }
}

#[tokio::test]
async fn recall_cancel_hook_requires_original_sender_operator() {
    let tmp = TempDir::new().unwrap();
    let mut paths = RuntimePaths::from_root(tmp.path());
    paths.config_template_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    let config_store = Arc::new(ConfigStore::load(paths).unwrap());
    let db = Arc::new(An0Db::open(tmp.path().join("an0.db")).unwrap());
    let state = Arc::new(StateStore::new(Arc::clone(&db)));
    let account_store = Arc::new(AccountStore::open(tmp.path().join("account.db")).unwrap());
    let media_store = Arc::new(HistoryMediaStore::new(
        tmp.path().join("pictures"),
        tmp.path().join("ai_pictures"),
    ));
    let browser_pool = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    let started = Arc::new(tokio::sync::Notify::new());
    let was_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let llm = Arc::new(CancellableSlowLlm {
        started: Arc::clone(&started),
        was_cancelled: Arc::clone(&was_cancelled),
    });

    let router = Arc::new(ChannelRouter::new(ChannelRouterDeps {
        config_store,
        db,
        state,
        account_store,
        media_store,
        llm,
        vector: None,
        event_bus: None,
        web_fetcher: Arc::new(WebFetchClient::new(browser_pool)),
        web_search: Arc::new(WebSearchClient::new()),
        tool_registry: build_core_tool_registry(),
        mobile_bridge: None,
        remote_tool_binder: None,
        shutdown_token: CancellationToken::new(),
    }));

    let plugin = Arc::new(MockPlugin::new(
        "nap-recall",
        "10003",
        PlatformSource::QqOneBot,
        ChannelCapabilities::napcat_onebot11(),
    ));
    router.register_plugin(plugin.clone()).await;

    let r_c = Arc::clone(&router);
    let now_ms = Utc::now().timestamp_millis();
    let chat_task = tokio::spawn(async move {
        r_c.handle_event(ChannelEvent::Message {
            plugin_id: "nap-recall".into(),
            bot_id: "10003".into(),
            platform: PlatformSource::QqOneBot,
            message_id: "msg-recall-1".into(),
            group_id: Some("777000".into()),
            user_id: "111222".into(),
            nickname: "Sender".into(),
            is_master: true,
            sender_role: None,
            timestamp_ms: now_ms,
            segments: vec![MessageSegment::Text {
                text: "#c 请给我讲个长故事".into(),
            }],
            reply_context_token: None,
        })
        .await;
    });

    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("LLM turn should start");

    // 1. Admin/other user recalling (`operator_id != user_id`) MUST NOT cancel the turn!
    router
        .handle_event(ChannelEvent::Recall {
            plugin_id: "nap-recall".into(),
            bot_id: "10003".into(),
            group_id: Some("777000".into()),
            user_id: "111222".into(),
            operator_id: "999999".into(),
            message_id: "msg-recall-1".into(),
        })
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!was_cancelled.load(Ordering::Acquire));

    // 2. Original sender recalling (`operator_id == user_id`) IMMEDIATELY cancels the turn!
    router
        .handle_event(ChannelEvent::Recall {
            plugin_id: "nap-recall".into(),
            bot_id: "10003".into(),
            group_id: Some("777000".into()),
            user_id: "111222".into(),
            operator_id: "111222".into(),
            message_id: "msg-recall-1".into(),
        })
        .await;
    tokio::time::timeout(Duration::from_secs(2), chat_task)
        .await
        .expect("turn should terminate promptly on sender recall")
        .unwrap();
    assert!(was_cancelled.load(Ordering::Acquire));
    assert!(plugin.sent_messages.lock().unwrap().is_empty());
}
