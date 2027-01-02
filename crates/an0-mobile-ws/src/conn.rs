use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_config::RegistrationMode;
use an0_observability::{LogContext, format_short_id, run_with_log_context};
use an0_protocol::{
    ErrorCode, MAX_MOBILE_IMAGE_CHUNK_BYTES, MAX_MOBILE_OUTPUT_IMAGE_BYTES,
    MAX_MOBILE_WS_FRAME_BYTES, MOBILE_AUTH_MAX_IDLE_MS, MOBILE_AUTH_MAX_MISSED_PINGS,
    MOBILE_DISCONNECT_GRACE_MS, MOBILE_UNAUTH_MAX_IDLE_MS, MOBILE_UNAUTH_MAX_MISSED_PINGS,
    MOBILE_WS_PROTOCOL, ModelGroupsHello, ServerFeatures, ServerFrame, ServerHello, ServerLimits,
};
use an0_storage::{HandshakeAuth, HandshakeScope};
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::handlers::dispatch_text_frame;
use crate::state::{ConnHandle, ConnState, OutboundCommand, ServerInner};

#[derive(Debug, Clone)]
pub struct ConnectionMeta {
    pub peer: String,
    pub remote_ip: String,
    pub raw_user_agent: String,
    pub client_label: Option<String>,
    pub origin: String,
    pub forwarded_proto: String,
    pub handshake: HandshakeAuth,
}

fn build_server_hello(server: &ServerInner, handshake: &HandshakeAuth) -> ServerHello {
    let cfg = server.ws_config();
    let onboarding_only = handshake.scope == HandshakeScope::InviteOnboarding;
    let client_key_only = handshake.scope == HandshakeScope::ClientKey;
    let registration_allowed = !client_key_only && cfg.registration_enabled;
    let invite_required = onboarding_only || cfg.registration_mode == RegistrationMode::InviteOnly;

    let mut auth_methods = Vec::with_capacity(4);
    if onboarding_only {
        auth_methods.push("account.login".to_string());
        if registration_allowed {
            auth_methods.push("account.register".to_string());
        }
    } else {
        auth_methods.push("account.login".to_string());
        auth_methods.push("account.session".to_string());
        auth_methods.push("account.password_reset".to_string());
        if registration_allowed {
            auth_methods.push("account.register".to_string());
        }
    }

    let app_releases_url = (!cfg.app_releases_url.is_empty()).then(|| cfg.app_releases_url.clone());
    let app_releases_direct_url =
        (!cfg.app_releases_direct_url.is_empty()).then(|| cfg.app_releases_direct_url.clone());

    ServerHello {
        protocol: MOBILE_WS_PROTOCOL,
        registration_enabled: registration_allowed,
        registration_mode: cfg.registration_mode.as_str().to_string(),
        invite_required,
        onboarding_only,
        onboarding_expires_at: if onboarding_only { handshake.expires_at } else { None },
        onboarding_ttl_seconds: if onboarding_only { handshake.ttl_seconds } else { None },
        app_releases_url: app_releases_url.clone(),
        app_releases_direct_url: app_releases_direct_url.clone(),
        authentication: auth_methods,
        model_groups: ModelGroupsHello {
            default: cfg.model_group.as_str().to_string(),
            available: server
                .available_model_groups
                .iter()
                .map(|g| g.as_str().to_string())
                .collect(),
            draw_default: server
                .default_draw_model_group
                .map(|g| g.as_str().to_string())
                .unwrap_or_default(),
            draw_available: server
                .available_draw_model_groups
                .iter()
                .map(|g| g.as_str().to_string())
                .collect(),
        },
        limits: ServerLimits {
            max_text_chars: cfg.max_text_chars,
            auth_timeout_seconds: cfg.auth_timeout_seconds,
            request_timeout_seconds: cfg.request_timeout_seconds,
            max_message_bytes: cfg.max_message_bytes,
            max_frame_bytes: MAX_MOBILE_WS_FRAME_BYTES,
            max_image_chunk_bytes: MAX_MOBILE_IMAGE_CHUNK_BYTES,
            max_output_image_bytes: MAX_MOBILE_OUTPUT_IMAGE_BYTES,
        },
        features: ServerFeatures {
            text_chat: true,
            markdown: true,
            app_update: app_releases_direct_url.is_some() || app_releases_url.is_some(),
            qq_binding: true,
            qq_self_bind: true,
            invite_prebind_qq: true,
            admin_user_qq_binding: true,
            admin_user_management: true,
            onboarding_login: true,
            invite_prune_expired: true,
            image_input: true,
            chunked_image_upload: true,
            tool_calling: true,
            role_scoped_tools: true,
            chat_options: true,
            password_reset: !onboarding_only,
            password_change: true,
            username_change: true,
            draw_image: server.draw_image_available,
            draw_only: server.draw_only_available,
            draw_presets: server.draw_only_available,
            admin_draw_presets: server.draw_only_available,
            output_images: server.draw_image_available || server.draw_only_available,
            admin_enrollment: true,
            admin_tools: true,
            approval_modes: true,
            interactive_approval: true,
            chat_process_trace: true,
            backup_session: true,
            backup_session_ttl: true,
            invite_codes: true,
            streaming: true,
            history_pagination: true,
            history_search: true,
            history_around: true,
            history_images: true,
            history_sync: true,
            model_group_status: true,
            admin_model_test: true,
            request_id_required: true,
            multi_device_sync: true,
            cross_device_approval: true,
            draft_sync: true,
            workspace_file_io: true,
            system_events: server.event_bus.is_some(),
            // Flip to `true` only once Phase V3-3 wires real `ask_user_question` / `plan_mode` bridges.
            structured_interaction: false,
        },
    }
}

