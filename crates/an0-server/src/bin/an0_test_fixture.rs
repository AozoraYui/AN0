//! Drop-in deterministic integration fixture binary matching
//! `AN0-APP/app/src/test/fixtures/mobile-server.mjs`.
//!
//! Invoked by Android `AnoSocketTest.integratesWithPluginRegistrationBindingChatResumeAndLogout`
//! via `NODE_BINARY=/path/to/an0-test-fixture ./gradlew testDebugUnitTest ...`
//! (ignoring `argv[1]`).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use an0_config::{ConfigStore, MobileWsConfig, ModelGroup, RegistrationMode, RuntimePaths};
use an0_llm::{
    ChatTurn, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse, ModelPoolView,
    ModelTestOutcome, ModelTestTarget, QuickIntentOptions, TokenUsage,
};
use an0_mobile_ws::{MobileWsOptions, MobileWsServer};
use an0_storage::{AccountStore, An0Db, HistoryMediaStore, SystemEventBus};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const GENERATED_PNG_DATA_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

struct FixtureLlm;

#[async_trait]
impl LlmBackend for FixtureLlm {
    async fn make_request(
        &self,
        _turns: &[ChatTurn],
        opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        if opts.stage == "mobile_chat_input_safety" || opts.stage == "mobile_draw_only_input_safety"
        {
            return Ok(LlmResponse {
                data: r#"{"decision":"allow","confidence":0.99,"categories":[]}"#.to_string(),
                model_id: "fixture-review-model".to_string(),
                provider_id: "fixture".to_string(),
                finish_reason: Some("stop".to_string()),
                usage: None,
                elapsed_ms: 1,
                ..Default::default()
            });
        }
        if opts.request_type == LlmRequestType::Image {
            return Ok(LlmResponse {
                data: GENERATED_PNG_DATA_URI.to_string(),
                model_id: format!("vendor/{}-image-model", opts.model_group.as_str()),
                provider_id: "fixture".to_string(),
                finish_reason: Some("stop".to_string()),
                usage: Some(TokenUsage {
                    prompt_tokens: Some(15),
                    completion_tokens: Some(9),
                    total_tokens: Some(24),
                    reasoning_tokens: None,
                }),
                elapsed_ms: 2,
                ..Default::default()
            });
        }
        Ok(LlmResponse {
            data: "## ANO 测试回复\n\n**连接成功**，这条回复会写入共享记忆。".to_string(),
            model_id: "vendor/final-chat-model".to_string(),
            provider_id: "fixture".to_string(),
            finish_reason: Some("stop".to_string()),
            usage: Some(TokenUsage {
                prompt_tokens: Some(42),
                completion_tokens: Some(18),
                total_tokens: Some(60),
                reasoning_tokens: None,
            }),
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
            available_draw: vec![ModelGroup::Flash, ModelGroup::Pro],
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
        _reference: &str,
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
            provider: Some("fixture".into()),
            provider_id: Some("fixture".into()),
            model_id: Some("vendor/final-chat-model".into()),
            model_key: Some("fixture".into()),
            alias: None,
            request_type: "chat".into(),
            elapsed_ms: 1,
            multimodal: true,
            data: Some("ok".into()),
            usage: None,
            candidates: Vec::new(),
        }
    }
}

fn main() -> ExitCode {
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(err) => {
            eprintln!("fixture runtime error: {err}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run_fixture()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("fixture error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run_fixture() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let mut paths = RuntimePaths::from_root(tmp.path());
    let repo_templates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    if repo_templates.exists() {
        paths.config_template_dir = repo_templates;
    }

    let config_store = Arc::new(ConfigStore::load(paths)?);
    let account_store = Arc::new(AccountStore::open(tmp.path().join("account.db"))?);
    let db = Arc::new(An0Db::open(tmp.path().join("memory.db"))?);
    let event_bus = SystemEventBus::open_in_memory()?;
    let pictures_dir = tmp.path().join("pictures");
    let ai_pictures_dir = tmp.path().join("ai_pictures");
    let media_store = Arc::new(HistoryMediaStore::new(
        pictures_dir.clone(),
        ai_pictures_dir.clone(),
    ));

    let now_ms = Utc::now().timestamp_millis();
    let access = account_store.ensure_server_access_key(now_ms).await?;
    let (pairing, _) = account_store.create_qq_pairing_token("123456789", now_ms).await?;

    let ws_cfg = MobileWsConfig {
        enabled: true,
        port: 0,
        max_auth_per_minute: 120,
        max_handshakes_per_minute: 120,
        draw_image_enabled: true,
        registration_mode: RegistrationMode::Open,
        registration_enabled: true,
        ..MobileWsConfig::default()
    };

    let server = MobileWsServer::start(
        config_store,
        Arc::new(FixtureLlm),
        account_store,
        db,
        media_store,
        MobileWsOptions {
            config_override: Some(ws_cfg),
            mobile_ws_config_file: Some(tmp.path().join("mobile_ws.yaml")),
            secret_writer: Some(Arc::new(|_, _| {})),
            event_bus: Some(event_bus),
            enable_agent_tools: false,
            ..Default::default()
        },
    )
    .await?;

    let access_tok = access.created_token.unwrap_or_default();
    let info = json!({
        "url": server.ws_url(),
        "access": access_tok,
        "pairing": pairing,
        "picturesDir": pictures_dir.to_string_lossy(),
        "aiPicturesDir": ai_pictures_dir.to_string_lossy(),
    });
    {
        let mut out = std::io::stdout().lock();
        writeln!(out, "ANO_FIXTURE:{info}")?;
        out.flush()?;
    }

    // Shutdown cleanly on stdin EOF, SIGINT, or SIGTERM
    let shutdown = CancellationToken::new();
    let stdin_cancel = shutdown.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        let mut stdin = std::io::stdin();
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 {
                break;
            }
        }
        stdin_cancel.cancel();
    });

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = shutdown.cancelled() => {}
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = shutdown.cancelled() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }

    server.shutdown().await;
    drop(tmp);
    Ok(())
}
