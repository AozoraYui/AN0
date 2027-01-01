use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use an0_config::ChannelGatewayConfig;
use an0_protocol::{
    ChannelEvent, ChannelRegistration, ForwardNode, OutboundMessage, PluginRpcError,
    PluginRpcNotification, PluginRpcRequest, PluginRpcResponse,
};
use async_trait::async_trait;
use axum::Router;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::pipeline::ChannelRouter;
use crate::plugin::{ChannelError, ChannelPlugin, ChannelSendResult};

const RPC_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

fn constant_time_token_eq(expected: &str, provided: &str) -> bool {
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

/// Proxy `ChannelPlugin` representing an out-of-process adapter connected via loopback WS or UDS JSON-RPC 2.0.
pub struct RemoteChannelPlugin {
    reg: ChannelRegistration,
    out_tx: mpsc::UnboundedSender<String>,
    pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, ChannelError>>>>,
    next_id: AtomicU64,
}

impl RemoteChannelPlugin {
    fn new(
        reg: ChannelRegistration,
        out_tx: mpsc::UnboundedSender<String>,
        pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, ChannelError>>>>,
    ) -> Self {
        Self {
            reg,
            out_tx,
            pending,
            next_id: AtomicU64::new(1),
        }
    }

    async fn rpc_call(&self, method: &str, params: Value) -> Result<Value, ChannelError> {
        let id = self.next_id.fetch_add(1, Ordering::AcqRel);
        let req = PluginRpcRequest {
            jsonrpc: "2.0".into(),
            id: json!(id),
            method: method.to_string(),
            params,
        };
        let payload = serde_json::to_string(&req)
            .map_err(|e| ChannelError::InvalidRequest(e.to_string()))?;
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);
        if self.out_tx.send(payload).is_err() {
            self.pending.remove(&id);
            return Err(ChannelError::Disconnected(self.reg.plugin_id.clone()));
        }
        match tokio::time::timeout(RPC_CALL_TIMEOUT, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(ChannelError::Disconnected(self.reg.plugin_id.clone())),
            Err(_) => {
                self.pending.remove(&id);
                Err(ChannelError::Transport(format!(
                    "RPC call `{method}` timed out after {}s",
                    RPC_CALL_TIMEOUT.as_secs()
                )))
            }
        }
    }
}

#[async_trait]
impl ChannelPlugin for RemoteChannelPlugin {
    fn registration(&self) -> ChannelRegistration {
        self.reg.clone()
    }

    async fn send_message(&self, msg: OutboundMessage) -> Result<ChannelSendResult, ChannelError> {
        let params =
            serde_json::to_value(&msg).map_err(|e| ChannelError::InvalidRequest(e.to_string()))?;
        let raw = self.rpc_call("channel.send_message", params).await?;
        Ok(ChannelSendResult::from_raw(raw))
    }

    async fn send_forward(
        &self,
        group_id: Option<&str>,
        user_id: Option<&str>,
        nodes: Vec<ForwardNode>,
    ) -> Result<ChannelSendResult, ChannelError> {
        let params = json!({
            "group_id": group_id,
            "user_id": user_id,
            "nodes": nodes,
        });
        let raw = self.rpc_call("channel.send_forward", params).await?;
        Ok(ChannelSendResult::from_raw(raw))
    }

    async fn set_emoji_reaction(
        &self,
        message_id: &str,
        emoji_id: &str,
    ) -> Result<(), ChannelError> {
        let _ = self
            .rpc_call(
                "channel.set_emoji_reaction",
                json!({ "message_id": message_id, "emoji_id": emoji_id }),
            )
            .await?;
        Ok(())
    }

    async fn call_action(&self, action: &str, params: Value) -> Result<Value, ChannelError> {
        self.rpc_call(
            "channel.call_action",
            json!({ "action": action, "params": params }),
        )
        .await
    }
}

struct GatewayState {
    router: Arc<ChannelRouter>,
    auth_token: String,
    shutdown: CancellationToken,
}

