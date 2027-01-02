#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use an0_config::{ConfigStore, ModelGroup, RuntimePaths};
use an0_llm::{
    ChatTurn, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse, ModelPoolView,
    ModelTestOutcome, ModelTestTarget, QuickIntentOptions,
};
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_storage::An0Db;
use an0_tools::*;
use an0_vector::{DeterministicHashEmbedder, VectorMemoryEngine, VectorStore};
use async_trait::async_trait;
use dashmap::DashMap;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct MockLlm {
    reply: Mutex<String>,
}

impl MockLlm {
    fn new(reply: impl Into<String>) -> Self {
        Self {
            reply: Mutex::new(reply.into()),
        }
    }
}

#[async_trait]
impl LlmBackend for MockLlm {
    async fn make_request(
        &self,
        _turns: &[ChatTurn],
        _opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        Ok(LlmResponse {
            data: self.reply.lock().unwrap().clone(),
            model_id: "mock-1".into(),
            provider_id: "mock".into(),
            finish_reason: Some("stop".into()),
            usage: None,
            elapsed_ms: 1,
            ..Default::default()
        })
    }

    async fn quick_intent_request(
        &self,
        turns: &[ChatTurn],
        _opts: &QuickIntentOptions,
        _validator: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
    ) -> Result<Option<LlmResponse>, LlmError> {
        Ok(Some(
            self.make_request(turns, &LlmRequestOptions::default())
                .await?,
        ))
    }

    fn has_intent_models(&self) -> bool {
        true
    }
    fn has_multimodal_intent_model(&self) -> bool {
        true
    }
    fn model_pool_view(&self) -> ModelPoolView {
        ModelPoolView {
            default_group: ModelGroup::Flash,
            available_chat: vec![ModelGroup::Flash],
            available_draw: vec![ModelGroup::Flash],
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
        _reference: &str,
        _request_type: Option<LlmRequestType>,
        _prompt: Option<&str>,
        _timeout_ms: Option<u64>,
        _cancel: CancellationToken,
        _persist_now: bool,
    ) -> ModelTestOutcome {
        unreachable!()
    }
}

fn make_test_env(llm_reply: &str) -> (TempDir, ToolContext) {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("config_template")).unwrap();
    fs::create_dir_all(root.join("config")).unwrap();
    fs::create_dir_all(root.join("data/database")).unwrap();

    let models_yaml = r#"
providers:
  - id: mock
    name: Mock
    base_url: http://127.0.0.1:9999/v1
    api_key: test-key
models:
  - id: m1
    provider: mock
    alias: m1
model_groups:
  flash:
    chat_models: [m1]
    draw_models: []
---
vector_memory:
  enabled: true
shell_exec_timeout_ms: 2000
shell_exec_max_timeout_ms: 5000
"#;
    fs::write(root.join("config/models_config.yaml"), models_yaml).unwrap();
    for tpl in [
        "access_control.yaml",
        "ai_name.yaml",
        "ai_prompt.yaml",
        "draw_presets.yaml",
        "mobile_ws.yaml",
        "trusted_groups.yaml",
    ] {
        fs::write(root.join("config_template").join(tpl), "").unwrap();
    }
    fs::write(root.join("config_template/disabled_models.json"), "[]").unwrap();
    fs::write(root.join("config_template/model_status.json"), "{}").unwrap();
    fs::write(root.join("config_template/models_config.yaml"), models_yaml).unwrap();

    let paths = RuntimePaths::from_root(root);
    let config = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let db = Arc::new(An0Db::open(paths.an0_db_file()).unwrap());
    let vstore = Arc::new(VectorStore::open(paths.vectors_db_file()).unwrap());
    let vector = Arc::new(VectorMemoryEngine::new(
        Arc::clone(&config),
        Arc::clone(&db),
        vstore,
        Some(Arc::new(DeterministicHashEmbedder::new("test-hash", 64))),
    ));
    let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    let web_fetcher = Arc::new(WebFetchClient::new(browser));
    let web_search = Arc::new(WebSearchClient::new());

