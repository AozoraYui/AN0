use std::sync::Arc;
use std::sync::atomic::Ordering;

use an0_config::RegistrationMode;
use an0_observability::{LogContext, format_short_id, run_with_log_context};
use an0_protocol::{ClientFrame, ErrorCode, MOBILE_WS_PROTOCOL, ServerFrame, SessionInfo, SessionKind};
use an0_storage::{
    AccountError, AuthenticatedSession, BackupSessionOptions, HandshakeAuth, HandshakeScope,
    InviteRegisterInput, validate_username,
};
use chrono::Utc;
use tracing::info;

use crate::state::{ConnSession, ConnState, ServerInner};

fn clean_device_label(raw: Option<&str>) -> String {
    raw.unwrap_or("")
        .replace(['\r', '\n', '\t'], " ")
        .trim()
        .chars()
        .take(80)
        .collect()
}

fn send_auth_reply(
    server: &ServerInner,
    conn: &ConnState,
    req_id: Option<&str>,
    res: &AuthenticatedSession,
) {
    conn.handle.send_frame(&ServerFrame::AccountAuthenticated {
        protocol: MOBILE_WS_PROTOCOL,
        request_id: req_id.map(ToString::to_string),
        account: server.account_summary(&res.account),
        memory: server.memory_summary(&res.account),
        session: SessionInfo {
            id: res.session_id.clone(),
            kind: None,
            token: Some(res.token.clone()),
            device_name: None,
            created_at: None,
            expires_at: res.expires_at,
            never_expires: None,
            current: None,
        },
        client_access_code: res.client_access_code.clone(),
    });
}

async fn set_authenticated(
    server: &ServerInner,
    conn: &ConnState,
    res: &AuthenticatedSession,
    req_id: Option<&str>,
    device_name: Option<&str>,
) -> bool {
    let cfg = server.ws_config();
    let other_count = server
        .connections
        .iter()
        .filter(|e| {
            let st = e.value();
            st.conn_id != conn.conn_id
                && st.session_snapshot().is_some_and(|s| {
                    s.account.id == res.account.id && s.session_id != res.session_id
                })
        })
        .count();

    let access_rotated = conn.access_version.load(Ordering::Acquire) != server.access_key_snapshot().version;
    if other_count >= cfg.max_connections_per_account || access_rotated || !conn.handle.is_open() {
        let now = Utc::now().timestamp_millis();
        let _ = server
            .account_store
            .logout(&res.session_id, res.token_version, now)
            .await;
        if conn.handle.is_open() {
            let code = if access_rotated {
                ErrorCode::ServerAccessRotated
            } else {
                ErrorCode::AccountConnectionLimit
            };
            server.send_error(&conn.handle, false, req_id, code, None);
            conn.handle.close(1008, "policy violation");
        }
        return false;
    }

    server.invalidate_sessions(None, Some(&res.session_id), Some(&conn.conn_id), true);

    let new_sess = ConnSession {
        session_id: res.session_id.clone(),
        token_version: res.token_version,
        expires_at: res.expires_at,
        account: res.account.clone(),
    };
    *conn.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(new_sess.clone());
    *conn.device_name.lock().unwrap_or_else(|e| e.into_inner()) = clean_device_label(device_name);
    conn.authenticated_at
        .store(Utc::now().timestamp_millis(), Ordering::Release);
    conn.auth_timer_cancel.cancel();

    server.touch_last_seen(
        &res.account.id,
        true,
        conn.client_label.as_deref().unwrap_or(""),
    );
    server.reattach_detached_tasks(conn, &new_sess);
    true
}