/// Core plug-and-play **Channel Plugin Gateway** (MaiBot / NoneBot2 / Yunzai style).
/// Listens on loopback WS (`127.0.0.1:8702/an0/channel-plugin`) and/or a `0o600` Unix Domain Socket.
pub struct ChannelPluginGateway {
    ws_addr: Option<SocketAddr>,
    uds_path: Option<PathBuf>,
    shutdown: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

impl ChannelPluginGateway {
    pub async fn start(
        cfg: &ChannelGatewayConfig,
        router: Arc<ChannelRouter>,
    ) -> Result<Self, ChannelError> {
        let auth_token = cfg.effective_auth_token();
        let shutdown = CancellationToken::new();
        let state = Arc::new(GatewayState {
            router,
            auth_token,
            shutdown: shutdown.clone(),
        });

        let mut tasks = Vec::new();
        let mut ws_addr = None;

        if !cfg.ws_bind.trim().is_empty() {
            let bind_str = cfg.ws_bind.trim();
            if !bind_str.starts_with("127.0.0.1:") && !bind_str.starts_with("[::1]:") {
                return Err(ChannelError::InvalidRequest(format!(
                    "channel gateway WS must bind to loopback only, refused: {bind_str}"
                )));
            }
            let listener = TcpListener::bind(bind_str)
                .await
                .map_err(|e| ChannelError::Transport(e.to_string()))?;
            let local = listener
                .local_addr()
                .map_err(|e| ChannelError::Transport(e.to_string()))?;
            ws_addr = Some(local);

            let ws_path = if cfg.ws_path.starts_with('/') {
                cfg.ws_path.clone()
            } else {
                format!("/{}", cfg.ws_path)
            };
            let app = Router::new()
                .route(&ws_path, get(handle_ws_upgrade))
                .with_state(Arc::clone(&state));
            let stop_ws = shutdown.clone();
            tasks.push(tokio::spawn(async move {
                if let Err(err) = axum::serve(listener, app)
                    .with_graceful_shutdown(async move { stop_ws.cancelled().await })
                    .await
                {
                    warn!(error = %err, "channel gateway WS server exited with error");
                }
            }));
            info!(addr = %local, path = %ws_path, "channel plugin WS gateway listening");
        }

        let mut uds_path = None;
        #[cfg(unix)]
        if !cfg.unix_socket.trim().is_empty() {
            use std::os::unix::fs::PermissionsExt;
            let sock = PathBuf::from(cfg.unix_socket.trim());
            if let Some(parent) = sock.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if sock.exists() {
                let _ = std::fs::remove_file(&sock);
            }
            let listener = UnixListener::bind(&sock)
                .map_err(|e| ChannelError::Transport(e.to_string()))?;
            let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
            uds_path = Some(sock.clone());

            let st = Arc::clone(&state);
            let stop_uds = shutdown.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop_uds.cancelled() => break,
                        res = listener.accept() => {
                            if let Ok((stream, _)) = res {
                                let st_c = Arc::clone(&st);
                                tokio::spawn(handle_uds_connection(st_c, stream));
                            }
                        }
                    }
                }
            }));
            info!(socket = %sock.display(), "channel plugin UDS gateway listening");
        }

        Ok(Self {
            ws_addr,
            uds_path,
            shutdown,
            tasks,
        })
    }

    pub fn ws_addr(&self) -> Option<SocketAddr> {
        self.ws_addr
    }

    pub fn uds_path(&self) -> Option<&Path> {
        self.uds_path.as_deref()
    }

    pub async fn shutdown(self) {
        self.shutdown.cancel();
        for t in self.tasks {
            let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
        }
        if let Some(ref sock) = self.uds_path {
            let _ = std::fs::remove_file(sock);
        }
    }
}

async fn handle_ws_upgrade(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    if !state.auth_token.is_empty() {
        let provided = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .map(str::trim)
            .unwrap_or("");
        if !constant_time_token_eq(&state.auth_token, provided) {
            state.router.emit_channel_event(
                an0_storage::NewSystemEvent::new(
                    an0_storage::EventCategory::Security,
                    an0_storage::EventSeverity::Warn,
                    "channel-gateway",
                    "渠道插件网关 Bearer 鉴权失败，已拒绝连接",
                )
                .with_dedup_key("channel:gateway:auth_failed"),
            );
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }
    ws.on_upgrade(move |socket| handle_ws_plugin_session(state, socket))
        .into_response()
}

async fn handle_ws_plugin_session(state: Arc<GatewayState>, ws: WebSocket) {
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, ChannelError>>>> =
        Arc::new(DashMap::new());

    let writer = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            if sink.send(AxumWsMsg::Text(line.into())).await.is_err() {
                break;
            }
        }
    });

    let mut registered_key: Option<(String, String)> = None;
    loop {
        let next = tokio::select! {
            _ = state.shutdown.cancelled() => None,
            m = stream.next() => m,
        };
        let Some(Ok(msg)) = next else {
            break;
        };
        let AxumWsMsg::Text(txt) = msg else {
            if matches!(msg, AxumWsMsg::Close(_)) {
                break;
            }
            continue;
        };
        process_gateway_inbound_json(
            &state,
            &txt,
            &out_tx,
            &pending,
            &mut registered_key,
        )
        .await;
    }

    if let Some((pid, bid)) = registered_key {
        state.router.unregister_plugin(&pid, &bid).await;
    }
    fail_all_pending(&pending);
    drop(out_tx);
    let _ = writer.await;
}