    let ctx = ToolContext {
        paths: paths.clone(),
        config,
        db,
        event_bus: None,
        llm: Arc::new(MockLlm::new(llm_reply)),
        vector: Some(vector),
        web_fetcher,
        web_search,
        image_deliverer: None,
        last_resolved_paths: Arc::new(DashMap::new()),
        platform: "mobile_client".into(),
        channel_mask: ChannelMask::MOBILE,
        user_id: "u_test".into(),
        group_id: None,
        is_master: true,
        mobile_admin: true,
        content_safety_admin: true,
        enforce_tool_scope: false,
        authorized_tool_names: HashSet::new(),
        authorized_master_tool_names: MOBILE_ADMIN_DELEGATED_TOOLS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        user_message: String::new(),
        original_user_message: String::new(),
        request_id: "req-test".into(),
        stage: "test".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: false,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: vec![root.to_path_buf()],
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
    };
    (dir, ctx)
}

#[tokio::test]
async fn redline_1_tool_scope_and_mobile_admin_delegation_enforced() {
    let (_dir, mut ctx) = make_test_env("ok");
    let reg = build_core_tool_registry();
    assert_eq!(reg.tool_names().len(), 41);
    assert_eq!(MOBILE_ADMIN_DELEGATED_TOOLS.len(), 36);

    // Layer 3 Redline #1: even master cannot execute a tool outside authorized_tool_names when enforce_tool_scope=true
    ctx.enforce_tool_scope = true;
    ctx.authorized_tool_names = HashSet::from(["weather".to_string()]);
    let blocked = reg
        .execute("system_info", json!({}), &ctx)
        .await
        .unwrap();
    assert!(!blocked.success);
    assert!(!blocked.protocol.ok);
    assert_eq!(blocked.protocol.status, ToolResultStatus::Blocked);
    assert!(blocked.error.unwrap().contains("不在本轮用户请求授权范围内"));

    // Non-master mobile non-admin cannot call master-only tools
    ctx.enforce_tool_scope = false;
    ctx.is_master = false;
    ctx.mobile_admin = false;
    let denied = reg
        .execute("shell_exec", json!({ "command": "echo hi" }), &ctx)
        .await
        .unwrap();
    assert!(!denied.success);
    assert!(denied.error.unwrap().contains("权限不足"));

    // Mobile admin WITH authorized_master_tool_names CAN call delegated tool
    ctx.mobile_admin = true;
    let allowed = reg
        .execute("workspace_list", json!({ "path": "." }), &ctx)
        .await
        .unwrap();
    assert!(allowed.success);
    assert!(allowed.protocol.ok);
}

#[tokio::test]
async fn redline_2_dangling_symlink_escape_and_sensitive_paths_blocked() {
    let (dir, ctx) = make_test_env("ok");
    let outside = TempDir::new().unwrap();
    let root = dir.path();

    // 1. Dangling symlink pointing outside workspace to a non-existent file!
    let dangling_escape = root.join("dangling_out.txt");
    symlink(outside.path().join("escaped_new.txt"), &dangling_escape).unwrap();
    let opts = PathCheckOptions {
        enforce_workspace_roots: true,
        block_sensitive: true,
        allowed_roots: vec![root.to_path_buf()],
        allowed_read_only_roots: Vec::new(),
    };
    let check = check_path_allowed_for_write(&dangling_escape, &ctx.paths, &opts);
    assert!(
        !check.allowed,
        "dangling symlink escaping workspace MUST be rejected"
    );

    // 2. Dangling ancestor directory symlink pointing outside workspace!
    let dir_link = root.join("linked_dir");
    symlink(outside.path().join("future_sub"), &dir_link).unwrap();
    let nested_escape = dir_link.join("deep/file.txt");
    let check2 = check_path_allowed_for_write(&nested_escape, &ctx.paths, &opts);
    assert!(
        !check2.allowed,
        "dangling ancestor dir symlink escaping workspace MUST be rejected"
    );

    // 3. Symlink loop (> 12 hops) must fail cleanly
    let loop_a = root.join("loop_a");
    let loop_b = root.join("loop_b");
    symlink(&loop_b, &loop_a).unwrap();
    symlink(&loop_a, &loop_b).unwrap();
    let check_loop = check_path_allowed_for_write(&loop_a, &ctx.paths, &opts);
    assert!(!check_loop.allowed);
    assert!(check_loop.reason.unwrap().contains("软链接层数过多"));

    // 4. Sensitive paths vs safe templates
    assert!(is_sensitive_workspace_path(&root.join(".env")));
    assert!(is_sensitive_workspace_path(&root.join(".env.production")));
    assert!(!is_sensitive_workspace_path(&root.join(".env.example")));
    assert!(is_sensitive_workspace_path(&root.join("config/models_config.yaml")));
    assert!(is_sensitive_workspace_path(&root.join("config/mobile_ws.yaml")));
    assert!(is_sensitive_workspace_path(&root.join("data/database/an0.db")));
    assert!(is_sensitive_workspace_path(&root.join("secret.pem")));
    assert!(is_sensitive_workspace_path(std::path::Path::new("/etc/shadow")));
    assert!(!is_sensitive_workspace_path(
        &root.join("config_template/models_config.yaml")
    ));
}

