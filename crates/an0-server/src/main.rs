//! AN0 standalone Rust backend entrypoint.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use an0_agent::{
    EventTriageWorker, GoalManager, ScheduleExecutionDeps, ScheduleService, SummaryScheduler,
    TriageDeps, build_schedule_fire_callback, default_schedule_job_registry,
    register_subagent_explore_tool,
};
use an0_channel::{
    ChannelPluginGateway, ChannelRouter, ChannelRouterDeps, MobileControlBridge, PluginSupervisor,
    PluginSupervisorOptions, discover_plugins,
};
use an0_config::{ConfigStore, RuntimePaths};
use an0_llm::{AiClient, ErrorScope, LlmBackend, LlmTelemetryEvent};
use an0_mobile_ws::state::{ServerInner, default_console_secret_writer};
use an0_mobile_ws::{MobileWsOptions, MobileWsServer};
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_observability::{
    LogLevel, LogQuery, PluginFileLogger, PluginFileLoggerOptions, beijing_date_str,
    install_plugin_tracing, parse_log_date, parse_log_records, read_log_file,
};
use an0_storage::{
    AccountRecord, AccountStore, An0Db, EventCategory, EventSeverity, HistoryMediaStore,
    NewSystemEvent, StateStore, SystemEventBus, migrate_legacy_database,
};
use an0_tools::{
    HostResourceSnapshot, build_core_tool_registry, collect_host_resource_snapshot,
    load_mcp_config, register_mcp_servers_into_registry,
};
use an0_vector::{VectorMemoryEngine, VectorStore};
use chrono::Utc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct ServerMobileBridge {
    inner: Option<Arc<ServerInner>>,
}

impl MobileControlBridge for ServerMobileBridge {
    fn notify_account_bound(&self, account: &AccountRecord) {
        if let Some(ref srv) = self.inner {
            srv.notify_account_bound(account, None);
        }
    }

    fn invalidate_account_sessions(&self, account_id: &str) {
        if let Some(ref srv) = self.inner {
            srv.invalidate_sessions(Some(account_id), None, None, false);
        }
    }

    fn status_summary(&self) -> Option<String> {
        let srv = self.inner.as_ref()?;
        let st = srv.status();
        Some(format!(
            "移动端协议 v{}；接入码版本 {}；注册{}；管理员 {} 个。\n连接 {}（已登录 {}）；对话任务 {}，待完成模型调用 {}。",
            st.protocol,
            st.access_key_version,
            if st.registration_enabled { "开启" } else { "关闭" },
            st.admin_accounts,
            st.connections,
            st.authenticated,
            st.requests,
            st.pending_model_calls,
        ))
    }

    fn admin_account_ids(&self) -> Option<Vec<String>> {
        let srv = self.inner.as_ref()?;
        let mut ids: Vec<String> = srv
            .admin_account_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        ids.sort();
        Some(ids)
    }

    fn remove_admin_account(&self, account_id: &str) -> Result<bool, String> {
        let Some(ref srv) = self.inner else {
            return Err("移动端 WebSocket 服务未运行".into());
        };
        an0_mobile_ws::handlers::admin::remove_admin_account(srv, account_id)
    }