#[cfg(unix)]
async fn handle_uds_connection(state: Arc<GatewayState>, stream: UnixStream) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half).lines();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let pending: Arc<DashMap<u64, oneshot::Sender<Result<Value, ChannelError>>>> =
        Arc::new(DashMap::new());

    let writer = tokio::spawn(async move {
        while let Some(mut line) = out_rx.recv().await {
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            let _ = write_half.flush().await;
        }
    });

    let mut registered_key: Option<(String, String)> = None;
    loop {
        let next = tokio::select! {
            _ = state.shutdown.cancelled() => None,
            line = reader.next_line() => line.ok().flatten(),
        };
        let Some(line) = next else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        process_gateway_inbound_json(
            &state,
            trimmed,
            &out_tx,
            &pending,
            &mut registered_key,
        )
        .await;
    }

    if let Some((pid, bid)) = registered_key {
        state.router.unregister_plugin(&pid, &bid).await;
    }
    fail_all_pending(&pending);
    drop(out_tx);
    let _ = writer.await;
}

fn fail_all_pending(pending: &DashMap<u64, oneshot::Sender<Result<Value, ChannelError>>>) {
    let keys: Vec<u64> = pending.iter().map(|e| *e.key()).collect();
    for k in keys {
        if let Some((_, tx)) = pending.remove(&k) {
            let _ = tx.send(Err(ChannelError::Disconnected("plugin disconnected".into())));
        }
    }
}

async fn process_gateway_inbound_json(
    state: &Arc<GatewayState>,
    raw: &str,
    out_tx: &mpsc::UnboundedSender<String>,
    pending: &Arc<DashMap<u64, oneshot::Sender<Result<Value, ChannelError>>>>,
    registered_key: &mut Option<(String, String)>,
) {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return;
    };

    // 1. Response to a core -> plugin RPC request
    if val.get("method").is_none()
        && let Some(id_num) = val.get("id").and_then(Value::as_u64)
    {
        if let Some((_, tx)) = pending.remove(&id_num) {
            if let Some(err_obj) = val.get("error") {
                let msg = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("plugin RPC error")
                    .to_string();
                let _ = tx.send(Err(ChannelError::Other(msg)));
            } else {
                let res = val.get("result").cloned().unwrap_or(Value::Null);
                let _ = tx.send(Ok(res));
            }
        }
        return;
    }

    let method = val.get("method").and_then(Value::as_str).unwrap_or("");
    let params = val.get("params").cloned().unwrap_or(Value::Null);
    let id_opt = val.get("id").cloned();

    match method {
        "channel.register" => {
            match serde_json::from_value::<ChannelRegistration>(params) {
                Ok(reg) => {
                    if let Some((old_pid, old_bid)) = registered_key.take() {
                        state.router.unregister_plugin(&old_pid, &old_bid).await;
                    }
                    *registered_key = Some((reg.plugin_id.clone(), reg.bot_id.clone()));
                    let proxy = Arc::new(RemoteChannelPlugin::new(
                        reg.clone(),
                        out_tx.clone(),
                        Arc::clone(pending),
                    ));
                    state.router.register_plugin(proxy).await;
                    if let Some(id) = id_opt {
                        let resp = PluginRpcResponse {
                            jsonrpc: "2.0".into(),
                            id,
                            result: Some(json!({ "ok": true, "plugin_id": reg.plugin_id, "bot_id": reg.bot_id })),
                            error: None,
                        };
                        if let Ok(s) = serde_json::to_string(&resp) {
                            let _ = out_tx.send(s);
                        }
                    }
                }
                Err(err) => {
                    if let Some(id) = id_opt {
                        let resp = PluginRpcResponse {
                            jsonrpc: "2.0".into(),
                            id,
                            result: None,
                            error: Some(PluginRpcError {
                                code: -32602,
                                message: format!("invalid channel.register payload: {err}"),
                                data: None,
                            }),
                        };
                        if let Ok(s) = serde_json::to_string(&resp) {
                            let _ = out_tx.send(s);
                        }
                    }
                }
            }
        }
        "channel.heartbeat" => {
            debug!(?registered_key, "received channel plugin heartbeat");
            if let Some(id) = id_opt {
                let resp = PluginRpcResponse {
                    jsonrpc: "2.0".into(),
                    id,
                    result: Some(json!({ "ok": true })),
                    error: None,
                };
                if let Ok(s) = serde_json::to_string(&resp) {
                    let _ = out_tx.send(s);
                }
            }
        }
        "channel.event" => {
            if let Ok(ev) = serde_json::from_value::<ChannelEvent>(params) {
                let router = Arc::clone(&state.router);
                tokio::spawn(async move {
                    router.handle_event(ev).await;
                });
            }
        }
        _ => {}
    }
}

