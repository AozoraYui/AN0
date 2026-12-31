use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use an0_channel::{ChannelGatewayClient, ChannelPlugin};
use an0_config::{ConfigStore, RuntimePaths};
use an0_plugin_napcat::{NapCatPlugin, QqFaceMap};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> ExitCode {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let paths = RuntimePaths::resolve_from_env(cwd);
    let config_store = match ConfigStore::load(paths.clone()) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[an0-plugin-napcat] failed to load config: {err}");
            return ExitCode::FAILURE;
        }
    };
    let cfg = config_store.get();
    let Some(inst) = cfg.channels.napcat.iter().find(|n| n.enabled).cloned() else {
        eprintln!("[an0-plugin-napcat] no enabled napcat instance found in config/channels.yaml");
        return ExitCode::FAILURE;
    };

    let faces = Arc::new(QqFaceMap::load_from_file(
        &paths.data_dir.join("qq_face_map.json"),
    ));
    let shutdown = CancellationToken::new();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();

    let plugin = match NapCatPlugin::start_from_config(inst, faces, ev_tx, shutdown.clone()).await {
        Ok(p) => Arc::new(p),
        Err(err) => {
            eprintln!("[an0-plugin-napcat] failed to start OneBot transport: {err}");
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
            "[an0-plugin-napcat] connecting to AN0 gateway via UDS {}",
            sock.display()
        );
        if let Err(err) =
            ChannelGatewayClient::run_uds_bridge(&sock, plugin_dyn, ev_rx, shutdown.clone()).await
        {
            eprintln!("[an0-plugin-napcat] UDS gateway bridge exited: {err}");
        }
        plugin.shutdown().await;
        return ExitCode::SUCCESS;
    }

    let ws_url = format!("ws://{}{}", gw_cfg.ws_bind.trim(), gw_cfg.ws_path.trim());
    println!("[an0-plugin-napcat] connecting to AN0 gateway via WS {ws_url}");
    if let Err(err) =
        ChannelGatewayClient::run_ws_bridge(&ws_url, &token, plugin_dyn, ev_rx, shutdown.clone())
            .await
    {
        eprintln!("[an0-plugin-napcat] WS gateway bridge exited: {err}");
    }
    plugin.shutdown().await;
    ExitCode::SUCCESS
}
