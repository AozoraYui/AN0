use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use an0_channel::{ChannelError, ChannelPlugin, ChannelSendResult, HostRpcSlot};
use an0_protocol::{
    ChannelCapabilities, ChannelEvent, ChannelRegistration, ForwardNode, MessageSegment,
    OutboundMessage, PlatformSource, PluginSkillDocument, PluginToolCallContext,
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
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::NapCatInstanceConfig;
use crate::faces::QqFaceMap;
use crate::qq_tools::{NAPCAT_QQ_TOOL_NAMES, execute_napcat_tool, napcat_tool_definitions};

const ACTION_TIMEOUT: Duration = Duration::from_secs(25);

/// Declarative capability matrix for NapCat OneBot 11 adapters.
pub const fn napcat_onebot11_capabilities() -> ChannelCapabilities {
    ChannelCapabilities::NUMERIC_QQ_VERIFIED
        .union(ChannelCapabilities::QUOTE_IN_GROUP)
        .union(ChannelCapabilities::FORWARD_MSG_SEND)
        .union(ChannelCapabilities::EMOJI_REACTION)
        .union(ChannelCapabilities::LIVE_GROUP_LIST)
        .union(ChannelCapabilities::FULL_MEMBER_LIST)
        .union(ChannelCapabilities::GROUP_REQUEST_HANDLE)
        .union(ChannelCapabilities::GROUP_FILE_BROWSE)
        .union(ChannelCapabilities::FILE_UPLOAD)
        .union(ChannelCapabilities::PROACTIVE_GROUP_SEND)
        .union(ChannelCapabilities::GROUP_LEAVE)
}

/// All 26+ supported OneBot 11 actions mapped by NapCat adapter.
pub const SUPPORTED_ONEBOT_ACTIONS: &[&str] = &[
    "send_group_msg",
    "send_private_msg",
    "send_group_forward_msg",
    "send_private_forward_msg",
    "set_msg_emoji_like",
    "delete_msg",
    "get_msg",
    "get_forward_msg",
    "get_group_msg_history",
    "get_group_list",
    "get_group_info",
    "get_group_member_list",
    "get_group_member_info",
    "get_stranger_info",
    "get_friend_list",
    "set_group_ban",
    "set_group_whole_ban",
    "set_group_kick",
    "set_group_card",
    "set_group_special_title",
    "set_essence_msg",
    "delete_essence_msg",
    "set_group_add_request",
    "set_group_leave",
    "upload_group_file",
    "upload_private_file",
    "get_group_root_files",
    "get_group_files_by_folder",
    "get_group_file_url",
    "get_file",
];

fn constant_time_eq(expected: &str, provided: &str) -> bool {
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

#[async_trait]
pub trait OneBotTransport: Send + Sync {
    async fn call_action(&self, action: &str, params: Value) -> Result<Value, ChannelError>;
    fn bot_id(&self) -> String;
}

/// Bridges any `ChannelPlugin` (including out-of-process `RemoteChannelPlugin` over UDS/WS)
/// to `OneBotTransport`, allowing `an0-server` to mount all 20 QQ tools for remote daemons too!
pub struct ChannelPluginOneBotBridge(pub Arc<dyn ChannelPlugin>);

#[async_trait]
impl OneBotTransport for ChannelPluginOneBotBridge {
    async fn call_action(&self, action: &str, params: Value) -> Result<Value, ChannelError> {
        self.0.call_action(action, params).await
    }

    fn bot_id(&self) -> String {
        self.0.bot_id()
    }
}

/// Converts outbound `MessageSegment`s into OneBot 11 CQ-JSON array segments.
pub fn outbound_segments_to_onebot(
    segments: &[MessageSegment],
    quote_message_id: Option<&str>,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(segments.len() + 1);
    if let Some(qid) = quote_message_id.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(json!({ "type": "reply", "data": { "id": qid } }));
    }
    for seg in segments {
        match seg {
            MessageSegment::Text { text } => {
                out.push(json!({ "type": "text", "data": { "text": text } }));
            }
            MessageSegment::At { user_id, .. } => {
                out.push(json!({ "type": "at", "data": { "qq": user_id } }));
            }
            MessageSegment::Reply { message_id } => {
                out.push(json!({ "type": "reply", "data": { "id": message_id } }));
            }
            MessageSegment::Image { url, base64, .. } => {
                let file = if let Some(b64) = base64.as_deref().filter(|s| !s.is_empty()) {
                    format!("base64://{b64}")
                } else {
                    url.clone().unwrap_or_default()
                };
                if !file.is_empty() {
                    out.push(json!({ "type": "image", "data": { "file": file } }));
                }
            }
            MessageSegment::Face { id, .. } => {
                out.push(json!({ "type": "face", "data": { "id": id } }));
            }
            MessageSegment::File { name, url, .. } => {
                out.push(json!({
                    "type": "file",
                    "data": { "name": name, "file": url.clone().unwrap_or_default() }
                }));
            }
            MessageSegment::Forward { resid, .. } => {
                if let Some(id) = resid {
                    out.push(json!({ "type": "forward", "data": { "id": id } }));
                }
            }
            MessageSegment::Card { raw, .. } => {
                out.push(json!({ "type": "json", "data": { "data": raw } }));
            }
        }
    }
    out
}

pub fn forward_nodes_to_onebot(nodes: &[ForwardNode]) -> Vec<Value> {
    nodes
        .iter()
        .map(|n| {
            let content = outbound_segments_to_onebot(&n.segments, None);
            json!({
                "type": "node",
                "data": {
                    "uin": n.sender_id,
                    "name": n.sender_name,
                    "content": content,
                }
            })
        })
        .collect()
}

fn val_to_id_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Parses an inbound OneBot 11 JSON event into a normalized `ChannelEvent`.
pub fn parse_onebot_event(
    val: &Value,
    plugin_id: &str,
    fallback_bot_id: &str,
    master_qq_ids: &HashSet<String>,
    faces: &QqFaceMap,
) -> Option<ChannelEvent> {
    let post_type = val.get("post_type").and_then(Value::as_str)?;
    let self_id = {
        let s = val_to_id_string(val.get("self_id"));
        if s.is_empty() {
            fallback_bot_id.to_string()
        } else {
            s
        }
    };

    match post_type {
        "message" => {
            let msg_type = val.get("message_type").and_then(Value::as_str).unwrap_or("");
            let group_id = if msg_type == "group" {
                let g = val_to_id_string(val.get("group_id"));
                (!g.is_empty()).then_some(g)
            } else {
                None
            };
            let user_id = val_to_id_string(val.get("user_id"));
            if user_id.is_empty() {
                return None;
            }
            let message_id = val_to_id_string(val.get("message_id"));
            let sender = val.get("sender");
            let nickname = sender
                .and_then(|s| s.get("card").and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .or_else(|| sender.and_then(|s| s.get("nickname").and_then(Value::as_str)))
                .unwrap_or(&user_id)
                .to_string();
            let sender_role = sender
                .and_then(|s| s.get("role").and_then(Value::as_str))
                .map(ToString::to_string);
            let ts_sec = val.get("time").and_then(Value::as_i64).unwrap_or(0);
            let timestamp_ms = if ts_sec > 0 { ts_sec * 1000 } else { chrono::Utc::now().timestamp_millis() };

            let mut segments = Vec::new();
            if let Some(arr) = val.get("message").and_then(Value::as_array) {
                for seg in arr {
                    let stype = seg.get("type").and_then(Value::as_str).unwrap_or("");
                    let data = seg.get("data").unwrap_or(&Value::Null);
                    match stype {
                        "text" => {
                            if let Some(t) = data.get("text").and_then(Value::as_str) {
                                segments.push(MessageSegment::Text { text: t.to_string() });
                            }
                        }
                        "at" => {
                            let qq = val_to_id_string(data.get("qq"));
                            if !qq.is_empty() {
                                let name = data
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string);
                                segments.push(MessageSegment::At {
                                    user_id: qq,
                                    nickname: name,
                                });
                            }
                        }
                        "reply" => {
                            let rid = val_to_id_string(data.get("id"));
                            if !rid.is_empty() {
                                segments.push(MessageSegment::Reply { message_id: rid });
                            }
                        }
                        "image" => {
                            let url = data
                                .get("url")
                                .or_else(|| data.get("file"))
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                            segments.push(MessageSegment::Image {
                                url,
                                base64: None,
                                mime_type: None,
                            });
                        }
                        "face" => {
                            let fid = val_to_id_string(data.get("id"));
                            if !fid.is_empty() {
                                let name = faces.resolve(&fid).map(ToString::to_string);
                                segments.push(MessageSegment::Face {
                                    id: fid,
                                    name,
                                    url: None,
                                });
                            }
                        }
                        "file" => {
                            let name = data
                                .get("name")
                                .or_else(|| data.get("file"))
                                .and_then(Value::as_str)
                                .unwrap_or("file")
                                .to_string();
                            let url = data
                                .get("url")
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                            let size_bytes = data
                                .get("file_size")
                                .or_else(|| data.get("size"))
                                .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
                            segments.push(MessageSegment::File {
                                name,
                                url,
                                size_bytes,
                            });
                        }
                        "forward" => {
                            let resid = data
                                .get("id")
                                .and_then(Value::as_str)
                                .map(ToString::to_string);
                            segments.push(MessageSegment::Forward {
                                resid,
                                nodes: Vec::new(),
                            });
                        }
                        "json" | "xml" => {
                            let raw = data
                                .get("data")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            segments.push(MessageSegment::Card {
                                format: stype.to_string(),
                                raw,
                            });
                        }
                        _ => {}
                    }
                }
            } else if let Some(raw_msg) = val.get("raw_message").and_then(Value::as_str) {
                segments.push(MessageSegment::Text {
                    text: raw_msg.to_string(),
                });
            }

            let is_master = master_qq_ids.contains(&user_id);
            Some(ChannelEvent::Message {
                plugin_id: plugin_id.to_string(),
                bot_id: self_id,
                platform: PlatformSource::QqOneBot,
                message_id,
                group_id,
                user_id,
                nickname,
                is_master,
                sender_role,
                timestamp_ms,
                segments,
                reply_context_token: None,
            })
        }

        "notice" => {
            let notice_type = val.get("notice_type").and_then(Value::as_str).unwrap_or("");
            match notice_type {
                "group_recall" => Some(ChannelEvent::Recall {
                    plugin_id: plugin_id.to_string(),
                    bot_id: self_id,
                    group_id: Some(val_to_id_string(val.get("group_id"))),
                    user_id: val_to_id_string(val.get("user_id")),
                    operator_id: val_to_id_string(val.get("operator_id")),
                    message_id: val_to_id_string(val.get("message_id")),
                }),
                "friend_recall" => {
                    let uid = val_to_id_string(val.get("user_id"));
                    Some(ChannelEvent::Recall {
                        plugin_id: plugin_id.to_string(),
                        bot_id: self_id,
                        group_id: None,
                        user_id: uid.clone(),
                        operator_id: uid,
                        message_id: val_to_id_string(val.get("message_id")),
                    })
                }
                "group_increase" => Some(ChannelEvent::GroupMemberIncrease {
                    plugin_id: plugin_id.to_string(),
                    bot_id: self_id,
                    group_id: val_to_id_string(val.get("group_id")),
                    user_id: val_to_id_string(val.get("user_id")),
                    operator_id: {
                        let op = val_to_id_string(val.get("operator_id"));
                        (!op.is_empty()).then_some(op)
                    },
                    nickname: None,
                    timestamp_ms: val
                        .get("time")
                        .and_then(Value::as_i64)
                        .map(|t| t * 1000)
                        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
                }),
                "group_ban" => {
                    let sub = val.get("sub_type").and_then(Value::as_str).unwrap_or("");
                    let dur = if sub == "lift_ban" {
                        0
                    } else {
                        val.get("duration").and_then(Value::as_i64).unwrap_or(0)
                    };
                    Some(ChannelEvent::GroupBan {
                        plugin_id: plugin_id.to_string(),
                        bot_id: self_id,
                        group_id: val_to_id_string(val.get("group_id")),
                        user_id: val_to_id_string(val.get("user_id")),
                        duration_seconds: dur,
                    })
                }
                _ => None,
            }
        }

        "request" => {
            let req_type = val.get("request_type").and_then(Value::as_str).unwrap_or("");
            if req_type != "group" {
                return None;
            }
            Some(ChannelEvent::GroupJoinRequest {
                plugin_id: plugin_id.to_string(),
                bot_id: self_id,
                group_id: val_to_id_string(val.get("group_id")),
                user_id: val_to_id_string(val.get("user_id")),
                flag: val
                    .get("flag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                sub_type: val
                    .get("sub_type")
                    .and_then(Value::as_str)
                    .unwrap_or("add")
                    .to_string(),
                comment: val
                    .get("comment")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                nickname: None,
                timestamp_ms: val
                    .get("time")
                    .and_then(Value::as_i64)
                    .map(|t| t * 1000)
                    .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
            })
        }

        _ => None,
    }
}

/// Live OneBot 11 WebSocket transport supporting BOTH Reverse WS (recommended) and Forward WS.
pub struct OneBotWsTransport {
    bot_id: String,
    active_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    pending: DashMap<String, oneshot::Sender<Result<Value, ChannelError>>>,
    shutdown: CancellationToken,
    bg_task: Mutex<Option<JoinHandle<()>>>,
    bound_reverse_addr: Mutex<Option<SocketAddr>>,
}

impl OneBotWsTransport {
    pub fn new(bot_id: impl Into<String>, shutdown: CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            bot_id: bot_id.into(),
            active_tx: Mutex::new(None),
            pending: DashMap::new(),
            shutdown,
            bg_task: Mutex::new(None),
            bound_reverse_addr: Mutex::new(None),
        })
    }

    pub async fn bound_reverse_addr(&self) -> Option<SocketAddr> {
        *self.bound_reverse_addr.lock().await
    }

    async fn set_sender(&self, tx: Option<mpsc::UnboundedSender<String>>) {
        *self.active_tx.lock().await = tx;
    }

    fn resolve_echo(&self, val: &Value) -> bool {
        let Some(echo) = val.get("echo").and_then(Value::as_str) else {
            return false;
        };
        if let Some((_, tx)) = self.pending.remove(echo) {
            let _ = tx.send(Ok(val.clone()));
            return true;
        }
        false
    }

    fn fail_pending(&self) {
        let keys: Vec<String> = self.pending.iter().map(|e| e.key().clone()).collect();
        for k in keys {
            if let Some((_, tx)) = self.pending.remove(&k) {
                let _ = tx.send(Err(ChannelError::Disconnected(
                    "OneBot WS connection closed".into(),
                )));
            }
        }
    }

    /// Starts OneBot 11 Reverse WebSocket server (NoneBot2 style: NapCat connects to AN0).
    pub async fn start_reverse_ws(
        self: &Arc<Self>,
        cfg: NapCatInstanceConfig,
        faces: Arc<QqFaceMap>,
        event_tx: mpsc::UnboundedSender<ChannelEvent>,
    ) -> Result<SocketAddr, ChannelError> {
        let listener = TcpListener::bind(&cfg.bind)
            .await
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| ChannelError::Transport(e.to_string()))?;
        *self.bound_reverse_addr.lock().await = Some(local_addr);

        let ws_path = if cfg.ws_path.starts_with('/') {
            cfg.ws_path.clone()
        } else {
            format!("/{}", cfg.ws_path)
        };

        let master_set: HashSet<String> = cfg
            .master_qq_ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        #[derive(Clone)]
        struct RevState {
            transport: Arc<OneBotWsTransport>,
            plugin_id: String,
            bot_id: String,
            access_token: String,
            master_set: Arc<HashSet<String>>,
            faces: Arc<QqFaceMap>,
            event_tx: mpsc::UnboundedSender<ChannelEvent>,
        }

        async fn ws_handler(
            State(st): State<RevState>,
            headers: HeaderMap,
            ws: WebSocketUpgrade,
        ) -> impl IntoResponse {
            if !st.access_token.is_empty() {
                let provided = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("Token ")))
                    .map(str::trim)
                    .unwrap_or("");
                if !constant_time_eq(&st.access_token, provided) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
            }
            ws.on_upgrade(move |socket| async move {
                handle_reverse_socket(st, socket).await;
            })
            .into_response()
        }

        async fn handle_reverse_socket(st: RevState, ws: WebSocket) {
            let (mut sink, mut stream) = ws.split();
            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
            st.transport.set_sender(Some(out_tx)).await;
            info!(plugin_id = %st.plugin_id, bot_id = %st.bot_id, "NapCat reverse WS connected");

            let writer = tokio::spawn(async move {
                while let Some(txt) = out_rx.recv().await {
                    if sink.send(AxumWsMsg::Text(txt.into())).await.is_err() {
                        break;
                    }
                }
            });

            loop {
                let next = tokio::select! {
                    _ = st.transport.shutdown.cancelled() => None,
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
                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                    if st.transport.resolve_echo(&val) {
                        continue;
                    }
                    if let Some(ev) = parse_onebot_event(
                        &val,
                        &st.plugin_id,
                        &st.bot_id,
                        &st.master_set,
                        &st.faces,
                    ) {
                        let _ = st.event_tx.send(ev);
                    }
                }
            }

            st.transport.set_sender(None).await;
            st.transport.fail_pending();
            let _ = writer.await;
            warn!(plugin_id = %st.plugin_id, bot_id = %st.bot_id, "NapCat reverse WS disconnected");
        }

        let state = RevState {
            transport: Arc::clone(self),
            plugin_id: cfg.plugin_id.clone(),
            bot_id: cfg.bot_id.clone(),
            access_token: cfg.access_token.trim().to_string(),
            master_set: Arc::new(master_set),
            faces,
            event_tx,
        };

        let app = Router::new().route(&ws_path, get(ws_handler)).with_state(state);
        let stop = self.shutdown.clone();
        let handle = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.cancelled().await })
                .await
            {
                warn!(error = %err, "NapCat reverse WS server stopped with error");
            }
        });
        *self.bg_task.lock().await = Some(handle);
        info!(addr = %local_addr, path = %ws_path, "NapCat OneBot 11 reverse WS server listening");
        Ok(local_addr)
    }

    /// Starts OneBot 11 Forward WebSocket client with exponential backoff reconnect.
    pub async fn start_forward_ws(
        self: &Arc<Self>,
        cfg: NapCatInstanceConfig,
        faces: Arc<QqFaceMap>,
        event_tx: mpsc::UnboundedSender<ChannelEvent>,
    ) -> Result<(), ChannelError> {
        if cfg.forward_url.trim().is_empty() {
            return Err(ChannelError::InvalidRequest(
                "NapCat forward_ws mode requires non-empty `forward_url`".into(),
            ));
        }
        let transport = Arc::clone(self);
        let master_set: HashSet<String> = cfg
            .master_qq_ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let stop = self.shutdown.clone();

        let handle = tokio::spawn(async move {
            let mut backoff_secs = 1u64;
            while !stop.is_cancelled() {
                let Ok(mut req) = cfg.forward_url.trim().into_client_request() else {
                    warn!(url = %cfg.forward_url, "invalid NapCat forward WS URL");
                    break;
                };
                if !cfg.access_token.trim().is_empty()
                    && let Ok(hdr) = format!("Bearer {}", cfg.access_token.trim()).parse()
                {
                    req.headers_mut().insert(http::header::AUTHORIZATION, hdr);
                }

                match tokio_tungstenite::connect_async(req).await {
                    Ok((ws_stream, _)) => {
                        backoff_secs = 1;
                        info!(url = %cfg.forward_url, "NapCat forward WS connected");
                        let (mut sink, mut stream) = ws_stream.split();
                        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
                        transport.set_sender(Some(out_tx)).await;
                        let writer = tokio::spawn(async move {
                            while let Some(txt) = out_rx.recv().await {
                                if sink.send(TungMsg::Text(txt.into())).await.is_err() {
                                    break;
                                }
                            }
                        });
                        loop {
                            let next = tokio::select! {
                                _ = stop.cancelled() => None,
                                m = stream.next() => m,
                            };
                            let Some(Ok(msg)) = next else { break };
                            let TungMsg::Text(txt) = msg else {
                                if matches!(msg, TungMsg::Close(_)) {
                                    break;
                                }
                                continue;
                            };
                            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                if transport.resolve_echo(&val) {
                                    continue;
                                }
                                if let Some(ev) = parse_onebot_event(
                                    &val,
                                    &cfg.plugin_id,
                                    &cfg.bot_id,
                                    &master_set,
                                    &faces,
                                ) {
                                    let _ = event_tx.send(ev);
                                }
                            }
                        }
                        transport.set_sender(None).await;
                        transport.fail_pending();
                        let _ = writer.await;
                    }
                    Err(err) => {
                        debug!(error = %err, backoff_secs, "NapCat forward WS connect failed; retrying");
                    }
                }
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        });
        *self.bg_task.lock().await = Some(handle);
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.set_sender(None).await;
        self.fail_pending();
        if let Some(h) = self.bg_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
    }
}

