use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use an0_protocol::{
    MAX_MOBILE_WS_FRAME_BYTES, RejectReason, extract_mobile_peer, parse_mobile_client_agent,
};
use axum::body::Body;
use axum::extract::{ConnectInfo, FromRequestParts, State, WebSocketUpgrade};
use axum::http::{HeaderValue, Method, Request, Response, StatusCode, header};
use axum::response::IntoResponse;
use chrono::Utc;
use serde_json::json;

use crate::conn::{ConnectionMeta, accept_connection};
use crate::state::ServerInner;

fn reject_upgrade(
    server: &ServerInner,
    status: StatusCode,
    reason: RejectReason,
    peer: &str,
) -> Response<Body> {
    server.audit(reason.as_str(), peer);
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONNECTION, "close")
        .header(header::CONTENT_LENGTH, "0")
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-AN0-Reject-Reason", reason.as_str());
    if status == StatusCode::UNAUTHORIZED {
        builder = builder.header(header::WWW_AUTHENTICATE, r#"Bearer realm="AN0 Mobile""#);
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        builder = builder.header(header::RETRY_AFTER, "60");
    }
    builder
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn plain_404() -> Response<Body> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONNECTION, "close")
        .header(header::CONTENT_LENGTH, "0")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::NOT_FOUND.into_response())
}

/// Unified HTTP entrypoint enforcing the exact 6-step Mobile WS v3 Upgrade gate before touching WebSocketUpgrade.
pub async fn handle_http_request(
    State(server): State<Arc<ServerInner>>,
    ConnectInfo(remote_addr): ConnectInfo<SocketAddr>,
    req: Request<Body>,
) -> Response<Body> {
    let is_upgrade = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

    // Optional local health endpoints for standalone `an0-server`
    if !is_upgrade && server.enable_health_endpoints && req.method() == Method::GET {
        match req.uri().path() {
            "/healthz" => {
                let body = json!({ "status": "ok", "protocol": an0_protocol::MOBILE_WS_PROTOCOL }).to_string();
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(Body::from(body))
                    .unwrap_or_else(|_| StatusCode::OK.into_response());
            }
            "/readyz" => {
                let ready = !server.stopping.load(Ordering::Acquire);
                let code = if ready { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
                let body = serde_json::to_string(&server.status()).unwrap_or_else(|_| "{}".into());
                return Response::builder()
                    .status(code)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(Body::from(body))
                    .unwrap_or_else(|_| code.into_response());
            }
            _ => {}
        }
    }

    if !is_upgrade {
        return plain_404();
    }

    let cfg = server.ws_config();
    let remote_ip = remote_addr.ip().to_string();
    let x_proto = req
        .headers()
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let x_for = req
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let auth_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let raw_ua = req
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
        .unwrap_or_default();

    let peer = extract_mobile_peer(&remote_ip, cfg.trust_proxy, x_proto.as_deref(), x_for.as_deref());
    let fallback_peer = extract_mobile_peer(&remote_ip, false, None, None).unwrap_or_default();
    let audit_peer = peer.as_deref().unwrap_or(&fallback_peer);

    // Step 1: Server stopping
    if server.stopping.load(Ordering::Acquire) {
        return reject_upgrade(&server, StatusCode::SERVICE_UNAVAILABLE, RejectReason::ServerBusy, audit_peer);
    }

    // Step 2: Exact path (including no query string) & Origin allowlist
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("");
    let origin_rejected = origin
        .as_deref()
        .is_some_and(|o| !cfg.allowed_origins.iter().any(|allowed| allowed == o));
    if path_and_query != cfg.path || origin_rejected {
        return reject_upgrade(&server, StatusCode::FORBIDDEN, RejectReason::InvalidEndpoint, audit_peer);
    }

    // Step 3: Trusted proxy fail-closed peer extraction
    let Some(peer) = peer else {
        return reject_upgrade(&server, StatusCode::FORBIDDEN, RejectReason::InvalidProxy, audit_peer);
    };

    // Step 4: Handshake rate limit (per-IP & global 240/min)
    if !server.rate_limiter.allow("handshake-ip", &peer, cfg.max_handshakes_per_minute, 60_000)
        || !server.rate_limiter.allow("handshake-global", "all", 240, 60_000)
    {
        return reject_upgrade(
            &server,
            StatusCode::TOO_MANY_REQUESTS,
            RejectReason::HandshakeRateLimited,
            &peer,
        );
    }

    // Step 5: 3-tier Bearer authentication
    let Some(auth_val) = auth_header.as_deref() else {
        return reject_upgrade(&server, StatusCode::UNAUTHORIZED, RejectReason::ServerAccessDenied, &peer);
    };
    let now_ms = Utc::now().timestamp_millis();
    let handshake = match server
        .account_store
        .verify_handshake_credential(auth_val, now_ms)
        .await
    {
        Ok(Some(h)) => h,
        Ok(None) => {
            return reject_upgrade(
                &server,
                StatusCode::UNAUTHORIZED,
                RejectReason::ServerAccessDenied,
                &peer,
            );
        }
        Err(_) => {
            return reject_upgrade(&server, StatusCode::SERVICE_UNAVAILABLE, RejectReason::ServerBusy, &peer);
        }
    };

    if server.stopping.load(Ordering::Acquire) {
        return reject_upgrade(&server, StatusCode::SERVICE_UNAVAILABLE, RejectReason::ServerBusy, &peer);
    }
    if handshake.access_version != server.access_key_snapshot().version {
        return reject_upgrade(
            &server,
            StatusCode::UNAUTHORIZED,
            RejectReason::ServerAccessDenied,
            &peer,
        );
    }

    // Step 6: Connection limits (total, unauthenticated, per-IP)
    let total_conns = server.connections.len();
    let mut per_ip = 0usize;
    let mut unauth = 0usize;
    for entry in server.connections.iter() {
        let st = entry.value();
        if st.peer == peer {
            per_ip += 1;
        }
        if st.session_snapshot().is_none() {
            unauth += 1;
        }
    }
    if total_conns >= cfg.max_connections
        || unauth >= cfg.max_unauthenticated_connections
        || per_ip >= cfg.max_connections_per_ip
    {
        return reject_upgrade(
            &server,
            StatusCode::SERVICE_UNAVAILABLE,
            RejectReason::ConnectionLimit,
            &peer,
        );
    }

    let client_info = parse_mobile_client_agent(&raw_ua);
    let meta = ConnectionMeta {
        peer,
        remote_ip: fallback_peer,
        raw_user_agent: raw_ua.chars().take(120).collect(),
        client_label: client_info.map(|c| c.label),
        origin: origin.unwrap_or_default().chars().take(120).collect(),
        forwarded_proto: if cfg.trust_proxy {
            x_proto.unwrap_or_default().chars().take(16).collect()
        } else {
            String::new()
        },
        handshake,
    };

    let (mut parts, _body) = req.into_parts();
    match WebSocketUpgrade::from_request_parts(&mut parts, &server).await {
        Ok(ws) => {
            let mut resp = ws
                .max_message_size(MAX_MOBILE_WS_FRAME_BYTES)
                .max_frame_size(MAX_MOBILE_WS_FRAME_BYTES)
                .on_upgrade(move |socket| accept_connection(server, socket, meta));
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp
        }
        Err(_) => reject_upgrade(
            &server,
            StatusCode::FORBIDDEN,
            RejectReason::InvalidEndpoint,
            &meta.peer,
        ),
    }
}