#[tokio::test]
async fn workspace_tools_search_patch_verify_and_config_manage_work_end_to_end() {
    let (dir, ctx) = make_test_env("ok");
    let root = dir.path();
    let reg = build_core_tool_registry();

    // Seed workspace files including sensitive .env (must be invisible to search & read!)
    fs::write(root.join(".env"), "API_SECRET=SHOULD_NEVER_LEAK\n").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    let sample_path = root.join("src/sample.json");
    fs::write(&sample_path, "{\n  \"greeting\": \"hello\",\n  \"count\": 1\n}\n").unwrap();
    fs::set_permissions(&sample_path, fs::Permissions::from_mode(0o640)).unwrap();

    // workspace_search must find "hello" in src/sample.json and NEVER leak .env
    let search_secret = reg
        .execute(
            "workspace_search",
            json!({ "query": "SHOULD_NEVER_LEAK", "path": "." }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(search_secret.protocol.ok);
    assert_eq!(search_secret.data["count"].as_u64(), Some(0));

    let search_ok = reg
        .execute(
            "workspace_search",
            json!({ "query": "hello", "path": "." }),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(search_ok.data["count"].as_u64(), Some(1));

    // workspace_read
    let read_res = reg
        .execute("workspace_read", json!({ "path": "src/sample.json" }), &ctx)
        .await
        .unwrap();
    assert!(read_res.protocol.ok);
    assert!(read_res.formatted.contains("greeting"));

    // workspace_patch preserves permissions & verifies readback
    let patch_res = reg
        .execute(
            "workspace_patch",
            json!({
                "path": "src/sample.json",
                "old_text": "\"hello\"",
                "new_text": "\"world\""
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(patch_res.protocol.ok);
    assert!(patch_res.protocol.verified);
    assert_eq!(patch_res.protocol.changed, Some(true));
    assert_eq!(
        fs::metadata(&sample_path).unwrap().permissions().mode() & 0o777,
        0o640
    );

    // workspace_verify passes on valid JSON
    let verify_ok = reg
        .execute(
            "workspace_verify",
            json!({ "path": "src/sample.json", "include_git_diff": false }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(verify_ok.protocol.verified);

    // config_manage: set, append, get, delete, RFC 6901 pointer, backup creation & __proto__ block
    let cfg_path = root.join("app.yaml");
    fs::write(&cfg_path, "groups:\n  \"100\":\n    disable:\n      - a\n").unwrap();
    let upd = reg
        .execute(
            "config_manage",
            json!({
                "action": "update",
                "path": cfg_path.to_string_lossy(),
                "key_path": "/groups/100/disable",
                "operation": "append",
                "value": "b",
                "backup": true
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(upd.protocol.ok);
    assert!(upd.protocol.verified);
    assert_eq!(upd.protocol.changed, Some(true));
    let backup = upd.data["backupPath"].as_str().unwrap();
    assert!(PathBuf::from(backup).exists());

    let proto_err = reg
        .execute(
            "config_manage",
            json!({
                "action": "get",
                "path": cfg_path.to_string_lossy(),
                "key_path": "__proto__.polluted"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!proto_err.protocol.ok);
    assert!(proto_err.protocol.error.contains("原型链"));
}

#[tokio::test]
async fn shell_exec_process_group_kill_risk_tokenizer_and_system_info_work() {
    let (_dir, mut ctx) = make_test_env("ok");
    let reg = build_core_tool_registry();

    // Hardware readonly diagnostic tokenizer tests
    assert_eq!(
        classify_shell_command_risk("sensors -u && smartctl -H /dev/sda && nvme smart-log /dev/nvme0n1"),
        ToolRisk::Low
    );
    assert_ne!(classify_shell_command_risk("sensors -s"), ToolRisk::Low);
    assert_ne!(classify_shell_command_risk("nvme format /dev/nvme0n1"), ToolRisk::Low);
    assert_ne!(classify_shell_command_risk("smartctl -t short /dev/sda"), ToolRisk::Low);
    assert_eq!(classify_shell_command_risk("rm -rf /tmp/foo"), ToolRisk::High);
    assert_eq!(classify_shell_command_risk("bash -c 'echo hi'"), ToolRisk::High);

    // High-risk shell_exec without confirmation creates pending action instead of running!
    let pending = reg
        .execute("shell_exec", json!({ "command": "rm -f /tmp/does_not_exist_an0_test" }), &ctx)
        .await
        .unwrap();
    assert!(pending.protocol.pending);
    assert!(pending.protocol.needs_confirmation);

    // Safe command runs and returns stdout
    let ok = reg
        .execute("shell_exec", json!({ "command": "echo hello_an0" }), &ctx)
        .await
        .unwrap();
    assert!(ok.protocol.ok);
    assert_eq!(ok.data["stdout"].as_str(), Some("hello_an0"));

    // Timeout kills process group promptly when detach_on_timeout=false
    ctx.confirmed_pending_action = true;
    let timed = reg
        .execute(
            "shell_exec",
            json!({ "command": "sleep 30", "timeout_ms": 500, "detach_on_timeout": false }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!timed.protocol.ok);
    assert_eq!(timed.data["timedOut"].as_bool(), Some(true));

    // Terminal ANSI strip & SSH disconnect detection
    assert_eq!(
        sanitize_terminal_output("\x1b[32mhello\x1b[0m\r\n"),
        "hello"
    );
    let (state, reason) = detect_shell_session_connection_state(
        "packet_write_wait: Broken pipe\nConnection to 10.0.0.5 closed.",
    );
    assert_eq!(state, "disconnected");
    assert!(!reason.is_empty());

    // Pure-Rust sysinfo system_info tool
    let sys = reg.execute("system_info", json!({}), &ctx).await.unwrap();
    assert!(sys.protocol.ok);
    assert!(sys.formatted.contains("实时系统状态信息"));
}

#[tokio::test]
async fn user_profile_update_and_real_skill_catalog_integrity() {
    let (_dir, ctx) = make_test_env("基本信息与称呼：\n由依\n偏好与习惯：\n喜欢 Rust");
    let reg = build_core_tool_registry();

    // Update user profile in source_text mode on mobile
    let upd = reg
        .execute(
            "user_profile_update",
            json!({ "source_text": "我喜欢 Rust，叫我由依", "mode": "source_text" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(upd.protocol.ok);
    assert!(upd.protocol.verified);
    let stored = ctx.db.get_user_profile("u_test").await.unwrap().unwrap();
    assert!(stored.contains("由依"));

    // Verify all 6 core SKILL.md files in the repo (QQ-exclusive skills now live under plugins/qq-napcat/skills/)!
    let repo_skills_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("skills");
    let catalog = SkillCatalog::new(repo_skills_dir);
    let loaded = catalog.load(true);
    assert_eq!(loaded.len(), 7, "expected all 7 core skills/*/SKILL.md to load");

    let known: HashSet<&str> = ALL_KNOWN_SKILL_TOOLS.iter().copied().collect();
    let report = verify_skill_catalog_integrity(&loaded, &known, CORE_TOOL_NAMES);
    assert!(
        report.is_valid(),
        "skill catalog integrity failed: unknown={:?}, uncovered={:?}",
        report.unknown_skill_tools,
        report.uncovered_core_tools
    );

    // Skill selection skips casual greetings and selects relevant skills with <= 3 limit
    let all_core: HashSet<String> = CORE_TOOL_NAMES.iter().map(|s| (*s).to_string()).collect();
    let opts = SkillSelectOptions::with_defaults(all_core, true);
    assert!(catalog.select_relevant("你好", &opts).is_empty());
    let web_skills = catalog.select_relevant("帮我搜索最新 Rust 版本并打开网页链接核实来源", &opts);
    assert!(!web_skills.is_empty());
    assert_eq!(web_skills[0].skill.name, "web-research");
    let guidance = format_skill_guidance(&web_skills, None);
    assert!(guidance.chars().count() <= 12_000);
    assert!(guidance.contains("web-research"));
}

#[tokio::test]
async fn system_events_query_tool_and_non_admin_isolation() {
    let (_dir, mut ctx) = make_test_env("ok");
    let bus = an0_storage::SystemEventBus::open_in_memory().unwrap();
    bus.emit(
        an0_storage::NewSystemEvent::new(
            an0_storage::EventCategory::LlmFailover,
            an0_storage::EventSeverity::Warn,
            "an0-llm",
            "qianye/gemini-3.8-flash 配额耗尽冷却 300s",
        )
        .with_dedup_key("llm:quota:test"),
    );
    bus.emit(an0_storage::NewSystemEvent::new(
        an0_storage::EventCategory::Auth,
        an0_storage::EventSeverity::Info,
        "mobile_ws",
        "aozorayui 密码登录成功",
    ));
    ctx.event_bus = Some(bus);

    let reg = build_core_tool_registry();
    let res = reg
        .execute(
            "system_events_query",
            json!({ "category": "llm_failover", "min_severity": "warn", "limit": 10 }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(res.protocol.ok);
    assert!(res.protocol.verified);
    let events = res.protocol.facts["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert!(events[0]["summary"].as_str().unwrap().contains("gemini-3.8-flash"));

    // Non-admin mobile user must be blocked from Master tool `system_events_query`
    ctx.is_master = false;
    ctx.mobile_admin = false;
    let denied = reg
        .execute("system_events_query", json!({}), &ctx)
        .await
        .unwrap();
    assert!(!denied.protocol.ok);
}

#[tokio::test]
async fn stage_a_observed_state_write_apply_patch_verify_spill_skill_todo_and_fts5() {
    let (dir, mut ctx) = make_test_env("ok");
    let root = dir.path();
    let reg = build_core_tool_registry();

    // 1. ObservedStateGate: workspace_patch BEFORE workspace_read must fail with FS_NOT_OBSERVED
    let target = root.join("demo.toml");
    fs::write(&target, "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
    let unread_patch = reg
        .execute(
            "workspace_patch",
            json!({ "path": "demo.toml", "old_text": "0.1.0", "new_text": "0.2.0" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!unread_patch.protocol.ok);
    assert_eq!(unread_patch.data["code"], "FS_NOT_OBSERVED");

    // Read -> patch succeeds -> external write triggers CAS FS_STALE_VERSION
    let read_ok = reg
        .execute("workspace_read", json!({ "path": "demo.toml" }), &ctx)
        .await
        .unwrap();
    assert!(read_ok.protocol.ok);
    let patch_ok = reg
        .execute(
            "workspace_patch",
            json!({ "path": "demo.toml", "old_text": "0.1.0", "new_text": "0.2.0" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(patch_ok.protocol.ok);
    fs::write(&target, "[package]\nname = \"demo\"\nversion = \"0.9.9\"\n").unwrap();
    let stale_patch = reg
        .execute(
            "workspace_patch",
            json!({ "path": "demo.toml", "old_text": "0.9.9", "new_text": "1.0.0" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!stale_patch.protocol.ok);
    assert_eq!(stale_patch.data["code"], "FS_STALE_VERSION");

    // 2. workspace_write: new file succeeds, blind overwrite of existing file rejected
    let created = reg
        .execute(
            "workspace_write",
            json!({ "path": "notes.toml", "content": "[meta]\nok = true\n" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(created.protocol.ok);
    let blind_overwrite = reg
        .execute(
            "workspace_write",
            json!({ "path": "notes.toml", "content": "[meta]\nok = false\n" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!blind_overwrite.protocol.ok);
    assert_eq!(blind_overwrite.data["code"], "FS_ALREADY_EXISTS");

    // 3. apply_patch: All-or-Nothing preflight (if file #2 fails preflight, file #1 is NOT written)
    let f1 = root.join("multi_a.txt");
    let f2 = root.join("multi_b.txt");
    fs::write(&f1, "alpha\nbeta\n").unwrap();
    fs::write(&f2, "one\ntwo\n").unwrap();
    // Only read f1, do NOT read f2 -> preflight fails on f2 -> f1 must stay untouched!
    assert!(
        reg.execute("workspace_read", json!({ "path": "multi_a.txt" }), &ctx)
            .await
            .unwrap()
            .protocol
            .ok
    );
    let bad_patch = "*** Begin Patch\n*** Update File: multi_a.txt\n@@\n alpha\n-beta\n+BETA\n*** Update File: multi_b.txt\n@@\n one\n-two\n+TWO\n*** End Patch";
    let atomic_fail = reg
        .execute("apply_patch", json!({ "patch": bad_patch }), &ctx)
        .await
        .unwrap();
    assert!(!atomic_fail.protocol.ok);
    assert_eq!(fs::read_to_string(&f1).unwrap(), "alpha\nbeta\n");

    // Now read f2 as well -> apply_patch commits both atomically + adds multi_c.txt
    assert!(
        reg.execute("workspace_read", json!({ "path": "multi_b.txt" }), &ctx)
            .await
            .unwrap()
            .protocol
            .ok
    );
    let good_patch = "*** Begin Patch\n*** Update File: multi_a.txt\n@@\n alpha\n-beta\n+BETA\n*** Update File: multi_b.txt\n@@\n one\n-two\n+TWO\n*** Add File: multi_c.txt\n+gamma\n*** End Patch";
    let atomic_ok = reg
        .execute("apply_patch", json!({ "patch": good_patch }), &ctx)
        .await
        .unwrap();
    assert!(atomic_ok.protocol.ok);
    assert_eq!(fs::read_to_string(&f1).unwrap(), "alpha\nBETA\n");
    assert_eq!(fs::read_to_string(&f2).unwrap(), "one\nTWO\n");
    assert_eq!(fs::read_to_string(root.join("multi_c.txt")).unwrap(), "gamma\n");

    // 4. workspace_verify on .toml (valid vs invalid) and standalone .rs
    let v_toml_ok = reg
        .execute("workspace_verify", json!({ "path": "notes.toml", "include_git_diff": false }), &ctx)
        .await
        .unwrap();
    assert!(v_toml_ok.protocol.verified);

    fs::write(root.join("broken.toml"), "[broken\nkey = 1\n").unwrap();
    let v_toml_bad = reg
        .execute("workspace_verify", json!({ "path": "broken.toml", "include_git_diff": false }), &ctx)
        .await
        .unwrap();
    assert!(!v_toml_bad.protocol.verified);

    fs::write(root.join("valid_lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
    let v_rs_ok = reg
        .execute("workspace_verify", json!({ "path": "valid_lib.rs", "include_git_diff": false }), &ctx)
        .await
        .unwrap();
    assert!(v_rs_ok.protocol.verified);

    // 5. SpillStore integration with shell_exec + read-only spill root access via workspace_read
    let big_shell = reg
        .execute("shell_exec", json!({ "command": "seq 1 5000" }), &ctx)
        .await
        .unwrap();
    assert!(big_shell.protocol.ok);
    let stdout_str = big_shell.data["stdout"].as_str().unwrap();
    assert!(stdout_str.starts_with("1\n2\n"));
    assert!(stdout_str.contains("\n5000"));
    let spill_locator = big_shell.data["spill"]["stdout"]["locator"]
        .as_str()
        .expect("oversized shell_exec stdout must spill to disk");
    // workspace_read MUST be able to read the session spill file, while workspace_patch MUST refuse writing it!
    let read_spill = reg
        .execute("workspace_read", json!({ "path": spill_locator }), &ctx)
        .await
        .unwrap();
    assert!(read_spill.protocol.ok);
    let write_spill = reg
        .execute(
            "workspace_write",
            json!({ "path": spill_locator, "content": "tamper", "overwrite": true }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!write_spill.protocol.ok);

    // 6. skill_read on-demand & role check
    ctx.paths.skills_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../skills");
    let skill_res = reg
        .execute("skill_read", json!({ "name": "project-maintenance" }), &ctx)
        .await
        .unwrap();
    assert!(skill_res.protocol.ok);
    assert!(skill_res.formatted.contains("workspace_patch"));

    // 7. todo_write tool
    let todo_res = reg
        .execute(
            "todo_write",
            json!({
                "todos": [
                    { "content": "检查编译", "status": "completed" },
                    { "content": "补充测试", "status": "in_progress" }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(todo_res.protocol.ok);
    assert_eq!(todo_res.data["completed"], 1);
    assert_eq!(todo_res.data["in_progress"], 1);

    // 8. SQLite FTS5 hybrid memory_search (even when vector engine is None!)
    ctx.db
        .append_conversation_turns(
            &ctx.user_id,
            vec![an0_storage::HistoryTurnInput {
                role: "user".into(),
                parts: json!([{ "text": "排查端口 192.168.2.194:3001 错误码 ERR_SOCKET_4291" }]),
                meta: json!({ "source": "mobile_chat" }),
                date_str: Some("2027-01-01".into()),
                created_at: None,
            }],
        )
        .await
        .unwrap();
    let fts_res = reg
        .execute("memory_search", json!({ "query": "ERR_SOCKET_4291" }), &ctx)
        .await
        .unwrap();
    assert!(fts_res.protocol.ok);
    assert!(fts_res.data["count"].as_u64().unwrap_or(0) >= 1);
    assert!(fts_res.formatted.contains("ERR_SOCKET_4291"));
}

#[tokio::test]
async fn stage_c_jobs_detach_sandbox_and_deliverables_end_to_end() {
    let (_dir, mut ctx) = make_test_env("ok");
    let reg = build_core_tool_registry();
    ctx.confirmed_pending_action = true;

    // 1. Background job lifecycle: shell_exec(run_in_background=true) -> job_list -> job_output -> job_kill
    let bg = reg
        .execute(
            "shell_exec",
            json!({
                "command": "echo bg_started; sleep 20",
                "run_in_background": true
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(bg.protocol.ok);
    let bg_job_id = bg.data["job_id"].as_str().unwrap().to_string();
    assert!(bg_job_id.starts_with("shell-"));

    let list = reg.execute("job_list", json!({}), &ctx).await.unwrap();
    assert!(list.protocol.ok);
    assert!(list.data["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|j| j["job_id"].as_str() == Some(bg_job_id.as_str())));

    let out = reg
        .execute(
            "job_output",
            json!({ "job_id": bg_job_id, "offset_bytes": 0, "wait_ms": 2000 }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.protocol.ok);
    assert!(out.data["output"].as_str().unwrap_or("").contains("bg_started"));

    let killed = reg
        .execute(
            "job_kill",
            json!({ "job_id": bg_job_id, "reason": "eval_cleanup" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(killed.protocol.ok);
    assert_eq!(killed.data["job"]["status"].as_str(), Some("killed"));

    // 2. Foreground timeout auto-detach (detach_on_timeout=true)
    let detached = reg
        .execute(
            "shell_exec",
            json!({
                "command": "echo detach_step1; sleep 15",
                "timeout_ms": 500,
                "detach_on_timeout": true
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(detached.protocol.ok);
    assert_eq!(detached.data["detached"].as_bool(), Some(true));
    let detached_id = detached.data["job_id"].as_str().unwrap().to_string();
    let _ = reg
        .execute("job_kill", json!({ "job_id": detached_id }), &ctx)
        .await
        .unwrap();

    // 3. Linux OS sandbox via shell_exec: ReadOnly blocks write with sandbox_denial
    if an0_tools::probe_host_sandbox_capabilities().bwrap_path.is_some() {
        ctx.sandbox_mode_override = Some(an0_config::ShellSandboxMode::ReadOnly);
        let probe_file = ctx.paths.workspace_dir.join("ro_should_fail.txt");
        let ro_res = reg
            .execute(
                "shell_exec",
                json!({
                    "command": format!("touch '{}'", probe_file.display()),
                    "timeout_ms": 5000
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!ro_res.protocol.ok);
        assert!(!probe_file.exists());
        assert_eq!(
            ro_res.data["sandboxFailure"]["kind"].as_str(),
            Some("sandbox_denial")
        );
        ctx.sandbox_mode_override = None;
    }

    // 4. Deliverables: workspace_write + present_file populate DeliverablesTracker
    let report_path = ctx.paths.workspace_dir.join("stage_c_report.md");
    let wr = reg
        .execute(
            "workspace_write",
            json!({
                "path": report_path.to_string_lossy(),
                "content": "# Report\nline 1\nline 2\n"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(wr.protocol.ok);

    let pres = reg
        .execute(
            "present_file",
            json!({
                "path": report_path.to_string_lossy(),
                "title": "Stage C 诊断报告",
                "description": "自动生成的分析报告"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(pres.protocol.ok);

    let changes = ctx.deliverables.changes();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].kind, "added");
    assert_eq!(changes[0].added_lines, 3);
    let presented = ctx.deliverables.presented();
    assert_eq!(presented.len(), 1);
    assert_eq!(presented[0].title, "Stage C 诊断报告");
    let summary = ctx.deliverables.format_summary().unwrap();
    assert!(summary.contains("改动 1 个文件"));
    assert!(summary.contains("Stage C 诊断报告"));
}

#[tokio::test]
async fn phase_v3_0_present_file_relative_readonly_tmux_and_worktree_session_switch() {
    let (_dir, mut ctx) = make_test_env("ok");
    let reg = build_core_tool_registry();

    // 1. Relative path in `present_file` MUST resolve against workspace_dir
    std::fs::write(ctx.paths.workspace_dir.join("rel_report.md"), "hello").unwrap();
    let pres_rel = reg
        .execute(
            "present_file",
            json!({ "path": "rel_report.md", "title": "相对路径交付物" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(pres_rel.protocol.ok, "present_file relative path failed: {:?}", pres_rel.data);

    // 2. `shell_session` MUST block mutating actions when ReadOnly sandbox override is set
    ctx.sandbox_mode_override = Some(an0_config::ShellSandboxMode::ReadOnly);
    let tmux_send = reg
        .execute(
            "shell_session",
            json!({ "action": "send", "input": "touch /tmp/nope" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!tmux_send.protocol.ok);
    assert_eq!(tmux_send.data["code"].as_str(), Some("SANDBOX_READ_ONLY_DENIED"));
    ctx.sandbox_mode_override = None;

    // 3. `enter_worktree` switches active workspace root for relative workspace_write/read,
    //    and `exit_worktree` restores main workspace without polluting it.
    let ws = ctx.paths.workspace_dir.clone();
    let init_ok = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&ws)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if init_ok {
        let _ = std::process::Command::new("git")
            .args(["config", "user.email", "test@an0.local"])
            .current_dir(&ws)
            .status();
        let _ = std::process::Command::new("git")
            .args(["config", "user.name", "AN0 Test"])
            .current_dir(&ws)
            .status();
        let _ = std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&ws)
            .status();
        let _ = std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&ws)
            .status();

        let enter = reg
            .execute("enter_worktree", json!({ "name": "v3_iso" }), &ctx)
            .await
            .unwrap();
        assert!(enter.protocol.ok, "enter_worktree failed: {:?}", enter.data);
        assert!(ctx.active_worktree.current_path().is_some());

        let wt_write = reg
            .execute(
                "workspace_write",
                json!({ "path": "wt_only.txt", "content": "isolated" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(wt_write.protocol.ok, "workspace_write inside worktree failed: {:?}", wt_write.data);
        // Main workspace MUST NOT have `wt_only.txt`
        assert!(!ws.join("wt_only.txt").exists());
        assert!(ctx.active_worktree.current_path().unwrap().join("wt_only.txt").exists());

        let exit = reg
            .execute(
                "exit_worktree",
                json!({ "name": "v3_iso", "force": true, "delete_branch": true }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(exit.protocol.ok, "exit_worktree failed: {:?}", exit.data);
        assert!(ctx.active_worktree.current_path().is_none());
    }
}