pub async fn accept_connection(server: Arc<ServerInner>, ws: WebSocket, meta: ConnectionMeta) {
    let cfg = server.ws_config();
    if server.stopping.load(Ordering::Acquire) || server.connections.len() >= cfg.max_connections {
        let (mut tx, _) = ws.split();
        let _ = tx
            .send(Message::Close(Some(CloseFrame {
                code: 1013,
                reason: "server busy".into(),
            })))
            .await;
        return;
    }

    let conn_id = Uuid::new_v4().to_string()[..8].to_string();
    let now_ms = Utc::now().timestamp_millis();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutboundCommand>();
    let queued_bytes = Arc::new(AtomicUsize::new(0));
    let closed_flag = Arc::new(AtomicBool::new(false));
    let terminate_token = CancellationToken::new();

    let handle = ConnHandle::new(
        conn_id.clone(),
        out_tx,
        Arc::clone(&queued_bytes),
        Arc::clone(&closed_flag),
        terminate_token.clone(),
    );

    let access_ver = server.access_key_snapshot().version;
    let auth_timer_cancel = CancellationToken::new();

    let conn = Arc::new(ConnState {
        conn_id: conn_id.clone(),
        handle: handle.clone(),
        peer: meta.peer.clone(),
        remote_ip: meta.remote_ip,
        raw_user_agent: meta.raw_user_agent,
        client_label: meta.client_label,
        origin: meta.origin,
        forwarded_proto: meta.forwarded_proto,
        rate_id: Uuid::new_v4().to_string(),
        connected_at: now_ms,
        authenticated_at: AtomicI64::new(0),
        alive: AtomicBool::new(true),
        missed_pings: AtomicU32::new(0),
        last_activity: AtomicI64::new(now_ms),
        access_version: AtomicI64::new(access_ver),
        failed_auth: AtomicU32::new(0),
        chat_count: AtomicU64::new(0),
        invalidated: AtomicBool::new(false),
        auth_timer_cancel: auth_timer_cancel.clone(),
        handshake: Mutex::new(meta.handshake.clone()),
        session: Mutex::new(None),
        device_name: Mutex::new(String::new()),
        active_requests: Mutex::new(HashMap::new()),
        pending_approvals: Mutex::new(HashMap::new()),
        active_media_transfers: Mutex::new(HashMap::new()),
        image_uploads: Mutex::new(HashMap::new()),
        workspace_uploads: Mutex::new(HashMap::new()),
    });

    server.connections.insert(conn_id.clone(), Arc::clone(&conn));
    debug!(conn_id = %conn_id, peer = %conn.peer, "mobile WS connection accepted");

    // Arm authentication deadline (unauthenticated pings MUST NOT reset this timer).
    let base_auth_ms = cfg.auth_timeout_seconds.saturating_mul(1000);
    let auth_ms = if meta.handshake.scope == HandshakeScope::InviteOnboarding {
        if let Some(exp) = meta.handshake.expires_at {
            let rem = (exp - now_ms).max(0) as u64;
            rem.min(base_auth_ms.max(15 * 60_000)).max(5000)
        } else {
            base_auth_ms
        }
    } else {
        base_auth_ms
    };
    {
        let srv = Arc::clone(&server);
        let c = Arc::clone(&conn);
        let cancel = auth_timer_cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = srv.shutdown_token.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(auth_ms)) => {}
            }
            if c.session_snapshot().is_none() && c.handle.is_open() {
                srv.audit("authentication_timeout", &c.peer);
                c.handle.send_frame(&ServerFrame::Error {
                    code: ErrorCode::AuthenticationTimeout,
                    request_id: None,
                    message: None,
                });
                c.handle.close(1008, "authentication timeout");
            }
        });
    }

    let (mut ws_sink, mut ws_stream) = ws.split();

    // Writer task
    let writer_qb = Arc::clone(&queued_bytes);
    let writer_closed = Arc::clone(&closed_flag);
    let writer_term = terminate_token.clone();
    let writer_task = tokio::spawn(async move {
        loop {
            let cmd = tokio::select! {
                biased;
                _ = writer_term.cancelled() => break,
                next = out_rx.recv() => match next {
                    Some(c) => c,
                    None => break,
                }
            };
            match cmd {
                OutboundCommand::Frame(text) => {
                    let len = text.len();
                    writer_qb.fetch_sub(len, Ordering::AcqRel);
                    if ws_sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                OutboundCommand::Ping => {
                    if ws_sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                OutboundCommand::Pong(data) => {
                    if ws_sink.send(Message::Pong(data.into())).await.is_err() {
                        break;
                    }
                }
                OutboundCommand::Close { code, reason } => {
                    let _ = ws_sink
                        .send(Message::Close(Some(CloseFrame {
                            code,
                            reason: reason.into(),
                        })))
                        .await;
                    let _ = ws_sink.close().await;
                    break;
                }
                OutboundCommand::Terminate => {
                    break;
                }
            }
        }
        writer_closed.store(true, Ordering::Release);
    });

    // Send `server.hello` immediately
    let hello = build_server_hello(&server, &meta.handshake);
    handle.send_frame(&ServerFrame::ServerHello(Box::new(hello)));

    // Serial 8-frame processing queue per connection
    let (frame_tx, mut frame_rx) = mpsc::channel::<String>(8);
    let proc_server = Arc::clone(&server);
    let proc_conn = Arc::clone(&conn);
    let processor_task = tokio::spawn(async move {
        while let Some(text) = frame_rx.recv().await {
            if proc_server.stopping.load(Ordering::Acquire) || !proc_conn.handle.is_open() {
                break;
            }
            dispatch_text_frame(&proc_server, &proc_conn, &text).await;
        }
    });

    // Inbound WS reader loop
    let read_term = terminate_token.clone();
    loop {
        let maybe_msg = tokio::select! {
            biased;
            _ = read_term.cancelled() => break,
            _ = server.shutdown_token.cancelled() => break,
            msg = ws_stream.next() => msg,
        };
        let Some(msg_res) = maybe_msg else {
            break;
        };
        let Ok(msg) = msg_res else {
            break;
        };

        // Frame rate limit (180 frames / 60s across messages, pings, pongs)
        if matches!(msg, Message::Text(_) | Message::Binary(_) | Message::Ping(_) | Message::Pong(_))
            && !server.rate_limiter.allow("frames", &conn.rate_id, 180, 60_000)
        {
            server.audit("frame_rate_limited", &conn.peer);
            conn.handle.terminate();
            break;
        }

        match msg {
            Message::Text(utf8) => {
                if utf8.len() > MAX_MOBILE_WS_FRAME_BYTES {
                    conn.handle.close(1009, "message too big");
                    break;
                }
                match frame_tx.try_send(utf8.to_string()) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        conn.handle.close(1008, "too many queued frames");
                        break;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
            Message::Binary(_) => {
                conn.handle.close(1003, "text frames only");
                break;
            }
            Message::Ping(payload) => {
                conn.handle.send_pong(payload.to_vec());
            }
            Message::Pong(_) => {
                conn.alive.store(true, Ordering::Release);
                conn.missed_pings.store(0, Ordering::Release);
                conn.last_activity
                    .store(Utc::now().timestamp_millis(), Ordering::Release);
            }
            Message::Close(_) => {
                break;
            }
        }
    }

    // Wait briefly for in-progress frame handler to settle, then clean up connection.
    drop(frame_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), processor_task).await;
    cleanup_connection(&server, &conn);
    conn.handle.terminate();
    let _ = tokio::time::timeout(Duration::from_secs(1), writer_task).await;
}

fn cleanup_connection(server: &Arc<ServerInner>, conn: &ConnState) {
    conn.auth_timer_cancel.cancel();
    server.task_hub.remove_connection(&conn.conn_id);

    // Cancel pending interactive approvals bound to this socket
    {
        let mut approvals = conn.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
        for (_, mut p) in approvals.drain() {
            if let Some(tx) = p.decision_tx.take() {
                let _ = tx.send("disconnected".to_string());
            }
        }
    }
    server.task_hub.cancel_orphaned_approvals(
        &conn.conn_id,
        "disconnected",
        |cid, acct_id| {
            server.connections.get(cid).is_some_and(|e| {
                e.value().handle.is_open()
                    && e.value()
                        .session_snapshot()
                        .is_some_and(|s| s.account.id == acct_id)
            })
        },
    );

    let allow_detach = !server.stopping.load(Ordering::Acquire)
        && !conn.invalidated.load(Ordering::Acquire)
        && conn.session_snapshot().is_some()
        && conn.access_version.load(Ordering::Acquire) == server.access_key_snapshot().version;

    // Detach (120s grace) or abort active chat/draw tasks
    let active_tasks: Vec<_> = conn
        .active_requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain()
        .map(|(_, t)| t)
        .collect();
    for task in active_tasks {
        if allow_detach && !task.cancel.is_cancelled() && task.allow_disconnect_grace {
            task.detached.store(true, Ordering::Release);
            *task.handle.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *task.conn_id.lock().unwrap_or_else(|e| e.into_inner()) = None;

            let task_key = format!("{}:{}", task.session_id, task.request_id);
            server
                .detached_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(task_key.clone(), Arc::clone(&task));

            let grace_cancel = CancellationToken::new();
            *task.grace_cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(grace_cancel.clone());

            let srv = Arc::clone(server);
            let t_clone = Arc::clone(&task);
            tokio::spawn(async move {
                tokio::select! {
                    _ = grace_cancel.cancelled() => return,
                    _ = srv.shutdown_token.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(MOBILE_DISCONNECT_GRACE_MS)) => {}
                }
                if t_clone.detached.load(Ordering::Acquire) && !t_clone.cancel.is_cancelled() {
                    srv.detached_tasks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&task_key);
                    warn!(trace_id = %t_clone.trace_id, "detached task grace period expired; aborting");
                    t_clone.cancel.cancel();
                }
            });
        } else {
            task.cancel.cancel();
        }
    }

    // Abort media transfers
    {
        let mut media = conn
            .active_media_transfers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (_, c) in media.drain() {
            c.cancel();
        }
    }

    // Release reserved image uploads & workspace file uploads
    let upload_ids: Vec<String> = conn
        .image_uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    for uid in upload_ids {
        server.release_image_upload(conn, &uid);
    }
    let ws_upload_ids: Vec<String> = conn
        .workspace_uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    for uid in ws_upload_ids {
        server.release_workspace_upload(conn, &uid);
    }

    // Abort active model tests running on this socket
    {
        let tests = server.active_model_tests.lock().unwrap_or_else(|e| e.into_inner());
        for t in tests.values() {
            if t.conn_id == conn.conn_id {
                t.cancel.cancel();
            }
        }
    }

    server.connections.remove(&conn.conn_id);

    if let Some(sess) = conn.session_snapshot() {
        server.touch_last_seen(&sess.account.id, true, conn.client_label.as_deref().unwrap_or(""));
        let lower_id = sess.account.id.to_ascii_lowercase();
        let mut ch = server.admin_challenges.lock().unwrap_or_else(|e| e.into_inner());
        if ch.get(&lower_id).is_some_and(|c| c.session_id == sess.session_id) {
            ch.remove(&lower_id);
        }
        let role_label = if server.is_admin_account(&sess.account.id) {
            "admin"
        } else {
            "user"
        };
        let dev_name = {
            let d = conn.device_name.lock().unwrap_or_else(|e| e.into_inner());
            if d.trim().is_empty() { "unknown".to_string() } else { d.clone() }
        };
        let online_secs = ((Utc::now().timestamp_millis() - conn.connected_at).max(0) / 1000) as u64;
        let dur_str = if online_secs >= 60 {
            format!("{}m{}s", online_secs / 60, online_secs % 60)
        } else {
            format!("{online_secs}s")
        };
        let rem_conns = server.connections.len();
        let rem_accts = server.online_account_ids().len();
        let disc_ctx = LogContext::new("mobile", &conn.peer, "");
        let msg = format!(
            "• 连接断开 | {}({})[{}] · {} · 设备={} · conn=#{} · 会话=#{} · 在线={} · 对话={}次 · 剩余={}连接/{}账号",
            sess.account.username,
            format_short_id(&sess.account.id, 8),
            role_label,
            conn.client_label.as_deref().unwrap_or("unknown"),
            dev_name,
            conn.conn_id,
            format_short_id(&sess.session_id, 8),
            dur_str,
            conn.chat_count.load(Ordering::Acquire),
            rem_conns,
            rem_accts,
        );
        tokio::spawn(run_with_log_context(disc_ctx, async move {
            info!("{msg}");
        }));
    }
}

