pub mod conn;
pub mod handlers;
pub mod rate_limit;
pub mod state;
pub mod task_hub;
pub mod upgrade;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_agent::{AgentEngine, GoalManager, register_subagent_explore_tool};
use an0_config::{ConfigStore, DrawPreset, MobileWsConfig, ModelGroup};
use an0_llm::LlmBackend;
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_protocol::{MOBILE_HEARTBEAT_INTERVAL_MS, ServerFrame, SystemEventItem};
use an0_storage::{AccountStore, An0Db, HistoryMediaStore, ServerAccessKey, SystemEventBus};
use an0_tools::{LspManager, SkillCatalog, ToolRegistry, TurnCheckpointStore, build_core_tool_registry};
use an0_vector::VectorMemoryEngine;
use axum::Router;
use chrono::Utc;
use dashmap::DashMap;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::rate_limit::{AuthConcurrencyGate, RateLimiter};
use crate::state::{ConsoleSecretWriter, MobileServerStatus, ServerInner, default_console_secret_writer};
use crate::upgrade::handle_http_request;

pub use crate::state::MobileServerStatus as ServerStatus;

const BIND_HOST: &str = "127.0.0.1";

#[derive(Debug, Error)]
pub enum MobileWsError {
    #[error("mobile WS server is disabled in config")]
    Disabled,
    #[error("mobile WS server may only bind to 127.0.0.1, refused: {0}")]
    InvalidBindHost(String),
    #[error("default model group {0} is unavailable or not in allowed_model_groups")]
    DefaultModelGroupUnavailable(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("account store error: {0}")]
    Account(#[from] an0_storage::AccountError),
}

pub struct MobileWsOptions {
    pub host: String,
    pub config_override: Option<MobileWsConfig>,
    pub mobile_ws_config_file: Option<PathBuf>,
    pub draw_presets_override: Option<Vec<DrawPreset>>,
    pub enable_health_endpoints: bool,
    pub secret_writer: Option<ConsoleSecretWriter>,
    pub vector: Option<Arc<VectorMemoryEngine>>,
    pub event_bus: Option<Arc<SystemEventBus>>,
    pub tool_registry: Option<Arc<ToolRegistry>>,
    pub goal_manager: Option<Arc<GoalManager>>,
    pub checkpoint_store: Option<Arc<TurnCheckpointStore>>,
    pub lsp_manager: Option<Arc<LspManager>>,
    pub enable_agent_tools: bool,
}

impl Default for MobileWsOptions {
    fn default() -> Self {
        Self {
            host: BIND_HOST.to_string(),
            config_override: None,
            mobile_ws_config_file: None,
            draw_presets_override: None,
            enable_health_endpoints: false,
            secret_writer: None,
            vector: None,
            event_bus: None,
            tool_registry: None,
            goal_manager: None,
            checkpoint_store: None,
            lsp_manager: None,
            enable_agent_tools: true,
        }
    }
}

pub struct MobileWsServer {
    inner: Arc<ServerInner>,
    bound_addr: SocketAddr,
    ws_path: String,
    initial_access_key: ServerAccessKey,
    server_task: Mutex<Option<JoinHandle<()>>>,
    heartbeat_task: Mutex<Option<JoinHandle<()>>>,
    event_task: Mutex<Option<JoinHandle<()>>>,
}

impl MobileWsServer {
    pub async fn start(
        config_store: Arc<ConfigStore>,
        client: Arc<dyn LlmBackend>,
        account_store: Arc<AccountStore>,
        db: Arc<An0Db>,
        media_store: Arc<HistoryMediaStore>,
        opts: MobileWsOptions,
    ) -> Result<Self, MobileWsError> {
        if opts.host != BIND_HOST {
            return Err(MobileWsError::InvalidBindHost(opts.host));
        }

        let cfg = opts
            .config_override
            .clone()
            .unwrap_or_else(|| config_store.get().mobile_ws.clone());
        if !cfg.enabled {
            return Err(MobileWsError::Disabled);
        }

        let pool_view = client.model_pool_view();
        let available_model_groups: Vec<ModelGroup> = cfg
            .allowed_model_groups
            .iter()
            .copied()
            .filter(|g| pool_view.available_chat.contains(g))
            .collect();
        if !available_model_groups.contains(&cfg.model_group) {
            return Err(MobileWsError::DefaultModelGroupUnavailable(
                cfg.model_group.as_str().to_string(),
            ));
        }
        let available_draw_model_groups: Vec<ModelGroup> = cfg
            .allowed_model_groups
            .iter()
            .copied()
            .filter(|g| pool_view.available_draw.contains(g))
            .collect();
        let draw_only_available = cfg.draw_image_enabled && !available_draw_model_groups.is_empty();
        // In M1 (before M2 tool registry), draw_image tool is wired in M2; draw_only is live now.
        let draw_image_available = draw_only_available;
        let default_draw_model_group = if available_draw_model_groups.contains(&cfg.model_group) {
            Some(cfg.model_group)
        } else {
            available_draw_model_groups.first().copied()
        };

        let now_ms = Utc::now().timestamp_millis();
        let initial_key = account_store.ensure_server_access_key(now_ms).await?;

        let secret_writer = opts.secret_writer.unwrap_or_else(default_console_secret_writer);
        let config_file = opts
            .mobile_ws_config_file
            .unwrap_or_else(|| config_store.paths().config_file("mobile_ws.yaml"));
        let admin_ids: std::collections::HashSet<String> = cfg
            .admin_account_ids
            .iter()
            .map(|id| id.to_ascii_lowercase())
            .collect();

        let app_cfg = config_store.get();
        let browser_pool = Arc::new(LocalBrowserPool::new(LocalBrowserConfig {
            idle_close_ms: app_cfg.models.features.local_browser_idle_close_ms,
            ..Default::default()
        }));
        let web_fetcher = Arc::new(WebFetchClient::new(browser_pool));
        let web_search = Arc::new(WebSearchClient::new());
        let tool_registry = opts.tool_registry.unwrap_or_else(|| {
            let mut reg = build_core_tool_registry();
            register_subagent_explore_tool(
                &mut reg,
                app_cfg.models.features.agent_subagent_max_concurrency,
            );
            Arc::new(reg)
        });
        let job_registry = Arc::new(an0_tools::JobRegistry::new(
            an0_tools::DEFAULT_JOB_RING_BUFFER_BYTES,
            opts.event_bus.clone(),
        ));
        let checkpoint_store = opts.checkpoint_store.unwrap_or_else(|| {
            Arc::new(TurnCheckpointStore::from_data_dir(
                &config_store.paths().data_dir,
            ))
        });
        let lsp_manager = opts
            .lsp_manager
            .unwrap_or_else(|| Arc::new(LspManager::default()));
        let goal_manager = opts.goal_manager.unwrap_or_else(|| {
            Arc::new(GoalManager::new(Arc::clone(&db), opts.event_bus.clone()))
        });
        let skill_catalog = Arc::new(SkillCatalog::new(config_store.paths().skills_dir.clone()));
        let agent_engine = Arc::new(AgentEngine::new(
            Arc::clone(&tool_registry),
            Arc::clone(&skill_catalog),
        ));
        let native_agent_engine = Arc::new(an0_agent::NativeAgentEngine::new(
            Arc::clone(&tool_registry),
            skill_catalog,
        ));

        let inner = Arc::new(ServerInner {
            config_store,
            config_override: opts.config_override,
            client,
            account_store,
            db,
            event_bus: opts.event_bus.clone(),
            media_store,
            vector: opts.vector,
            web_fetcher,
            web_search,
            tool_registry,
            job_registry,
            checkpoint_store,
            lsp_manager,
            goal_manager,
            agent_engine,
            native_agent_engine,
            enable_agent_tools: opts.enable_agent_tools,
            last_resolved_paths: Arc::new(DashMap::new()),
            mobile_ws_config_file: config_file,
            enable_health_endpoints: opts.enable_health_endpoints,
            secret_writer: Arc::clone(&secret_writer),
            stopping: AtomicBool::new(false),
            started_at: AtomicI64::new(now_ms),
            access_key: Mutex::new(ServerAccessKey {
                token_hash: initial_key.token_hash.clone(),
                version: initial_key.version,
                updated_at: initial_key.updated_at,
                created_token: None,
            }),
            admin_account_ids: Mutex::new(admin_ids),
            registration_mode_override: Mutex::new(None),
            draw_presets_override: Mutex::new(opts.draw_presets_override),
            available_model_groups,
            available_draw_model_groups,
            default_draw_model_group,
            draw_image_available,
            draw_only_available,
            connections: DashMap::new(),
            active_owners: Mutex::new(std::collections::HashSet::new()),
            detached_tasks: Mutex::new(std::collections::HashMap::new()),
            active_model_tests: Mutex::new(std::collections::HashMap::new()),
            admin_challenges: Mutex::new(std::collections::HashMap::new()),
            recent_requests: Mutex::new(std::collections::HashMap::new()),
            last_seen_written_at: Mutex::new(std::collections::HashMap::new()),
            reserved_upload_bytes: Mutex::new((0, std::collections::HashMap::new())),
            reserved_workspace_upload_bytes: Mutex::new((0, std::collections::HashMap::new())),
            task_hub: crate::task_hub::TaskHub::new(),
            in_flight_count: AtomicUsize::new(0),
            pending_submissions: AtomicUsize::new(0),
            rate_limiter: RateLimiter::new(),
            auth_gate: AuthConcurrencyGate::new(cfg.max_auth_queue),
            security_counters: Mutex::new(std::collections::BTreeMap::new()),
            security_log_times: Mutex::new(std::collections::HashMap::new()),
            shutdown_token: CancellationToken::new(),
        });

        let bind_addr = format!("{BIND_HOST}:{}", cfg.port);
        let listener = TcpListener::bind(&bind_addr).await?;
        let bound_addr = listener.local_addr()?;

        if let Some(ref raw_token) = initial_key.created_token {
            (secret_writer)("移动端服务器接入码（首次生成，请保存；不要写入 APK）：", raw_token);
        }

        let app = Router::new()
            .fallback(handle_http_request)
            .with_state(Arc::clone(&inner));

        let shutdown_srv = inner.shutdown_token.clone();
        let server_handle = tokio::spawn(async move {
            let service = app.into_make_service_with_connect_info::<SocketAddr>();
            if let Err(err) = axum::serve(listener, service)
                .with_graceful_shutdown(async move { shutdown_srv.cancelled().await })
                .await
            {
                warn!(error = %err, "mobile WS HTTP server exited with error");
            }
        });

        let hb_inner = Arc::clone(&inner);
        let hb_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(MOBILE_HEARTBEAT_INTERVAL_MS));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = hb_inner.shutdown_token.cancelled() => break,
                    _ = interval.tick() => {
                        conn::run_heartbeat(&hb_inner).await;
                    }
                }
            }
        });

        let event_handle = opts.event_bus.map(|bus| {
            let mut rx = bus.subscribe();
            let ev_inner = Arc::clone(&inner);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = ev_inner.shutdown_token.cancelled() => break,
                        recv = rx.recv() => {
                            match recv {
                                Ok(broadcast_ev) => {
                                    let row = broadcast_ev.event;
                                    let frame = ServerFrame::SystemEvent {
                                        event: SystemEventItem {
                                            id: row.id,
                                            ts_ms: row.ts_ms,
                                            last_ts_ms: row.last_ts_ms,
                                            category: row.category,
                                            severity: row.severity,
                                            source: row.source,
                                            count: row.count,
                                            summary: row.summary,
                                            payload_json: row.payload_json,
                                            acked_at_ms: row.acked_at_ms,
                                            acked_by: row.acked_by,
                                        },
                                        unacked_alert_count: broadcast_ev.unacked_alert_count,
                                    };
                                    ev_inner.broadcast_to_admins(&frame);
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                    warn!(skipped, "admin system.event subscriber lagged");
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                }
            })
        });

        info!(
            addr = %bound_addr,
            path = %cfg.path,
            protocol = an0_protocol::MOBILE_WS_PROTOCOL,
            "mobile WebSocket server started"
        );

        Ok(Self {
            inner,
            bound_addr,
            ws_path: cfg.path,
            initial_access_key: initial_key,
            server_task: Mutex::new(Some(server_handle)),
            heartbeat_task: Mutex::new(Some(hb_handle)),
            event_task: Mutex::new(event_handle),
        })
    }

    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}{}", self.bound_addr, self.ws_path)
    }

    pub fn initial_access_key(&self) -> &ServerAccessKey {
        &self.initial_access_key
    }

    pub fn status(&self) -> MobileServerStatus {
        self.inner.status()
    }

    pub fn inner(&self) -> &Arc<ServerInner> {
        &self.inner
    }

    pub async fn rotate_access_key(
        &self,
        revoke_client_keys: bool,
        revoke_invites: bool,
    ) -> Result<ServerAccessKey, an0_storage::AccountError> {
        let now_ms = Utc::now().timestamp_millis();
        let next = self
            .inner
            .account_store
            .rotate_server_access_key(revoke_client_keys, revoke_invites, now_ms)
            .await?;
        self.inner.handle_access_key_rotated(
            ServerAccessKey {
                token_hash: next.token_hash.clone(),
                version: next.version,
                updated_at: next.updated_at,
                created_token: None,
            },
            revoke_client_keys,
            revoke_invites,
        );
        Ok(next)
    }

    pub async fn shutdown(&self) {
        if self.inner.stopping.swap(true, Ordering::AcqRel) {
            return;
        }
        self.inner.auth_gate.begin_shutdown();
        self.inner.shutdown_token.cancel();
        self.inner.abort_detached_tasks(None, None);
        self.inner.job_registry.shutdown_all().await;
        self.inner.lsp_manager.shutdown_all().await;

        {
            let tests = self.inner.active_model_tests.lock().unwrap_or_else(|e| e.into_inner());
            for t in tests.values() {
                t.cancel.cancel();
            }
        }
        let conns: Vec<_> = self.inner.connections.iter().map(|e| Arc::clone(e.value())).collect();
        for st in conns {
            let reqs: Vec<_> = st
                .active_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect();
            for task in reqs {
                task.cancel.cancel();
            }
            st.handle.terminate();
        }

        let hb = self.heartbeat_task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = hb {
            let _ = h.await;
        }
        let ev = self.event_task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = ev {
            let _ = h.await;
        }
        let srv = self.server_task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = srv {
            let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
        }
        self.inner.connections.clear();
    }
}
