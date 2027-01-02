#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_channel::{
    ChannelError, ChannelGatewayClient, ChannelPlugin, ChannelPluginGateway, ChannelRouter,
    ChannelRouterDeps, HostRpcSlot, load_plugin_skills,
};
use an0_config::{ChannelGatewayConfig, ConfigStore, ModelGroup, RuntimePaths};
use an0_llm::{
    ChatTurn, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse, ModelPoolView,
    ModelTestOutcome, ModelTestTarget, QuickIntentOptions,
};
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_plugin_napcat::{
    NAPCAT_QQ_TOOL_NAMES, NapCatInstanceConfig, NapCatPlugin, OneBotTransport, QqFaceMap,
};
use an0_protocol::{ChannelEvent, MessageSegment, OutboundMessage};
use an0_storage::{
    AccountStore, An0Db, GroupJoinRequestRow, GroupMemberJoinRow, HistoryMediaStore, StateStore,
};
use an0_tools::{
    CORE_TOOL_NAMES, ChannelMask, SkillCatalog, ToolContext, build_core_tool_registry,
    verify_skill_catalog_integrity,
};
use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;

struct DummyLlm;
#[async_trait]
impl LlmBackend for DummyLlm {
    async fn make_request(&self, _: &[ChatTurn], _: &LlmRequestOptions) -> Result<LlmResponse, LlmError> {
        Ok(LlmResponse {
            data: "ok".into(),
            model_id: "m".into(),
            provider_id: "p".into(),
            finish_reason: None,
            usage: None,
            elapsed_ms: 1,
            ..Default::default()
        })
    }
    async fn quick_intent_request(
        &self,
        _: &[ChatTurn],
        _: &QuickIntentOptions,
        _: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
    ) -> Result<Option<LlmResponse>, LlmError> {
        Ok(None)
    }
    fn has_intent_models(&self) -> bool { false }
    fn has_multimodal_intent_model(&self) -> bool { false }
    fn model_pool_view(&self) -> ModelPoolView {
        ModelPoolView {
            default_group: ModelGroup::Flash,
            available_chat: vec![ModelGroup::Flash],
            available_draw: vec![],
            supports_gif_output: BTreeMap::new(),
        }
    }
    fn model_group_status_snapshot(&self) -> Value { json!({}) }
    fn list_model_test_targets(&self) -> Vec<ModelTestTarget> { Vec::new() }
    async fn test_model(&self, r: &str, _: Option<LlmRequestType>, _: Option<&str>, _: Option<u64>, _: CancellationToken, _: bool) -> ModelTestOutcome {
        ModelTestOutcome {
            success: true, cancelled: false, ambiguous: false, error: None,
            provider: None, provider_id: None, model_id: Some(r.into()), model_key: None,
            alias: None, request_type: "chat".into(), elapsed_ms: 1, multimodal: false,
            data: None, usage: None, candidates: Vec::new(),
        }
    }
}

struct MockOneBot {
    calls: Mutex<Vec<(String, Value)>>,
}

impl MockOneBot {
    fn new() -> Self {
        Self { calls: Mutex::new(Vec::new()) }
    }
}

#[async_trait]
impl OneBotTransport for MockOneBot {
    async fn call_action(&self, action: &str, params: Value) -> Result<Value, ChannelError> {
        self.calls.lock().unwrap().push((action.to_string(), params));
        match action {
            "get_group_member_list" => Ok(json!({
                "status": "ok",
                "retcode": 0,
                "data": [
                    { "user_id": 10086, "nickname": "Alice", "card": "技术组-爱丽丝", "role": "admin" },
                    { "user_id": 10010, "nickname": "Bob", "card": "", "role": "member" }
                ]
            })),
            _ => Ok(json!({ "status": "ok", "retcode": 0, "data": { "message_id": 555 } })),
        }
    }
    fn bot_id(&self) -> String { "10001".into() }
}