pub async fn handle_pre_auth(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    req_id: Option<&str>,
    frame: &ClientFrame,
) -> Result<(), AccountError> {
    if conn.session_snapshot().is_some() {
        server.send_error(&conn.handle, false, req_id, ErrorCode::AlreadyAuthenticated, None);
        return Ok(());
    }

    let cfg = server.ws_config();
    let hs = conn.handshake_snapshot();
    let now_ms = Utc::now().timestamp_millis();

    if let ClientFrame::AccountPasswordReset { username, token, new_password } = frame {
        if hs.scope == HandshakeScope::InviteOnboarding {
            server.send_error(
                &conn.handle,
                false,
                req_id,
                ErrorCode::OnboardingRegisterOnly,
                Some("临时接入码仅可用于注册新账号"),
            );
            return Ok(());
        }
        let Some(rid) = req_id else {
            server.send_error(&conn.handle, false, None, ErrorCode::RequestIdRequired, None);
            return Ok(());
        };
        if username.len() > 32 || token.len() > 43 || new_password.len() > 512 {
            server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldLength, None);
            return Ok(());
        }
        let lower_user = username.trim().to_ascii_lowercase();
        if !server.rate_limiter.allow("password-reset-ip", &conn.peer, 6, 600_000)
            || !server.rate_limiter.allow("password-reset-name", &lower_user, 5, 600_000)
            || !server.rate_limiter.allow("password-reset-global", "all", 120, 600_000)
        {
            server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
            return Ok(());
        }
        let _permit = server
            .auth_gate
            .acquire()
            .await
            .ok_or_else(|| AccountError::coded("server_busy", "认证服务繁忙，请稍后重试"))?;
        let req_acct = if hs.scope == HandshakeScope::ClientKey {
            hs.account_id.as_deref()
        } else {
            None
        };
        let acct_id = server
            .account_store
            .reset_password(username, token, new_password, req_acct, now_ms)
            .await?;
        server.invalidate_sessions(Some(&acct_id), None, None, false);
        server.audit("password_reset_completed", &conn.peer);
        conn.handle.send_frame(&ServerFrame::AccountPasswordResetCompleted {
            request_id: rid.to_string(),
        });
        conn.handle.close(1000, "password reset completed");
        return Ok(());
    }

    // Auth rate limit for register / login / session
    let maybe_username = match frame {
        ClientFrame::AccountRegister { username, .. } | ClientFrame::AccountLogin { username, .. } => {
            Some(username.trim().to_ascii_lowercase())
        }
        _ => None,
    };
    if !server.rate_limiter.allow("auth-ip", &conn.peer, cfg.max_auth_per_minute, 60_000)
        || !server.rate_limiter.allow("auth-global", "all", 120, 60_000)
        || maybe_username
            .as_deref()
            .filter(|u| !u.is_empty())
            .is_some_and(|u| !server.rate_limiter.allow("auth-name", u, 10, 60_000))
    {
        server.send_error(&conn.handle, false, req_id, ErrorCode::RateLimited, None);
        return Ok(());
    }

    let client_ver = conn.client_label.as_deref().unwrap_or("");
    let (auth_res, device_name): (AuthenticatedSession, Option<&str>) = match frame {
        ClientFrame::AccountRegister { username, password, device_name, invite_code } => {
            if hs.scope == HandshakeScope::ClientKey {
                server.send_error(
                    &conn.handle,
                    false,
                    req_id,
                    ErrorCode::ClientKeyCannotRegister,
                    Some("个人接入凭据不可用于注册新账号"),
                );
                return Ok(());
            }
            if !cfg.registration_enabled {
                server.send_error(&conn.handle, false, req_id, ErrorCode::RegistrationDisabled, None);
                return Ok(());
            }
            if invite_code.as_ref().is_some_and(|c| c.len() > 64) {
                server.send_error(&conn.handle, false, req_id, ErrorCode::InvalidFieldLength, None);
                return Ok(());
            }
            let is_onboarding = hs.scope == HandshakeScope::InviteOnboarding;
            let needs_invite = is_onboarding
                || cfg.registration_mode == RegistrationMode::InviteOnly
                || invite_code.as_deref().is_some_and(|c| !c.trim().is_empty());

            let _permit = server
                .auth_gate
                .acquire()
                .await
                .ok_or_else(|| AccountError::coded("server_busy", "认证服务繁忙，请稍后重试"))?;

            if needs_invite {
                if !server.rate_limiter.allow("invite-registration", &conn.peer, 30, 600_000) {
                    server.send_error(&conn.handle, false, req_id, ErrorCode::RateLimited, None);
                    return Ok(());
                }
                let res = server
                    .account_store
                    .register_with_invite(
                        InviteRegisterInput {
                            username,
                            password,
                            invite_code: invite_code.as_deref().unwrap_or(""),
                            required_invite_id: if is_onboarding {
                                hs.invite_id.as_deref()
                            } else {
                                None
                            },
                            device_name: device_name.as_deref().unwrap_or(""),
                            client_version: client_ver,
                        },
                        now_ms,
                    )
                    .await?;
                server.audit("invite_redeemed", &conn.peer);
                (res, device_name.as_deref())
            } else {
                let trimmed = username.trim();
                let pw_chars = password.chars().count();
                if validate_username(trimmed).is_some()
                    && (10..=128).contains(&pw_chars)
                    && password.len() <= 512
                    && !server.rate_limiter.allow("registration", &conn.peer, 10, 3_600_000)
                {
                    server.send_error(&conn.handle, false, req_id, ErrorCode::RateLimited, None);
                    return Ok(());
                }
                let res = server
                    .account_store
                    .register(
                        username,
                        password,
                        device_name.as_deref().unwrap_or(""),
                        client_ver,
                        now_ms,
                    )
                    .await?;
                (res, device_name.as_deref())
            }
        }
        ClientFrame::AccountLogin { username, password, device_name } => {
            let _permit = server
                .auth_gate
                .acquire()
                .await
                .ok_or_else(|| AccountError::coded("server_busy", "认证服务繁忙，请稍后重试"))?;
            let is_onboarding = hs.scope == HandshakeScope::InviteOnboarding;
            let req_acct = if hs.scope == HandshakeScope::ClientKey {
                hs.account_id.as_deref()
            } else {
                None
            };
            let res = server
                .account_store
                .login(
                    username,
                    password,
                    device_name.as_deref().unwrap_or(""),
                    client_ver,
                    req_acct,
                    if is_onboarding { hs.invite_id.as_deref() } else { None },
                    now_ms,
                )
                .await?;
            if is_onboarding {
                server.audit("onboarding_login_completed", &conn.peer);
            }
            (res, device_name.as_deref())
        }
        ClientFrame::AccountSession { token, device_name } => {
            if hs.scope == HandshakeScope::InviteOnboarding {
                server.send_error(
                    &conn.handle,
                    false,
                    req_id,
                    ErrorCode::OnboardingRegisterOnly,
                    Some("临时接入码仅可用于登录已有账号或注册新账号"),
                );
                return Ok(());
            }
            if !conn.handle.is_open() {
                return Ok(());
            }
            let req_acct = if hs.scope == HandshakeScope::ClientKey {
                hs.account_id.as_deref()
            } else {
                None
            };
            let res = server
                .account_store
                .resume_session(token, device_name.as_deref(), client_ver, req_acct, now_ms)
                .await?;
            (res, device_name.as_deref())
        }
        _ => return Ok(()),
    };

    if set_authenticated(server, conn, &auth_res, req_id, device_name).await {
        if hs.scope == HandshakeScope::InviteOnboarding {
            *conn.handshake.lock().unwrap_or_else(|e| e.into_inner()) = HandshakeAuth {
                scope: HandshakeScope::ClientKey,
                access_version: server.access_key_snapshot().version,
                key_id: None,
                account_id: Some(auth_res.account.id.clone()),
                invite_id: None,
                expires_at: None,
                ttl_seconds: None,
            };
        }
        let auth_method = match frame {
            ClientFrame::AccountRegister { .. } => "注册",
            ClientFrame::AccountLogin { .. } => "密码登录",
            ClientFrame::AccountSession { .. } => "会话恢复",
            _ => "认证",
        };
        let role_label = if server.is_admin_account(&auth_res.account.id) {
            "admin"
        } else {
            "user"
        };
        let qq_part = if auth_res.account.qq_user_id.is_empty() {
            String::new()
        } else {
            format!(" · QQ={}", auth_res.account.qq_user_id)
        };
        let dev_label = device_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        let client_label = conn.client_label.as_deref().unwrap_or("unknown");
        let online_conns = server.connections.len();
        let online_accts = server.online_account_ids().len();
        let login_ctx = LogContext::new("mobile", &conn.peer, "");
        run_with_log_context(login_ctx, async {
            info!(
                "• 登录成功 | {}({})[{}] · {} · 设备={} · 方式={} · 协议=v3 · conn=#{} · 会话=#{}{} · 在线={}连接/{}账号",
                auth_res.account.username,
                format_short_id(&auth_res.account.id, 8),
                role_label,
                client_label,
                dev_label,
                auth_method,
                conn.conn_id,
                format_short_id(&auth_res.session_id, 8),
                qq_part,
                online_conns,
                online_accts,
            );
        })
        .await;
        let mut login_ev = an0_storage::NewSystemEvent::new(
            an0_storage::EventCategory::Auth,
            an0_storage::EventSeverity::Info,
            "mobile_ws",
            format!(
                "{}({role_label}) {auth_method}成功 · IP={} · 设备={dev_label} · {client_label}",
                auth_res.account.username, conn.peer
            ),
        )
        .with_payload(serde_json::json!({
            "account_id": auth_res.account.id,
            "username": auth_res.account.username,
            "role": role_label,
            "method": auth_method,
            "peer": conn.peer,
            "device": dev_label,
            "client": client_label,
        }));
        if matches!(frame, ClientFrame::AccountSession { .. }) {
            login_ev = login_ev
                .with_dedup_key(format!("auth:resume:{}:{}", auth_res.account.id, conn.peer));
        }
        server.emit_system_event(login_ev);
        send_auth_reply(server, conn, req_id, &auth_res);
    }

    Ok(())
}