#[async_trait]
impl OneBotTransport for OneBotWsTransport {
    async fn call_action(&self, action: &str, params: Value) -> Result<Value, ChannelError> {
        let sender = self
            .active_tx
            .lock()
            .await
            .clone()
            .ok_or_else(|| ChannelError::Disconnected("NapCat OneBot WS not connected".into()))?;
        let echo = Uuid::new_v4().simple().to_string();
        let payload = json!({
            "action": action,
            "params": params,
            "echo": echo,
        });
        let raw = serde_json::to_string(&payload)
            .map_err(|e| ChannelError::InvalidRequest(e.to_string()))?;
        let (tx, rx) = oneshot::channel();
        self.pending.insert(echo.clone(), tx);
        if sender.send(raw).is_err() {
            self.pending.remove(&echo);
            return Err(ChannelError::Disconnected("OneBot WS writer closed".into()));
        }
        match tokio::time::timeout(ACTION_TIMEOUT, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(ChannelError::Disconnected("OneBot WS channel dropped".into())),
            Err(_) => {
                self.pending.remove(&echo);
                Err(ChannelError::Transport(format!(
                    "OneBot action `{action}` timed out"
                )))
            }
        }
    }

    fn bot_id(&self) -> String {
        self.bot_id.clone()
    }
}