/// Reusable client for out-of-process plugins (`an0-plugin-napcat` / `an0-plugin-qq-official`)
/// to connect to `an0-server`'s WS or UDS Channel Plugin Gateway, register, stream `ChannelEvent`s,
/// and serve reverse RPC calls (`channel.send_message`, `channel.send_forward`, `channel.call_action`).
pub struct ChannelGatewayClient;

impl ChannelGatewayClient {
    pub async fn run_ws_bridge(
        ws_url: &str,
        auth_token: &str,
        plugin: Arc<dyn ChannelPlugin>,
        mut events_rx: mpsc::UnboundedReceiver<ChannelEvent>,
        cancel: CancellationToken,
    ) -> Result<(), ChannelError> {
        let mut req = ws_url
            .into_client_request()
            .map_err(|e| ChannelError::InvalidRequest(e.to_string()))?;
        if !auth_token.trim().is_empty() {
            let hdr = format!("Bearer {}", auth_token.trim())
                .parse()
                .map_err(|e: http::header::InvalidHeaderValue| {
                    ChannelError::InvalidRequest(e.to_string())
                })?;
            req.headers_mut().insert(http::header::AUTHORIZATION, hdr);
        }

        let (ws_stream, _) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        let (mut sink, mut stream) = ws_stream.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

        let reg_req = PluginRpcRequest {
            jsonrpc: "2.0".into(),
            id: json!(1),
            method: "channel.register".into(),
            params: serde_json::to_value(plugin.registration())
                .map_err(|e| ChannelError::InvalidRequest(e.to_string()))?,
        };
        let _ = out_tx.send(
            serde_json::to_string(&reg_req)
                .map_err(|e| ChannelError::InvalidRequest(e.to_string()))?,
        );

        let writer = tokio::spawn(async move {
            while let Some(txt) = out_rx.recv().await {
                if sink.send(TungMsg::Text(txt.into())).await.is_err() {
                    break;
                }
            }
        });

        let mut hb = tokio::time::interval(HEARTBEAT_INTERVAL);
        hb.tick().await;
        let mut hb_seq: u64 = 100;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = hb.tick() => {
                    hb_seq += 1;
                    let ping = PluginRpcRequest {
                        jsonrpc: "2.0".into(),
                        id: json!(hb_seq),
                        method: "channel.heartbeat".into(),
                        params: json!({}),
                    };
                    if let Ok(s) = serde_json::to_string(&ping) {
                        let _ = out_tx.send(s);
                    }
                }
                ev_opt = events_rx.recv() => {
                    let Some(ev) = ev_opt else { break; };
                    let notif = PluginRpcNotification {
                        jsonrpc: "2.0".into(),
                        method: "channel.event".into(),
                        params: serde_json::to_value(&ev).unwrap_or(Value::Null),
                    };
                    if let Ok(s) = serde_json::to_string(&notif) {
                        let _ = out_tx.send(s);
                    }
                }
                inbound = stream.next() => {
                    let Some(Ok(msg)) = inbound else { break; };
                    if let TungMsg::Text(txt) = msg {
                        handle_plugin_side_rpc(&plugin, &txt, &out_tx).await;
                    } else if matches!(msg, TungMsg::Close(_)) {
                        break;
                    }
                }
            }
        }

        drop(out_tx);
        let _ = writer.await;
        Ok(())
    }

    #[cfg(unix)]
    pub async fn run_uds_bridge(
        socket_path: &Path,
        plugin: Arc<dyn ChannelPlugin>,
        mut events_rx: mpsc::UnboundedReceiver<ChannelEvent>,
        cancel: CancellationToken,
    ) -> Result<(), ChannelError> {
        let stream = UnixStream::connect(socket_path)
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        let (read_half, mut write_half) = stream.into_split();
        let mut lines = BufReader::new(read_half).lines();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

        let reg_req = PluginRpcRequest {
            jsonrpc: "2.0".into(),
            id: json!(1),
            method: "channel.register".into(),
            params: serde_json::to_value(plugin.registration())
                .map_err(|e| ChannelError::InvalidRequest(e.to_string()))?,
        };
        let _ = out_tx.send(
            serde_json::to_string(&reg_req)
                .map_err(|e| ChannelError::InvalidRequest(e.to_string()))?,
        );

        let writer = tokio::spawn(async move {
            while let Some(mut txt) = out_rx.recv().await {
                txt.push('\n');
                if write_half.write_all(txt.as_bytes()).await.is_err() {
                    break;
                }
                let _ = write_half.flush().await;
            }
        });

        let mut hb = tokio::time::interval(HEARTBEAT_INTERVAL);
        hb.tick().await;
        let mut hb_seq: u64 = 100;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = hb.tick() => {
                    hb_seq += 1;
                    let ping = PluginRpcRequest {
                        jsonrpc: "2.0".into(),
                        id: json!(hb_seq),
                        method: "channel.heartbeat".into(),
                        params: json!({}),
                    };
                    if let Ok(s) = serde_json::to_string(&ping) {
                        let _ = out_tx.send(s);
                    }
                }
                ev_opt = events_rx.recv() => {
                    let Some(ev) = ev_opt else { break; };
                    let notif = PluginRpcNotification {
                        jsonrpc: "2.0".into(),
                        method: "channel.event".into(),
                        params: serde_json::to_value(&ev).unwrap_or(Value::Null),
                    };
                    if let Ok(s) = serde_json::to_string(&notif) {
                        let _ = out_tx.send(s);
                    }
                }
                line_res = lines.next_line() => {
                    let Ok(Some(line)) = line_res else { break; };
                    if !line.trim().is_empty() {
                        handle_plugin_side_rpc(&plugin, line.trim(), &out_tx).await;
                    }
                }
            }
        }

        drop(out_tx);
        let _ = writer.await;
        Ok(())
    }
}

