use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use an0_agent::SummaryScheduler;
use an0_config::{ConfigStore, RuntimePaths};
use an0_llm::{AiClient, LlmBackend};
use an0_mobile_ws::{MobileWsOptions, MobileWsServer};
use an0_observability::{
    LogLevel, LogQuery, PluginFileLogger, PluginFileLoggerOptions, beijing_date_str,
    install_plugin_tracing, parse_log_date, parse_log_records, read_log_file,
};
use an0_storage::{AccountStore, An0Db, HistoryMediaStore, StateStore, migrate_legacy_database};
use an0_vector::{VectorMemoryEngine, VectorStore};
use chrono::Utc;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("log") {
        return run_log_cli(&args[1..]);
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
    let logger = Arc::new(PluginFileLogger::new(PluginFileLoggerOptions::new(
        paths.log_dir.clone(),
    ))?);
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
    let _state_store = StateStore::new(Arc::clone(&db));
    let account_store = Arc::new(AccountStore::open(paths.account_db_file())?);
    let media_store = Arc::new(HistoryMediaStore::new(
        paths.pictures_dir(),
        paths.ai_pictures_dir(),
    ));
    let ai_client: Arc<dyn LlmBackend> = Arc::new(AiClient::new(Arc::clone(&config_store))?);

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
            }
            Some(eng)
        }
        Err(err) => {
            let _ = logger.log(
                LogLevel::Warn,
                &format!("[AN0] vectors.db 打开失败，向量记忆暂不可用: {err}"),
            );
            None
        }
    };

    // Start Beijing-time (Asia/Shanghai) daily 23:50 & monthly 1st 02:00 summary scheduler
    let scheduler = SummaryScheduler::start(
        Arc::clone(&db),
        Arc::clone(&ai_client),
        vector_engine.clone(),
        Arc::clone(&config_store),
    );

    let mobile_server = if cfg.mobile_ws.enabled {
        let srv = MobileWsServer::start(
            Arc::clone(&config_store),
            ai_client,
            Arc::clone(&account_store),
            Arc::clone(&db),
            Arc::clone(&media_store),
            MobileWsOptions {
                enable_health_endpoints: true,
                vector: vector_engine,
                ..Default::default()
            },
        )
        .await?;
        let msg = format!(
            "[AN0] 移动端服务已就绪: {} (健康检查 /healthz, /readyz)",
            srv.ws_url()
        );
        println!("{msg}");
        let _ = logger.log(LogLevel::Info, &msg);
        Some(srv)
    } else {
        let msg = "[AN0] mobile_ws.yaml 中 enabled=false，移动端服务未启动（等待退出信号）";
        println!("{msg}");
        let _ = logger.log(LogLevel::Warn, msg);
        None
    };

    wait_for_shutdown_signal().await;
    let _ = logger.log(LogLevel::Info, "[AN0] 收到停止信号，正在优雅关闭...");
    scheduler.stop().await;
    if let Some(srv) = mobile_server {
        srv.shutdown().await;
    }
    let _ = logger.log(LogLevel::Info, "[AN0] 服务已安全退出");
    Ok(())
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