fn make_ctx(dir: &TempDir, db: Arc<An0Db>, mask: ChannelMask, confirmed: bool) -> ToolContext {
    let mut paths = RuntimePaths::from_root(dir.path());
    paths.config_template_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    let cfg = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    ToolContext {
        paths,
        config: cfg,
        db,
        event_bus: None,
        llm: Arc::new(DummyLlm),
        vector: None,
        web_fetcher: Arc::new(WebFetchClient::new(browser)),
        web_search: Arc::new(WebSearchClient::new()),
        image_deliverer: None,
        last_resolved_paths: Arc::new(DashMap::new()),
        platform: if mask == ChannelMask::MOBILE { "mobile_client".into() } else { "qq".into() },
        channel_mask: mask,
        user_id: "99999".into(),
        group_id: Some("88888".into()),
        is_master: true,
        mobile_admin: mask == ChannelMask::MOBILE,
        content_safety_admin: true,
        enforce_tool_scope: false,
        authorized_tool_names: HashSet::new(),
        authorized_master_tool_names: HashSet::new(),
        user_message: "test".into(),
        original_user_message: "test".into(),
        request_id: "req-1".into(),
        stage: "test".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: confirmed,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: vec![dir.path().to_path_buf()],
        allowed_read_only_roots: Vec::new(),
        observed_state: Arc::new(an0_tools::ObservedStateGate::new()),
        spill_store: None,
        todo_state: an0_tools::TodoState::new(),
        todo_step_counter: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        job_registry: Arc::new(an0_tools::JobRegistry::default()),
        sandbox_mode_override: None,
        deliverables: an0_tools::DeliverablesTracker::new(),
        active_worktree: an0_tools::ActiveWorktreeState::new(),
        active_goal: an0_tools::ActiveGoalState::new(),
        checkpoint_store: None,
        lsp_manager: None,
        subagent_depth: 0,
        progress_callback: None,
        mobile_images: Vec::new(),
        extra_inline_images: Vec::new(),
        model_group: ModelGroup::Flash,
        draw_model_group: None,
        allowed_model_groups: None,
        allowed_draw_model_groups: None,
        max_generated_image_bytes: 16 * 1024 * 1024,
        cancel: CancellationToken::new(),
    }
}