async fn handle_plugin_side_rpc(
    plugin: &Arc<dyn ChannelPlugin>,
    raw: &str,
    out_tx: &mpsc::UnboundedSender<String>,
) {
    let Ok(req) = serde_json::from_str::<PluginRpcRequest>(raw) else {
        return;
    };
    let result = match req.method.as_str() {
        "channel.send_message" => match serde_json::from_value::<OutboundMessage>(req.params) {
            Ok(msg) => plugin
                .send_message(msg)
                .await
                .map(|r| r.raw),
            Err(err) => Err(ChannelError::InvalidRequest(err.to_string())),
        },
        "channel.send_forward" => {
            let gid = req.params.get("group_id").and_then(Value::as_str);
            let uid = req.params.get("user_id").and_then(Value::as_str);
            let nodes: Vec<ForwardNode> = req
                .params
                .get("nodes")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            plugin.send_forward(gid, uid, nodes).await.map(|r| r.raw)
        }
        "channel.set_emoji_reaction" => {
            let mid = req
                .params
                .get("message_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let eid = req
                .params
                .get("emoji_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            plugin
                .set_emoji_reaction(mid, eid)
                .await
                .map(|()| json!({ "ok": true }))
        }
        "channel.call_action" => {
            let action = req
                .params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("");
            let params = req.params.get("params").cloned().unwrap_or(Value::Null);
            plugin.call_action(action, params).await
        }
        other => Err(ChannelError::Unsupported(format!(
            "unknown plugin RPC method: {other}"
        ))),
    };

    let resp = match result {
        Ok(val) => PluginRpcResponse {
            jsonrpc: "2.0".into(),
            id: req.id,
            result: Some(val),
            error: None,
        },
        Err(err) => PluginRpcResponse {
            jsonrpc: "2.0".into(),
            id: req.id,
            result: None,
            error: Some(PluginRpcError {
                code: -32000,
                message: err.to_string(),
                data: None,
            }),
        },
    };
    if let Ok(s) = serde_json::to_string(&resp) {
        let _ = out_tx.send(s);
    }
}
