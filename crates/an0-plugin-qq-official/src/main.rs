use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use an0_channel::{ChannelGatewayClient, ChannelPlugin};
use an0_config::{ConfigStore, RuntimePaths};
use an0_plugin_qq_official::QqOfficialPlugin;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> ExitCode {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let paths = RuntimePaths::resolve_from_env(cwd);
    let config_store = match ConfigStore::load(paths) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[an0-plugin-qq-official] failed to load config: {err}");
            return ExitCode::FAILURE;
        }
    };
    let cfg = config_store.get();
    let Some(inst) = cfg.channels.qq_official.iter().find(|n| n.enabled).cloned() else {
        eprintln!(
            "[an0-plugin-qq-official] no enabled qq_official instance found in config/channels.yaml"
        );
        return ExitCode::FAILURE;
    };

    let shutdown = CancellationToken::new();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let plugin = match QqOfficialPlugin::start_from_config(inst, ev_tx, shutdown.clone()).await {
        Ok(p) => Arc::new(p),
        Err(err) => {
            eprintln!("[an0-plugin-qq-official] failed to start official adapter: {err}");
            return ExitCode::FAILURE;
        }
    };

    let gw_cfg = &cfg.channels.gateway;
    let token = gw_cfg.effective_auth_token();
    let plugin_dyn: Arc<dyn ChannelPlugin> = plugin.clone();

    let stop_ctrl = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop_ctrl.cancel();
    });

    #[cfg(unix)]
    if !gw_cfg.unix_socket.trim().is_empty() {
        let sock = PathBuf::from(gw_cfg.unix_socket.trim());
        println!(
            "[an0-plugin-qq-official] connecting to AN0 gateway via UDS {}",
            sock.display()
        );
        if let Err(err) =
            ChannelGatewayClient::run_uds_bridge(&sock, plugin_dyn, ev_rx, shutdown.clone()).await
        {
            eprintln!("[an0-plugin-qq-official] UDS gateway bridge exited: {err}");
        }
        plugin.shutdown().await;
        return ExitCode::SUCCESS;
    }

    let ws_url = format!("ws://{}{}", gw_cfg.ws_bind.trim(), gw_cfg.ws_path.trim());
    println!("[an0-plugin-qq-official] connecting to AN0 gateway via WS {ws_url}");
    if let Err(err) =
        ChannelGatewayClient::run_ws_bridge(&ws_url, &token, plugin_dyn, ev_rx, shutdown.clone())
            .await
    {
        eprintln!("[an0-plugin-qq-official] WS gateway bridge exited: {err}");
    }
    plugin.shutdown().await;
    ExitCode::SUCCESS
}