pub async fn handle_account_frame(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    frame: ClientFrame,
) -> Result<(), AccountError> {
    let now_ms = Utc::now().timestamp_millis();

    match frame {
        ClientFrame::AccountInfo {} => {
            conn.handle.send_frame(&ServerFrame::AccountInfo {
                request_id: req_id.map(ToString::to_string),
                account: server.account_summary(&session.account),
                memory: server.memory_summary(&session.account),
            });
        }
        ClientFrame::AccountSessions {} => {
            let list = server
                .account_store
                .list_sessions(&session.account.id, now_ms)
                .await?;
            let items = list
                .into_iter()
                .map(|s| SessionInfo {
                    id: s.session_id.clone(),
                    kind: Some(if s.session_kind == "backup" {
                        SessionKind::Backup
                    } else {
                        SessionKind::Device
                    }),
                    token: None,
                    device_name: Some(s.device_name),
                    created_at: Some(s.created_at),
                    expires_at: s.expires_at,
                    never_expires: Some(s.never_expires),
                    current: Some(s.session_id == session.session_id),
                })
                .collect();
            conn.handle.send_frame(&ServerFrame::AccountSessions {
                request_id: req_id.map(ToString::to_string),
                sessions: items,
            });
        }
        ClientFrame::AccountBackupSession { device_name, ttl_days, never_expires } => {
            let Some(rid) = req_id else {
                server.send_error(&conn.handle, false, None, ErrorCode::RequestIdRequired, None);
                return Ok(());
            };
            if device_name.as_ref().is_some_and(|d| d.len() > 80) {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::InvalidFieldLength, None);
                return Ok(());
            }
            if never_expires == Some(true) && ttl_days.is_some() {
                server.send_error(
                    &conn.handle,
                    false,
                    Some(rid),
                    ErrorCode::InvalidBackupTtl,
                    Some("长期有效与指定天数不能同时设置"),
                );
                return Ok(());
            }
            if ttl_days.is_some_and(|d| !(1..=365).contains(&d)) {
                server.send_error(
                    &conn.handle,
                    false,
                    Some(rid),
                    ErrorCode::InvalidBackupTtl,
                    Some("备份令牌有效期须为 1–365 天或选择长期有效"),
                );
                return Ok(());
            }
            if !server.rate_limiter.allow("backup-session-account", &session.account.id, 5, 600_000)
                || !server.rate_limiter.allow("backup-session-ip", &conn.peer, 10, 600_000)
            {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let issued = server
                .account_store
                .create_backup_session(
                    &session.account.id,
                    BackupSessionOptions {
                        device_name,
                        ttl_days,
                        never_expires: never_expires.unwrap_or(false),
                    },
                    now_ms,
                )
                .await?;
            server.audit("backup_session_issued", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AccountBackupSession {
                request_id: Some(rid.to_string()),
                account: server.account_summary(&issued.account),
                session: SessionInfo {
                    id: issued.session_id,
                    kind: Some(SessionKind::Backup),
                    token: Some(issued.token),
                    device_name: None,
                    created_at: None,
                    expires_at: issued.expires_at,
                    never_expires: Some(issued.never_expires),
                    current: None,
                },
            });
        }
        ClientFrame::AccountRevokeBackupSessions {} => {
            let ids = server
                .account_store
                .revoke_all_backup_sessions(&session.account.id, now_ms)
                .await?;
            server.audit("backup_sessions_revoked", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AccountBackupSessionsRevoked {
                request_id: req_id.map(ToString::to_string),
                revoked_count: ids.len(),
                session_ids: ids.clone(),
            });
            for sid in &ids {
                server.invalidate_sessions(None, Some(sid), None, false);
            }
        }
        ClientFrame::AccountRevokeSession { session_id } => {
            if session_id.is_empty() || session_id.len() > 64 {
                server.send_error(&conn.handle, false, req_id, ErrorCode::InvalidSessionId, None);
                return Ok(());
            }
            let revoked = server
                .account_store
                .revoke_session(&session.account.id, &session_id, now_ms)
                .await?;
            if !revoked {
                server.send_error(&conn.handle, false, req_id, ErrorCode::SessionNotFound, None);
                return Ok(());
            }
            conn.handle.send_frame(&ServerFrame::AccountSessionRevoked {
                request_id: req_id.map(ToString::to_string),
                session_id: session_id.clone(),
            });
            server.invalidate_sessions(None, Some(&session_id), None, false);
        }
        ClientFrame::AccountLogout {} => {
            server
                .account_store
                .logout(&session.session_id, session.token_version, now_ms)
                .await?;
            conn.handle.send_frame(&ServerFrame::AccountLoggedOut {
                request_id: req_id.map(ToString::to_string),
            });
            server.invalidate_sessions(None, Some(&session.session_id), Some(&conn.conn_id), false);
            conn.handle.close(1000, "logged out");
        }
        ClientFrame::AccountBindQq { qq, token } => {
            if !server.rate_limiter.allow("binding-account", &session.account.id, 5, 60_000)
                || !server.rate_limiter.allow("binding-ip", &conn.peer, 10, 60_000)
            {
                server.send_error(&conn.handle, false, req_id, ErrorCode::RateLimited, None);
                return Ok(());
            }
            let updated = server
                .account_store
                .bind_qq_with_token(&session.account.id, &qq, &token, now_ms)
                .await?;
            {
                let mut sg = conn.session.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut s) = *sg {
                    s.account = updated.clone();
                }
            }
            server.notify_account_bound(&updated, Some(&conn.conn_id));
            conn.handle.send_frame(&ServerFrame::AccountBound {
                request_id: req_id.map(ToString::to_string),
                account: server.account_summary(&updated),
                memory: server.memory_summary(&updated),
            });
        }
        ClientFrame::AccountQqBindChallenge { qq } => {
            let Some(rid) = req_id else {
                server.send_error(&conn.handle, false, None, ErrorCode::RequestIdRequired, None);
                return Ok(());
            };
            if !server.rate_limiter.allow("binding-account", &session.account.id, 5, 60_000)
                || !server.rate_limiter.allow("binding-ip", &conn.peer, 10, 60_000)
            {
                server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
                return Ok(());
            }
            let trimmed_qq = qq.trim();
            let (code, expires_at) = server
                .account_store
                .create_qq_bind_challenge(&session.account.id, trimmed_qq, now_ms)
                .await?;
            let command = format!("#an0绑定 {} {code}", session.account.username);
            conn.handle.send_frame(&ServerFrame::AccountQqBindChallenge {
                request_id: Some(rid.to_string()),
                qq: trimmed_qq.to_string(),
                username: session.account.username.clone(),
                code,
                command,
                expires_at,
                ttl_seconds: ((expires_at - now_ms).max(0) / 1000) as u64,
            });
        }
        ClientFrame::AccountRename { username } => {
            let Some(rid) = req_id else {
                server.send_error(&conn.handle, false, None, ErrorCode::RequestIdRequired, None);
                return Ok(());
            };
            let Some(candidate) = validate_username(&username) else {
                server.send_error(
                    &conn.handle,
                    false,
                    Some(rid),
                    ErrorCode::InvalidUsername,
                    Some("用户名须为 3-32 位字母、数字或 ._-"),
                );
                return Ok(());
            };
            if candidate == session.account.username {
                server.send_error(
                    &conn.handle,
                    false,
                    Some(rid),
                    ErrorCode::UsernameUnchanged,
                    Some("新用户名与当前用户名相同"),
                );
                return Ok(());
            }
            if !server.rate_limiter.allow("account-rename-attempt", &session.account.id, 15, 600_000)
                || server.rate_limiter.is_limited("account-rename-success", &session.account.id, 3)
            {
                server.send_error(
                    &conn.handle,
                    false,
                    Some(rid),
                    ErrorCode::RateLimited,
                    Some("修改用户名过于频繁，请 10 分钟后再试"),
                );
                return Ok(());
            }
            let (updated, prev) = server
                .account_store
                .rename_account(&session.account.id, &candidate)
                .await?;
            server.rate_limiter.allow("account-rename-success", &session.account.id, 3, 600_000);
            {
                let mut sg = conn.session.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut s) = *sg {
                    s.account = updated.clone();
                }
            }
            server.notify_account_profile_updated(&updated, Some(&conn.conn_id));
            server.audit("account_renamed", &conn.peer);
            conn.handle.send_frame(&ServerFrame::AccountRenamed {
                request_id: Some(rid.to_string()),
                account: server.account_summary(&updated),
                previous_username: prev,
            });
        }
        ClientFrame::AccountChangePassword { current_password, new_password } => {
            if current_password.len() > 512 || new_password.len() > 512 {
                server.send_error(
                    &conn.handle,
                    false,
                    req_id,
                    ErrorCode::InvalidPassword,
                    Some("密码须为 10-128 个字符，最多 512 字节"),
                );
                return Ok(());
            }
            if !server.rate_limiter.allow("password-change", &session.account.id, 5, 600_000) {
                server.send_error(
                    &conn.handle,
                    false,
                    req_id,
                    ErrorCode::RateLimited,
                    Some("修改密码过于频繁，请稍后再试"),
                );
                return Ok(());
            }
            let _permit = server
                .auth_gate
                .acquire()
                .await
                .ok_or_else(|| AccountError::coded("server_busy", "认证服务繁忙，请稍后重试"))?;
            let dev = conn.device_name.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let res = server
                .account_store
                .change_password(
                    &session.account.id,
                    &current_password,
                    &new_password,
                    &dev,
                    now_ms,
                )
                .await?;
            server.invalidate_sessions(Some(&session.account.id), None, Some(&conn.conn_id), false);
            server.audit("password_changed", &conn.peer);
            if set_authenticated(server, conn, &res, req_id, Some(&dev)).await {
                send_auth_reply(server, conn, req_id, &res);
            }
        }
        _ => {}
    }

    Ok(())
}