/// 15s heartbeat sweep matching `mobile_ws.js:_heartbeat`.
pub async fn run_heartbeat(server: &ServerInner) {
    let now = Utc::now().timestamp_millis();
    let conns: Vec<Arc<ConnState>> = server.connections.iter().map(|e| Arc::clone(e.value())).collect();

    for conn in conns {
        let is_auth = conn.session_snapshot().is_some();
        let max_missed = if is_auth {
            MOBILE_AUTH_MAX_MISSED_PINGS
        } else {
            MOBILE_UNAUTH_MAX_MISSED_PINGS
        };
        let max_idle = if is_auth {
            MOBILE_AUTH_MAX_IDLE_MS
        } else {
            MOBILE_UNAUTH_MAX_IDLE_MS
        } as i64;

        let was_alive = conn.alive.swap(false, Ordering::AcqRel);
        let missed = if !was_alive {
            conn.missed_pings.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            conn.missed_pings.store(0, Ordering::Release);
            0
        };

        let has_in_flight = !conn
            .active_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty();
        let idle_ms = now - conn.last_activity.load(Ordering::Acquire);

        if missed >= max_missed || (!has_in_flight && idle_ms > max_idle) {
            conn.handle.terminate();
            continue;
        }

        if (has_in_flight || missed == 0 || !is_auth || missed % 3 == 0) && !conn.handle.send_ping() {
            conn.handle.terminate();
            continue;
        }

        if is_auth {
            let _ = server.authorize_conn(&conn).await;
        }
    }

    server.rate_limiter.prune_expired();
    server
        .recent_requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|_, exp| *exp > now);
}