/// Complete NapCat OneBot 11 `ChannelPlugin` implementation.
pub struct NapCatPlugin {
    reg: ChannelRegistration,
    transport: Arc<dyn OneBotTransport>,
    ws_transport: Option<Arc<OneBotWsTransport>>,
    host_rpc: HostRpcSlot,
    shutdown: CancellationToken,
}

impl NapCatPlugin {
    pub fn from_transport(
        plugin_id: impl Into<String>,
        bot_id: impl Into<String>,
        display_name: impl Into<String>,
        transport: Arc<dyn OneBotTransport>,
    ) -> Self {
        Self::from_transport_with_extras(
            plugin_id,
            bot_id,
            display_name,
            transport,
            HostRpcSlot::new(),
            Vec::new(),
            CancellationToken::new(),
        )
    }

    pub fn from_transport_with_extras(
        plugin_id: impl Into<String>,
        bot_id: impl Into<String>,
        display_name: impl Into<String>,
        transport: Arc<dyn OneBotTransport>,
        host_rpc: HostRpcSlot,
        skills: Vec<PluginSkillDocument>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            reg: ChannelRegistration {
                plugin_id: plugin_id.into(),
                bot_id: bot_id.into(),
                display_name: display_name.into(),
                platform: PlatformSource::QqOneBot,
                capabilities: napcat_onebot11_capabilities().bits(),
                protocol_version: 2,
                exposed_tools: NAPCAT_QQ_TOOL_NAMES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                tool_definitions: napcat_tool_definitions(),
                skills,
                prompt_instructions: Vec::new(),
            },
            transport,
            ws_transport: None,
            host_rpc,
            shutdown,
        }
    }

    pub fn host_rpc_slot(&self) -> HostRpcSlot {
        self.host_rpc.clone()
    }

    pub async fn start_from_config(
        cfg: NapCatInstanceConfig,
        faces: Arc<QqFaceMap>,
        skills: Vec<PluginSkillDocument>,
        event_tx: mpsc::UnboundedSender<ChannelEvent>,
        shutdown: CancellationToken,
    ) -> Result<Self, ChannelError> {
        let ws = OneBotWsTransport::new(cfg.bot_id.clone(), shutdown.clone());
        if cfg.mode.eq_ignore_ascii_case("forward_ws") {
            ws.start_forward_ws(cfg.clone(), faces, event_tx).await?;
        } else {
            ws.start_reverse_ws(cfg.clone(), faces, event_tx).await?;
        }
        let mut plugin = Self::from_transport_with_extras(
            if cfg.plugin_id.trim().is_empty() {
                "qq-napcat".to_string()
            } else {
                cfg.plugin_id
            },
            cfg.bot_id,
            if cfg.display_name.trim().is_empty() {
                "NapCat OneBot 11".to_string()
            } else {
                cfg.display_name
            },
            Arc::clone(&ws) as Arc<dyn OneBotTransport>,
            HostRpcSlot::new(),
            skills,
            shutdown,
        );
        plugin.ws_transport = Some(ws);
        Ok(plugin)
    }

    pub fn transport(&self) -> &Arc<dyn OneBotTransport> {
        &self.transport
    }

    pub fn ws_transport(&self) -> Option<&Arc<OneBotWsTransport>> {
        self.ws_transport.as_ref()
    }
}

