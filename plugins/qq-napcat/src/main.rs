use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use an0_channel::{ChannelGatewayClient, ChannelPlugin, load_plugin_skills};
use an0_config::{ConfigStore, RuntimePaths};
use an0_plugin_napcat::{NapCatPlugin, NapCatPluginFileConfig, QqFaceMap};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn resolve_plugin_dir(paths: &RuntimePaths) -> PathBuf {
    if let Ok(dir) = env::var("AN0_PLUGIN_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir.trim());
    }
    paths.plugins_dir.join("qq-napcat")
}

fn resolve_gateway_endpoints(paths: &RuntimePaths) -> (Option<PathBuf>, String, String) {
    let env_uds = env::var("AN0_GATEWAY_UNIX_SOCKET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let env_ws = env::var("AN0_GATEWAY_WS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_tok = env::var("AN0_CHANNEL_PLUGIN_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if env_uds.is_some() || env_ws.is_some() {
        return (
            env_uds,
            env_ws.unwrap_or_else(|| "ws://127.0.0.1:8702/an0/channel-plugin".to_string()),
            env_tok.unwrap_or_default(),
        );
    }

    if let Ok(store) = ConfigStore::load(paths.clone()) {
        let gw = &store.get().channels.gateway;
        let uds = if gw.unix_socket.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(gw.unix_socket.trim()))
        };
        let ws_path = if gw.ws_path.starts_with('/') {
            gw.ws_path.clone()
        } else {
            format!("/{}", gw.ws_path)
        };
        let ws_url = format!("ws://{}{}", gw.ws_bind.trim(), ws_path);
        return (uds, ws_url, gw.effective_auth_token());
    }

    (
        None,
        "ws://127.0.0.1:8702/an0/channel-plugin".to_string(),
        env_tok.unwrap_or_default(),
    )
}

#[tokio::main]
async fn main() -> ExitCode {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let paths = RuntimePaths::resolve_from_env(cwd);
    let plugin_dir = resolve_plugin_dir(&paths);
    let config_path = env::var("AN0_PLUGIN_CONFIG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| plugin_dir.join("config.yaml"));

    let plugin_cfg = match NapCatPluginFileConfig::load_from_path(&config_path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!(
                "[an0-plugin-napcat] failed to load {}: {err}",
                config_path.display()
            );
            return ExitCode::FAILURE;
        }
    };
    if !plugin_cfg.enabled {
        println!(
            "[an0-plugin-napcat] disabled in {} (set `enabled: true` to activate)",
            config_path.display()
        );
        return ExitCode::SUCCESS;
    }

    let enabled_instances: Vec<_> = plugin_cfg
        .instances
        .into_iter()
        .filter(|i| i.enabled)
        .collect();
    if enabled_instances.is_empty() {
        eprintln!(
            "[an0-plugin-napcat] enabled=true but no enabled instance found in {}",
            config_path.display()
        );
        return ExitCode::FAILURE;
    }

    let face_candidates = [
        plugin_dir.join("data").join("qq_face_map.json"),
        paths.data_dir.join("qq_face_map.json"),
    ];
    let face_path = face_candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .unwrap_or_else(|| face_candidates[0].clone());
    let faces = Arc::new(QqFaceMap::load_from_file(&face_path));
    let skills = load_plugin_skills(&plugin_dir.join("skills"));
    let (uds_opt, ws_url, token) = resolve_gateway_endpoints(&paths);

    let shutdown = CancellationToken::new();
    let stop_ctrl = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop_ctrl.cancel();
    });

    let mut handles = Vec::new();
    for inst in enabled_instances {
        let faces_c = Arc::clone(&faces);
        let skills_c = skills.clone();
        let uds_c = uds_opt.clone();
        let ws_c = ws_url.clone();
        let tok_c = token.clone();
        let stop = shutdown.clone();

        handles.push(tokio::spawn(async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                if stop.is_cancelled() {
                    break;
                }
                let (ev_tx, ev_rx) = mpsc::unbounded_channel();
                let inst_stop = stop.child_token();
                let plugin = match NapCatPlugin::start_from_config(
                    inst.clone(),
                    Arc::clone(&faces_c),
                    skills_c.clone(),
                    ev_tx,
                    inst_stop.clone(),
                )
                .await
                {
                    Ok(p) => Arc::new(p),
                    Err(err) => {
                        eprintln!(
                            "[an0-plugin-napcat] instance `{}` failed to start OneBot transport: {err}",
                            inst.plugin_id
                        );
                        tokio::select! {
                            _ = stop.cancelled() => break,
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                        continue;
                    }
                };
                let host_slot = plugin.host_rpc_slot();
                let plugin_dyn: Arc<dyn ChannelPlugin> = plugin.clone();

                #[cfg(unix)]
                let res = if let Some(ref sock) = uds_c {
                    println!(
                        "[an0-plugin-napcat] `{}` connecting to AN0 gateway via UDS {}",
                        inst.plugin_id,
                        sock.display()
                    );
                    ChannelGatewayClient::run_uds_bridge_with_host(
                        sock,
                        plugin_dyn,
                        ev_rx,
                        Some(host_slot),
                        stop.clone(),
                    )
                    .await
                } else {
                    println!(
                        "[an0-plugin-napcat] `{}` connecting to AN0 gateway via WS {ws_c}",
                        inst.plugin_id
                    );
                    ChannelGatewayClient::run_ws_bridge_with_host(
                        &ws_c,
                        &tok_c,
                        plugin_dyn,
                        ev_rx,
                        Some(host_slot),
                        stop.clone(),
                    )
                    .await
                };

                #[cfg(not(unix))]
                let res = {
                    let _ = &uds_c;
                    println!(
                        "[an0-plugin-napcat] `{}` connecting to AN0 gateway via WS {ws_c}",
                        inst.plugin_id
                    );
                    ChannelGatewayClient::run_ws_bridge_with_host(
                        &ws_c,
                        &tok_c,
                        plugin_dyn,
                        ev_rx,
                        Some(host_slot),
                        stop.clone(),
                    )
                    .await
                };

                inst_stop.cancel();
                plugin.shutdown().await;
                if stop.is_cancelled() {
                    break;
                }
                if let Err(err) = res {
                    eprintln!(
                        "[an0-plugin-napcat] `{}` gateway connection ended: {err}; reconnecting in {}s",
                        inst.plugin_id,
                        backoff.as_secs()
                    );
                }
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }
    ExitCode::SUCCESS
}