#[tokio::test]
async fn full_duplex_gateway_mounts_20_qq_tools_4_skills_and_runs_host_rpcs_without_sqlite() {
    let tmp = TempDir::new().unwrap();
    let mut paths = RuntimePaths::from_root(tmp.path());
    paths.config_template_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    let config_store = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let db = Arc::new(An0Db::open(tmp.path().join("an0.db")).unwrap());
    let state = Arc::new(StateStore::new(Arc::clone(&db)));
    let account_store = Arc::new(AccountStore::open(tmp.path().join("account.db")).unwrap());
    let media_store = Arc::new(HistoryMediaStore::new(
        tmp.path().join("pictures"),
        tmp.path().join("ai_pictures"),
    ));
    let browser_pool = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));

    let router = Arc::new(ChannelRouter::new(ChannelRouterDeps {
        config_store: Arc::clone(&config_store),
        db: Arc::clone(&db),
        state,
        account_store,
        media_store,
        llm: Arc::new(DummyLlm),
        vector: None,
        event_bus: None,
        web_fetcher: Arc::new(WebFetchClient::new(browser_pool)),
        web_search: Arc::new(WebSearchClient::new()),
        tool_registry: build_core_tool_registry(),
        mobile_bridge: None,
        shutdown_token: CancellationToken::new(),
    }));

    // Start real ChannelPluginGateway on loopback WS with Bearer Token
    let gw_cfg = ChannelGatewayConfig {
        enabled: true,
        ws_bind: "127.0.0.1:0".into(),
        ws_path: "/an0/channel-plugin".into(),
        unix_socket: String::new(),
        auth_token: "eval-gw-secret".into(),
    };
    let gw = ChannelPluginGateway::start(&gw_cfg, Arc::clone(&router))
        .await
        .unwrap();
    let ws_url = format!("ws://{}/an0/channel-plugin", gw.ws_addr().unwrap());

    // Load real 4 QQ skills from `plugins/qq-napcat/skills/`
    let plugin_skills_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
    let plugin_skills = load_plugin_skills(&plugin_skills_dir);
    assert_eq!(plugin_skills.len(), 4, "expected 4 QQ skills in plugins/qq-napcat/skills/");

    let transport = Arc::new(MockOneBot::new());
    let bridge_stop = CancellationToken::new();
    let plugin = Arc::new(NapCatPlugin::from_transport_with_extras(
        "qq-napcat-e2e",
        "10001",
        "NapCat E2E",
        Arc::clone(&transport) as Arc<dyn OneBotTransport>,
        HostRpcSlot::new(),
        plugin_skills,
        bridge_stop.clone(),
    ));
    let host_slot = plugin.host_rpc_slot();
    let (_ev_tx, ev_rx) = mpsc::unbounded_channel();
    let bridge_task = tokio::spawn({
        let p: Arc<dyn ChannelPlugin> = plugin.clone();
        let stop = bridge_stop.clone();
        async move {
            let _ = ChannelGatewayClient::run_ws_bridge_with_host(
                &ws_url,
                "eval-gw-secret",
                p,
                ev_rx,
                Some(host_slot),
                stop,
            )
            .await;
        }
    });

    // Wait for dynamic plugin registration
    for _ in 0..40 {
        if router.active_tool_names().await.contains(&"group_mute".to_string()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 1. Verify ALL core + 20 QQ tools dynamically mounted (and 4 QQ skills mounted in SkillCatalog!)
    assert_eq!(NAPCAT_QQ_TOOL_NAMES.len(), 20);
    let active_names: HashSet<String> = router.active_tool_names().await.into_iter().collect();
    for qq_tool in NAPCAT_QQ_TOOL_NAMES {
        assert!(active_names.contains(*qq_tool), "missing dynamic QQ tool `{qq_tool}`");
    }
    let catalog = SkillCatalog::shared_for_root(paths.skills_dir.clone());
    let all_known: HashSet<&str> = CORE_TOOL_NAMES
        .iter()
        .chain(NAPCAT_QQ_TOOL_NAMES.iter())
        .copied()
        .collect();
    let dyn_skills = catalog.load(true);
    assert!(dyn_skills.iter().any(|s| s.name == "group-operations"));
    assert!(dyn_skills.iter().any(|s| s.name == "user-lookup"));
    let integrity = verify_skill_catalog_integrity(&dyn_skills, &all_known, &[]);
    assert!(integrity.unknown_skill_tools.is_empty(), "{:?}", integrity.unknown_skill_tools);

    // 2. Execute tools through the remote proxy registered inside `ChannelRouter`
    let reg = router.tool_registry_snapshot().await;

    // Every QQ tool MUST be refused on ChannelMask::MOBILE!
    let mobile_ctx = make_ctx(&tmp, Arc::clone(&db), ChannelMask::MOBILE, true);
    for qq_tool in NAPCAT_QQ_TOOL_NAMES {
        let out = reg.execute(qq_tool, json!({}), &mobile_ctx).await.unwrap();
        assert!(!out.success, "QQ tool `{qq_tool}` MUST be blocked on mobile");
    }

    // High-risk `group_mute` without confirmation -> core intercepts & creates pending_action, NEVER calls OneBot!
    let qq_unconfirmed = make_ctx(&tmp, Arc::clone(&db), ChannelMask::QQ_GROUP, false);
    let wait = reg
        .execute("group_mute", json!({ "user_id": "10010", "duration": 60 }), &qq_unconfirmed)
        .await
        .unwrap();
    assert!(wait.protocol.pending);
    assert!(transport.calls.lock().unwrap().is_empty());

    // Once confirmed -> flows through `channel.call_tool` RPC -> `NapCatPlugin` -> `MockOneBot::set_group_ban`!
    let qq_confirmed = make_ctx(&tmp, Arc::clone(&db), ChannelMask::QQ_GROUP, true);
    let done = reg
        .execute("group_mute", json!({ "user_id": "10010", "duration": 60 }), &qq_confirmed)
        .await
        .unwrap();
    assert!(done.success && done.protocol.ok);
    assert_eq!(transport.calls.lock().unwrap()[0].0, "set_group_ban");

    // 3. Full-duplex Host RPC: plugin queries/deletes SQLite join requests & recent joins strictly via `host.*` RPC!
    let now_ms = Utc::now().timestamp_millis();
    db.save_group_join_request(GroupJoinRequestRow {
        group_id: "88888".into(),
        user_id: "22222".into(),
        flag: "flag-abc".into(),
        sub_type: "add".into(),
        source: "onebot".into(),
        comment: "hello".into(),
        nickname: Some("Newbie".into()),
        created_at: now_ms,
        expires_at: now_ms + 60_000,
    })
    .await
    .unwrap();
    let req_list = reg.execute("group_request_list", json!({}), &qq_confirmed).await.unwrap();
    assert_eq!(req_list.data["count"], 1);
    let handled = reg
        .execute("group_request_handle", json!({ "flag": "flag-abc", "approve": true }), &qq_confirmed)
        .await
        .unwrap();
    assert!(handled.success);
    let req_list_after = reg.execute("group_request_list", json!({}), &qq_confirmed).await.unwrap();
    assert_eq!(req_list_after.data["count"], 0);

    db.record_group_member_join(GroupMemberJoinRow {
        group_id: "88888".into(),
        user_id: "10010".into(),
        operator_id: None,
        nickname: Some("Bob".into()),
        join_time_ms: now_ms,
        expires_at: now_ms + 60_000,
    })
    .await
    .unwrap();
    let mlist = reg.execute("group_member_list", json!({}), &qq_confirmed).await.unwrap();
    assert_eq!(mlist.data["total"], 2);
    assert_eq!(mlist.data["recent_joins"].as_array().unwrap().len(), 1);

    // 4. Disconnect plugin -> tools & dynamic skills automatically unmount!
    bridge_stop.cancel();
    let _ = bridge_task.await;
    for _ in 0..40 {
        if !router.active_tool_names().await.contains(&"group_mute".to_string()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!router.active_tool_names().await.contains(&"group_mute".to_string()));
    assert!(!catalog.load(true).iter().any(|s| s.name == "group-operations"));

    gw.shutdown().await;
}

#[tokio::test]
async fn reverse_ws_enforces_bearer_parses_faces_and_correlates_actions() {
    let repo_face_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("data/qq_face_map.json");
    let faces = Arc::new(QqFaceMap::load_from_file(&repo_face_path));
    assert!(!faces.is_empty(), "expected non-empty plugins/qq-napcat/data/qq_face_map.json");

    let shutdown = CancellationToken::new();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let cfg = NapCatInstanceConfig {
        enabled: true,
        plugin_id: "napcat-test".into(),
        bot_id: "10001".into(),
        display_name: "TestBot".into(),
        mode: "reverse_ws".into(),
        bind: "127.0.0.1:0".into(),
        ws_path: "/onebot/v11/ws".into(),
        forward_url: String::new(),
        access_token: "napcat-secret-tok".into(),
        master_qq_ids: vec!["77777".into()],
    };
    let plugin = NapCatPlugin::start_from_config(cfg, faces, Vec::new(), ev_tx, shutdown.clone())
        .await
        .unwrap();
    let addr = plugin.ws_transport().unwrap().bound_reverse_addr().await.unwrap();
    let ws_url = format!("ws://{addr}/onebot/v11/ws");

    // Wrong token rejected with 401
    let mut bad_req = ws_url.clone().into_client_request().unwrap();
    bad_req.headers_mut().insert("Authorization", "Bearer wrong".parse().unwrap());
    assert!(tokio_tungstenite::connect_async(bad_req).await.is_err());

    // Valid token connects
    let mut good_req = ws_url.into_client_request().unwrap();
    good_req
        .headers_mut()
        .insert("Authorization", "Bearer napcat-secret-tok".parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(good_req).await.unwrap();
    let (mut sink, mut stream) = ws.split();

    // Simulated NapCat pushes group message with a face segment
    sink.send(TungMsg::Text(
        json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10001,
            "group_id": 555666,
            "user_id": 77777,
            "message_id": 9001,
            "time": 1700000000,
            "sender": { "nickname": "Owner", "card": "群主", "role": "owner" },
            "message": [
                { "type": "text", "data": { "text": "你好" } },
                { "type": "face", "data": { "id": "14" } }
            ]
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let ev = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
        .await
        .unwrap()
        .unwrap();
    match ev {
        ChannelEvent::Message { is_master, group_id, segments, .. } => {
            assert!(is_master);
            assert_eq!(group_id.as_deref(), Some("555666"));
            assert!(segments.iter().any(|s| matches!(s, MessageSegment::Face { id, name: Some(_), .. } if id == "14")));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // Core calls `plugin.send_message`, simulated NapCat answers with matching `echo`!
    let responder = tokio::spawn(async move {
        if let Some(Ok(TungMsg::Text(txt))) = stream.next().await {
            let v: Value = serde_json::from_str(&txt).unwrap();
            assert_eq!(v["action"], "send_group_msg");
            let echo = v["echo"].as_str().unwrap().to_string();
            sink.send(TungMsg::Text(
                json!({
                    "status": "ok",
                    "retcode": 0,
                    "data": { "message_id": 9002 },
                    "echo": echo
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        }
    });

    let send_res = plugin
        .send_message(OutboundMessage {
            target_group_id: Some("555666".into()),
            target_user_id: None,
            quote_message_id: Some("9001".into()),
            reply_context_token: None,
            recall_after_seconds: None,
            segments: vec![MessageSegment::Text { text: "收到".into() }],
        })
        .await
        .unwrap();
    assert_eq!(send_res.message_id.as_deref(), Some("9002"));

    let _ = responder.await;
    plugin.shutdown().await;
}