#[async_trait]
impl ChannelPlugin for NapCatPlugin {
    fn registration(&self) -> ChannelRegistration {
        self.reg.clone()
    }

    async fn send_message(&self, msg: OutboundMessage) -> Result<ChannelSendResult, ChannelError> {
        let ob_segs = outbound_segments_to_onebot(&msg.segments, msg.quote_message_id.as_deref());
        let raw = if let Some(gid) = msg.target_group_id.as_deref().filter(|s| !s.is_empty()) {
            let group_val: Value = gid
                .parse::<i64>()
                .map(Value::from)
                .unwrap_or_else(|_| Value::from(gid));
            self.transport
                .call_action(
                    "send_group_msg",
                    json!({ "group_id": group_val, "message": ob_segs }),
                )
                .await?
        } else if let Some(uid) = msg.target_user_id.as_deref().filter(|s| !s.is_empty()) {
            let user_val: Value = uid
                .parse::<i64>()
                .map(Value::from)
                .unwrap_or_else(|_| Value::from(uid));
            self.transport
                .call_action(
                    "send_private_msg",
                    json!({ "user_id": user_val, "message": ob_segs }),
                )
                .await?
        } else {
            return Err(ChannelError::InvalidRequest(
                "send_message requires target_group_id or target_user_id".into(),
            ));
        };
        Ok(ChannelSendResult::from_raw(raw))
    }