    fn write_console_secret(&self, label: &str, secret: &str) {
        if let Some(ref srv) = self.inner {
            (srv.secret_writer)(label, secret);
        } else {
            let writer = default_console_secret_writer();
            writer(label, secret);
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("log") {
        return run_log_cli(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("plugins") {
        return run_plugins_cli();
    }
    if matches!(args.first().map(String::as_str), Some("--help" | "-h" | "help")) {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(err) => {
            eprintln!("[AN0] failed to build tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    match rt.block_on(run_server()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("[AN0] server fatal error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    println!(
        "AN0 Standalone Rust Backend (`an0-server`)\n\n\
         USAGE:\n\
           an0-server                Start the standalone AN0 backend server\n\
           an0-server plugins        List channel plugins discovered under plugins/\n\
           an0-server log [OPTIONS]  Query and inspect AN0 daily/zstd logs\n\n\
         LOG OPTIONS:\n\
           --date YYYY-MM-DD         Inspect a specific Beijing date (default: today)\n\
           --source <source>         Filter by log source (e.g. mobile_client, system)\n\
           --ip <ip>                 Filter by peer IP\n\
           --req <id>                Filter by request ID substring\n\
           --level <lvl>             Minimum log level (trace|debug|info|warn|error)\n\
           --grep <text>             Case-insensitive message substring filter\n\
           --tail <n>                Show last N matching records (default: 100)\n\
           --list                    List available log files\n"
    );
}

fn resolve_paths() -> RuntimePaths {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    RuntimePaths::resolve_from_env(cwd)
}

async fn run_server() -> Result<(), Box<dyn std::error::Error>> {
    let paths = resolve_paths();
    let logger = Arc::new(PluginFileLogger::new(
        PluginFileLoggerOptions::new(paths.log_dir.clone()).with_console_mirror(true),
    )?);
    let _ = install_plugin_tracing(Arc::clone(&logger));
    let _ = logger.log(LogLevel::Info, "[AN0] 正在启动独立 Rust 后端...");

    let config_store = Arc::new(ConfigStore::load(paths.clone())?);
    let cfg = config_store.get();

    // Auto-migrate legacy ai_plugin.db if an0.db does not yet exist
    let main_db_path = paths.an0_db_file();
    if let Ok(outcome) = migrate_legacy_database(
        &main_db_path,
        &[paths.database_dir(), paths.data_dir.clone()],
    ) {
        let _ = logger.log(
            LogLevel::Info,
            &format!("[AN0] 数据库检查完成: {outcome:?}"),
        );
    }

    let db = Arc::new(An0Db::open(&main_db_path)?);
    let state_store = Arc::new(StateStore::new(Arc::clone(&db)));
    let account_store = Arc::new(AccountStore::open(paths.account_db_file())?);
    let media_store = Arc::new(HistoryMediaStore::new(
        paths.pictures_dir(),
        paths.ai_pictures_dir(),
    ));
    let event_bus = match SystemEventBus::open(paths.events_db_file()) {
        Ok(bus) => {
            bus.emit(
                NewSystemEvent::new(
                    EventCategory::System,
                    EventSeverity::Info,
                    "an0-server",
                    "AN0 独立 Rust 后端已启动",
                )
                .with_payload(serde_json::json!({
                    "root": paths.root_dir.to_string_lossy(),
                    "mobile_ws_enabled": cfg.mobile_ws.enabled,
                })),
            );
            Some(bus)
        }
        Err(err) => {
            let _ = logger.log(
                LogLevel::Warn,
                &format!("[AN0] events.db 打开失败，系统事件总线暂不可用: {err}"),
            );
            None
        }
    };

    let mut raw_ai_client = AiClient::new(Arc::clone(&config_store))?;
    if let Some(ref bus) = event_bus {
        let bus_llm = Arc::clone(bus);
        raw_ai_client = raw_ai_client.with_telemetry_callback(Arc::new(move |ev| match ev {
            LlmTelemetryEvent::CooldownTriggered {
                stage,
                provider_id,
                provider_name,
                model_id,
                scope,
                quota_exhausted,
                cooldown_secs,
                http_status,
                reason,
            } => {
                let kind = if quota_exhausted {
                    "配额/容量耗尽"
                } else if scope == ErrorScope::Provider {
                    "供应商熔断"
                } else {
                    "模型冷却"
                };
                let dedup = if scope == ErrorScope::Provider {
                    format!("llm:provider_cooldown:{provider_id}")
                } else {
                    format!("llm:model_cooldown:{provider_id}/{model_id}")
                };
                let summary = format!(
                    "{kind} [{stage}] | {provider_name}/{model_id} 冷却 {cooldown_secs}s: {reason}"
                );
                let _ = bus_llm.emit(
                    NewSystemEvent::new(
                        EventCategory::LlmFailover,
                        EventSeverity::Warn,
                        "an0-llm",
                        summary,
                    )
                    .with_dedup_key(dedup)
                    .with_payload(serde_json::json!({
                        "stage": stage,
                        "provider_id": provider_id,
                        "provider_name": provider_name,
                        "model_id": model_id,
                        "scope": format!("{scope:?}"),
                        "quota_exhausted": quota_exhausted,
                        "cooldown_secs": cooldown_secs,
                        "http_status": http_status,
                        "reason": reason,
                    })),
                );
            }
            LlmTelemetryEvent::PoolExhausted {
                stage,
                model_group,
                attempts,
                candidate_count,
                stopped_by_budget,
                summary,
            } => {
                let _ = bus_llm.emit(
                    NewSystemEvent::new(
                        EventCategory::LlmFailover,
                        EventSeverity::Error,
                        "an0-llm",
                        format!("模型池全部失败 [{stage}/{model_group}]: {summary}"),
                    )
                    .with_dedup_key(format!("llm:pool_exhausted:{stage}:{model_group}"))
                    .with_payload(serde_json::json!({
                        "stage": stage,
                        "model_group": model_group,
                        "attempts": attempts,
                        "candidate_count": candidate_count,
                        "stopped_by_budget": stopped_by_budget,
                    })),
                );
            }
        }));
    }
    let ai_client: Arc<dyn LlmBackend> = Arc::new(raw_ai_client);

    // Dual-mode pure-Rust vector memory engine (local_onnx | remote_api)
    let vector_engine = match VectorStore::open(paths.vectors_db_file()) {
        Ok(vstore) => {
            let eng = Arc::new(VectorMemoryEngine::new(
                Arc::clone(&config_store),
                Arc::clone(&db),
                Arc::new(vstore),
                None,
            ));
            if let Err(err) = eng.init_background().await {
                let _ = logger.log(
                    LogLevel::Warn,
                    &format!("[AN0] 向量记忆后台初始化提示: {err}"),
                );
                if let Some(ref bus) = event_bus {
                    bus.emit(
                        NewSystemEvent::new(
                            EventCategory::Vector,
                            EventSeverity::Warn,
                            "an0-vector",
                            format!("向量记忆后台初始化异常: {err}"),
                        )
                        .with_dedup_key("vector:init_background"),
                    );
                }
            }
            Some(eng)
        }
        Err(err) => {
            let _ = logger.log(
                LogLevel::Warn,
                &format!("[AN0] vectors.db 打开失败，向量记忆暂不可用: {err}"),
            );
            if let Some(ref bus) = event_bus {
                bus.emit(
                    NewSystemEvent::new(
                        EventCategory::Vector,
                        EventSeverity::Error,
                        "an0-vector",
                        format!("vectors.db 打开失败，向量记忆不可用: {err}"),
                    )
                    .with_dedup_key("vector:open_failed"),
                );
            }
            None
        }
    };

    // Start Beijing-time (Asia/Shanghai) daily 23:50 & monthly 1st 02:00 summary scheduler
    let scheduler = SummaryScheduler::start_with_events(
        Arc::clone(&db),
        Arc::clone(&ai_client),
        vector_engine.clone(),
        Arc::clone(&config_store),
        event_bus.clone(),
    );

    // Stage D.1: Safe startup recovery for any stale active Goal tasks -> paused(server_restarted)
    let goal_manager = Arc::new(GoalManager::new(Arc::clone(&db), event_bus.clone()));
    match goal_manager.recover_on_startup().await {
        Ok(paused) if !paused.is_empty() => {
            let _ = logger.log(
                LogLevel::Warn,
                &format!(
                    "[AN0] 启动恢复：已将 {} 个未完成 Goal 任务安全置为 paused(server_restarted)",
                    paused.len()
                ),
            );
        }
        Ok(_) => {}
        Err(err) => {
            let _ = logger.log(
                LogLevel::Warn,
                &format!("[AN0] Goal 启动恢复检查异常: {err}"),
            );
        }
    }

    // Stage D.2 + D.5: Register subagent_explore + optional external MCP servers (config/mcp.yaml)
    let mut mobile_tool_registry = build_core_tool_registry();
    register_subagent_explore_tool(
        &mut mobile_tool_registry,
        cfg.models.features.agent_subagent_max_concurrency,
    );
    if cfg.models.features.agent_mcp_enabled {
        let mcp_path = paths.config_file("mcp.yaml");
        match load_mcp_config(&mcp_path) {
            Ok(mcp_cfg) => {
                let probe_cancel = CancellationToken::new();
                let (count, errs) = register_mcp_servers_into_registry(
                    &mcp_cfg,
                    &mut mobile_tool_registry,
                    &probe_cancel,
                )
                .await;
                if count > 0 {
                    let _ = logger.log(
                        LogLevel::Info,
                        &format!("[AN0] MCP 外部工具已加载: {count} 个工具"),
                    );
                }
                for err in errs {
                    let _ = logger.log(LogLevel::Warn, &format!("[AN0] {err}"));
                    if let Some(ref bus) = event_bus {
                        let _ = bus.emit(
                            NewSystemEvent::new(
                                EventCategory::System,
                                EventSeverity::Warn,
                                "an0-mcp",
                                err,
                            )
                            .with_dedup_key("mcp:discover_failed"),
                        );
                    }
                }
            }
            Err(err) => {
                let _ = logger.log(
                    LogLevel::Warn,
                    &format!("[AN0] 加载 config/mcp.yaml 失败: {err}"),
                );
            }
        }
    }
    let mobile_tool_registry = Arc::new(mobile_tool_registry);

    let shared_checkpoint_store = Arc::new(an0_tools::TurnCheckpointStore::from_data_dir(
        &paths.data_dir,
    ));
    let shared_lsp_manager = Arc::new(an0_tools::LspManager::default());

    let mobile_server = if cfg.mobile_ws.enabled {
        let srv = MobileWsServer::start(
            Arc::clone(&config_store),
            Arc::clone(&ai_client),
            Arc::clone(&account_store),
            Arc::clone(&db),
            Arc::clone(&media_store),
            MobileWsOptions {
                enable_health_endpoints: true,
                vector: vector_engine.clone(),
                event_bus: event_bus.clone(),
                tool_registry: Some(Arc::clone(&mobile_tool_registry)),
                goal_manager: Some(Arc::clone(&goal_manager)),
                checkpoint_store: Some(Arc::clone(&shared_checkpoint_store)),
                lsp_manager: Some(Arc::clone(&shared_lsp_manager)),
                ..Default::default()
            },
        )
        .await?;
        let msg = format!(
            "[AN0] 移动端服务已就绪: {} (健康检查 /healthz, /readyz)",
            srv.ws_url()
        );
        let _ = logger.log(LogLevel::Info, &msg);
        Some(srv)
    } else {
        let msg = "[AN0] mobile_ws.yaml 中 enabled=false，移动端服务未启动（等待退出信号）";
        let _ = logger.log(LogLevel::Warn, msg);
        None
    };

    // Plug-and-play ChannelPlugin Gateway & external plugins under `<AN0_ROOT>/plugins/` (isolated from Mobile WS)
    let channel_shutdown = CancellationToken::new();
    let browser_pool = Arc::new(LocalBrowserPool::new(LocalBrowserConfig {
        idle_close_ms: cfg.models.features.local_browser_idle_close_ms,
        ..Default::default()
    }));
    let shared_web_fetcher = Arc::new(WebFetchClient::new(browser_pool));
    let shared_web_search = Arc::new(WebSearchClient::new());
    let mobile_bridge: Arc<dyn MobileControlBridge> = Arc::new(ServerMobileBridge {
        inner: mobile_server.as_ref().map(|s| Arc::clone(s.inner())),
    });
    // Share discovered MCP tools with ChannelRouter as well (strict channel policy still guards access).
    let mut channel_tool_registry = build_core_tool_registry();
    for mcp_name in mobile_tool_registry
        .tool_names()
        .into_iter()
        .filter(|n| n.starts_with("mcp__"))
    {
        if let Some(tool) = mobile_tool_registry.get(&mcp_name) {
            channel_tool_registry.register(Arc::clone(tool));
        }
    }
    let channel_router = Arc::new(ChannelRouter::new(ChannelRouterDeps {
        config_store: Arc::clone(&config_store),
        db: Arc::clone(&db),
        state: Arc::clone(&state_store),
        account_store: Arc::clone(&account_store),
        media_store: Arc::clone(&media_store),
        llm: Arc::clone(&ai_client),
        vector: vector_engine.clone(),
        event_bus: event_bus.clone(),
        web_fetcher: Arc::clone(&shared_web_fetcher),
        web_search: Arc::clone(&shared_web_search),
        tool_registry: channel_tool_registry,
        mobile_bridge: Some(mobile_bridge),
        shutdown_token: channel_shutdown.clone(),
    }));

    // Discover external plugins under `<AN0_ROOT>/plugins/` (each controlled by its own config.yaml `enabled` switch).
    let discovered_plugins = if cfg.channels.plugins.auto_start_enabled {
        discover_plugins(&paths.root_dir, &paths.plugins_dir)
    } else {
        Vec::new()
    };
    let enabled_plugin_count = discovered_plugins.iter().filter(|p| p.enabled).count();
    let should_start_gateway = cfg.channels.gateway.enabled || enabled_plugin_count > 0;

    let mut effective_gw_cfg = cfg.channels.gateway.clone();
    if should_start_gateway && effective_gw_cfg.effective_auth_token().is_empty() {
        // Auto-generate an ephemeral Bearer token for supervised local plugins so loopback WS is never unauthenticated.
        effective_gw_cfg.auth_token = format!("an0p-{}", Uuid::new_v4().simple());
    }
    let effective_gw_token = effective_gw_cfg.effective_auth_token();

    let channel_gateway = if should_start_gateway {
        match ChannelPluginGateway::start(&effective_gw_cfg, Arc::clone(&channel_router)).await {
            Ok(gw) => {
                let msg = format!(
                    "[AN0] 渠道插件网关已启动: ws={:?}, uds={:?} (discovered_plugins={}, enabled={})",
                    gw.ws_addr(),
                    gw.uds_path(),
                    discovered_plugins.len(),
                    enabled_plugin_count,
                );
                let _ = logger.log(LogLevel::Info, &msg);
                Some(gw)
            }
            Err(err) => {
                let _ = logger.log(
                    LogLevel::Error,
                    &format!("[AN0] 渠道插件网关启动失败（不影响移动端服务）: {err}"),
                );
                if let Some(ref bus) = event_bus {
                    bus.emit(
                        NewSystemEvent::new(
                            EventCategory::Channel,
                            EventSeverity::Error,
                            "channel-gateway",
                            format!("渠道插件网关启动失败: {err}"),
                        )
                        .with_dedup_key("channel:gateway_start_failed"),
                    );
                }
                None
            }
        }
    } else {
        None
    };

    let plugin_supervisor = if enabled_plugin_count > 0 && channel_gateway.is_some() {
        let gw_ws_url = channel_gateway.as_ref().and_then(|gw| {
            let addr = gw.ws_addr()?;
            let ws_path = if effective_gw_cfg.ws_path.starts_with('/') {
                effective_gw_cfg.ws_path.clone()
            } else {
                format!("/{}", effective_gw_cfg.ws_path)
            };
            Some(format!("ws://{addr}{ws_path}"))
        });
        let gw_uds = channel_gateway
            .as_ref()
            .and_then(|gw| gw.uds_path().map(PathBuf::from));
        let sup = PluginSupervisor::start(
            discovered_plugins,
            PluginSupervisorOptions {
                paths: paths.clone(),
                gateway_ws_url: gw_ws_url,
                gateway_uds: gw_uds,
                auth_token: effective_gw_token,
                event_bus: event_bus.clone(),
            },
            channel_shutdown.clone(),
        );
        if !sup.launched_ids().is_empty() {
            let _ = logger.log(
                LogLevel::Info,
                &format!(
                    "[AN0] 已托管外部渠道插件: {}",
                    sup.launched_ids().join(", ")
                ),
            );
        }
        Some(sup)
    } else {
        None
    };

    // Stage D.1 / Phase V3-1: Event-driven read-only tool-backed auto-triage worker
    // (checks `agent_auto_triage_enabled` live on each alert).
    let _triage_worker = event_bus.as_ref().map(|bus| {
        EventTriageWorker::start_with_deps(
            TriageDeps {
                config_store: Arc::clone(&config_store),
                paths: paths.clone(),
                db: Arc::clone(&db),
                llm: Arc::clone(&ai_client),
                event_bus: Arc::clone(bus),
                vector: vector_engine.clone(),
                tools: Arc::clone(&mobile_tool_registry),
                web_fetcher: Arc::clone(&shared_web_fetcher),
                web_search: Arc::clone(&shared_web_search),
            },
            channel_shutdown.child_token(),
        )
    });

    // Stage D.3 / Phase V3-1: Generic host schedule service with real NativeAgentEngine executor
    // (checks `agent_schedule_enabled` live on each tick).
    let schedule_job_registry = mobile_server
        .as_ref()
        .map(|s| Arc::clone(&s.inner().job_registry))
        .unwrap_or_else(|| default_schedule_job_registry(event_bus.clone()));
    let schedule_fire_cb = build_schedule_fire_callback(
        ScheduleExecutionDeps {
            config_store: Arc::clone(&config_store),
            paths: paths.clone(),
            db: Arc::clone(&db),
            llm: Arc::clone(&ai_client),
            vector: vector_engine.clone(),
            event_bus: event_bus.clone(),
            tools: Arc::clone(&mobile_tool_registry),
            web_fetcher: Arc::clone(&shared_web_fetcher),
            web_search: Arc::clone(&shared_web_search),
            job_registry: schedule_job_registry,
        },
        channel_shutdown.child_token(),
    );
    let schedule_svc = Arc::new(ScheduleService::new(Arc::clone(&db), event_bus.clone()));
    let schedule_task = Some(schedule_svc.spawn_loop_with_config(
        Some(Arc::clone(&config_store)),
        Some(schedule_fire_cb),
        channel_shutdown.child_token(),
    ));

    // Low-frequency host resource watermark monitor (every 5 minutes)
    let host_monitor_task = event_bus.as_ref().map(|bus| {
        let bus_c = Arc::clone(bus);
        let stop = channel_shutdown.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = interval.tick() => {
                        let snapshot = tokio::task::spawn_blocking(collect_host_resource_snapshot).await;
                        if let Ok(snap) = snapshot {
                            check_host_watermarks(&bus_c, &snap);
                        }
                    }
                }
            }
        })
    });

    wait_for_shutdown_signal().await;
    let _ = logger.log(LogLevel::Info, "[AN0] 收到停止信号，正在优雅关闭...");
    if let Some(ref bus) = event_bus {
        bus.emit(NewSystemEvent::new(
            EventCategory::System,
            EventSeverity::Info,
            "an0-server",
            "收到停止信号，AN0 服务端正在优雅关闭",
        ));
    }
    channel_shutdown.cancel();
    if let Some(h) = schedule_task {
        let _ = h.await;
    }
    if let Some(h) = host_monitor_task {
        let _ = h.await;
    }
    if let Some(sup) = plugin_supervisor {
        sup.shutdown().await;
    }
    channel_router.shutdown().await;
    shared_lsp_manager.shutdown_all().await;
    if let Some(gw) = channel_gateway {
        gw.shutdown().await;
    }
    scheduler.stop().await;
    if let Some(srv) = mobile_server {
        srv.shutdown().await;
    }
    let _ = logger.log(LogLevel::Info, "[AN0] 服务已安全退出");
    Ok(())
}

fn check_host_watermarks(bus: &SystemEventBus, snap: &HostResourceSnapshot) {
    if let Some(mem_pct) = snap.memory_used_percent
        && mem_pct >= 92.0
    {
        let sev = if mem_pct >= 97.0 { EventSeverity::Critical } else { EventSeverity::Warn };
        bus.emit(
            NewSystemEvent::new(
                EventCategory::System,
                sev,
                "host-monitor",
                format!("主机内存占用偏高: {mem_pct:.1}%"),
            )
            .with_dedup_key("host:memory_high")
            .with_payload(serde_json::json!({ "memory_used_percent": mem_pct })),
        );
    }

    if let Some(used_pct) = snap.root_disk_used_percent
        && used_pct >= 90.0
    {
        let sev = if used_pct >= 95.0 { EventSeverity::Critical } else { EventSeverity::Warn };
        bus.emit(
            NewSystemEvent::new(
                EventCategory::System,
                sev,
                "host-monitor",
                format!("主机根分区 / 磁盘占用告警: {used_pct:.1}%"),
            )
            .with_dedup_key("host:disk_root_high")
            .with_payload(serde_json::json!({
                "mount": "/",
                "used_percent": used_pct,
                "available_gb": (snap.root_disk_available_bytes as f64 / 1024.0 / 1024.0 / 1024.0),
            })),
        );
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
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
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn run_plugins_cli() -> ExitCode {
    let paths = resolve_paths();
    let plugins = discover_plugins(&paths.root_dir, &paths.plugins_dir);
    if plugins.is_empty() {
        println!("未在 {} 中发现渠道插件。", paths.plugins_dir.display());
        return ExitCode::SUCCESS;
    }
    println!("AN0 插件目录: {}\n", paths.plugins_dir.display());
    for p in plugins {
        let state = if p.enabled { "ENABLED " } else { "DISABLED" };
        let bin = p
            .resolved_command
            .as_ref()
            .map(|b| b.display().to_string())
            .unwrap_or_else(|| format!("未找到({})", p.manifest.entry.command));
        println!(
            "[{state}] {:<16} v{:<8}  config={}  entry={}",
            p.manifest.id,
            if p.manifest.version.is_empty() { "0.1.0" } else { &p.manifest.version },
            p.config_path.display(),
            bin
        );
    }
    ExitCode::SUCCESS
}

fn run_log_cli(args: &[String]) -> ExitCode {
    let paths = resolve_paths();
    let log_dir = paths.log_dir;
    let mut date = beijing_date_str(Utc::now());
    let mut query = LogQuery::default();
    let mut tail: usize = 100;
    let mut list_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--list" => list_only = true,
            "--date" if i + 1 < args.len() => {
                date = args[i + 1].clone();
                i += 1;
            }
            "--source" if i + 1 < args.len() => {
                query.source = Some(args[i + 1].clone());
                i += 1;
            }
            "--ip" if i + 1 < args.len() => {
                query.ip = Some(args[i + 1].clone());
                i += 1;
            }
            "--req" if i + 1 < args.len() => {
                query.request_id = Some(args[i + 1].clone());
                i += 1;
            }
            "--level" if i + 1 < args.len() => {
                query.min_level = LogLevel::parse(&args[i + 1]);
                i += 1;
            }
            "--grep" if i + 1 < args.len() => {
                query.grep = Some(args[i + 1].clone());
                i += 1;
            }
            "--tail" if i + 1 < args.len() => {
                if let Ok(n) = args[i + 1].parse::<usize>() {
                    tail = n;
                }
                i += 1;
            }
            "--help" | "-h" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
        i += 1;
    }

    if !log_dir.exists() {
        eprintln!("日志目录不存在: {}", log_dir.display());
        return ExitCode::SUCCESS;
    }

    if list_only {
        let mut files: Vec<String> = fs::read_dir(&log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| parse_log_date(name).is_some())
            .collect();
        files.sort();
        for f in files {
            println!("{f}");
        }
        return ExitCode::SUCCESS;
    }

    let candidates: Vec<PathBuf> = [
        format!("an0.{date}.log"),
        format!("an0.{date}.log.zst"),
        format!("ai-plugin.{date}.log"),
        format!("ai-plugin.{date}.log.zst"),
    ]
    .into_iter()
    .map(|name| log_dir.join(name))
    .filter(|p| p.exists())
    .collect();

    if candidates.is_empty() {
        eprintln!("未找到日期 {date} 的日志文件（目录: {}）", log_dir.display());
        return ExitCode::SUCCESS;
    }

    let mut matched = Vec::new();
    for path in candidates {
        match read_log_file(&path) {
            Ok(content) => {
                for rec in parse_log_records(&content) {
                    if query.matches(&rec) {
                        matched.push(rec);
                    }
                }
            }
            Err(err) => {
                eprintln!("读取日志失败 {}: {err}", path.display());
            }
        }
    }

    let start = matched.len().saturating_sub(tail);
    for rec in &matched[start..] {
        let ctx = match (&rec.source, &rec.ip, &rec.request_id) {
            (Some(s), Some(ip), Some(r)) => format!(" [{s} {ip} {r}]"),
            (Some(s), Some(ip), None) => format!(" [{s} {ip}]"),
            (Some(s), None, Some(r)) => format!(" [{s} {r}]"),
            (Some(s), None, None) => format!(" [{s}]"),
            _ => String::new(),
        };
        println!("[{}][{}]{ctx} {}", rec.time, rec.level, rec.message);
    }

    ExitCode::SUCCESS
}