    async fn send_forward(
        &self,
        group_id: Option<&str>,
        user_id: Option<&str>,
        nodes: Vec<ForwardNode>,
    ) -> Result<ChannelSendResult, ChannelError> {
        let ob_nodes = forward_nodes_to_onebot(&nodes);
        let raw = if let Some(gid) = group_id.filter(|s| !s.is_empty()) {
            let gval: Value = gid
                .parse::<i64>()
                .map(Value::from)
                .unwrap_or_else(|_| Value::from(gid));
            self.transport
                .call_action(
                    "send_group_forward_msg",
                    json!({ "group_id": gval, "messages": ob_nodes }),
                )
                .await?
        } else if let Some(uid) = user_id.filter(|s| !s.is_empty()) {
            let uval: Value = uid
                .parse::<i64>()
                .map(Value::from)
                .unwrap_or_else(|_| Value::from(uid));
            self.transport
                .call_action(
                    "send_private_forward_msg",
                    json!({ "user_id": uval, "messages": ob_nodes }),
                )
                .await?
        } else {
            return Err(ChannelError::InvalidRequest(
                "send_forward requires group_id or user_id".into(),
            ));
        };
        Ok(ChannelSendResult::from_raw(raw))
    }

    async fn set_emoji_reaction(
        &self,
        message_id: &str,
        emoji_id: &str,
    ) -> Result<(), ChannelError> {
        let _ = self
            .transport
            .call_action(
                "set_msg_emoji_like",
                json!({ "message_id": message_id, "emoji_id": emoji_id }),
            )
            .await?;
        Ok(())
    }

    async fn call_action(&self, action: &str, params: Value) -> Result<Value, ChannelError> {
        self.transport.call_action(action, params).await
    }

    async fn call_tool(
        &self,
        name: &str,
        args: Value,
        ctx: PluginToolCallContext,
    ) -> Result<Value, ChannelError> {
        execute_napcat_tool(
            name,
            args,
            &ctx,
            &self.transport,
            &self.host_rpc,
            self.shutdown.child_token(),
        )
        .await
    }

    async fn shutdown(&self) {
        if let Some(ref ws) = self.ws_transport {
            ws.shutdown().await;
        }
    }
}
