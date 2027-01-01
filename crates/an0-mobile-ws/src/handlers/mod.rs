pub mod admin;
pub mod auth;
pub mod chat;
pub mod history;
pub mod sync;
pub mod upload;
pub mod workspace_io;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use an0_protocol::{
    ClientFrame, ErrorCode, FrameParseError, InvalidateCode, ServerFrame, parse_client_frame,
};
use an0_storage::AccountError;
use chrono::Utc;

use crate::state::{ConnState, ServerInner};

pub fn map_account_error_code(code: &str) -> ErrorCode {
    match code {
        "authentication_failed" => ErrorCode::AuthenticationFailed,
        "session_expired" => ErrorCode::SessionExpired,
        "session_not_found" => ErrorCode::SessionNotFound,
        "invalid_session_id" => ErrorCode::InvalidSessionId,
        "registration_disabled" => ErrorCode::RegistrationDisabled,
        "invalid_invite_code" => ErrorCode::InvalidInviteCode,
        "username_taken" => ErrorCode::UsernameTaken,
        "username_unchanged" => ErrorCode::UsernameUnchanged,
        "invalid_username" => ErrorCode::InvalidUsername,
        "invalid_password" => ErrorCode::InvalidPassword,
        "invalid_current_password" => ErrorCode::InvalidCurrentPassword,
        "password_unchanged" => ErrorCode::PasswordUnchanged,
        "invalid_recovery_code" => ErrorCode::InvalidRecoveryCode,
        "invalid_backup_ttl" => ErrorCode::InvalidBackupTtl,
        "invalid_qq" => ErrorCode::InvalidQq,
        "invalid_pairing_token" => ErrorCode::InvalidPairingToken,
        "invalid_bind_challenge" => ErrorCode::InvalidBindChallenge,
        "already_bound" => ErrorCode::AlreadyBound,
        "qq_already_bound" => ErrorCode::QqAlreadyBound,
        "account_changed" => ErrorCode::AccountChanged,
        "rate_limited" => ErrorCode::RateLimited,
        "server_busy" => ErrorCode::ServerBusy,
        "account_daily_limit" => ErrorCode::AccountDailyLimit,
        "server_daily_limit" => ErrorCode::ServerDailyLimit,
        "invite_not_found" => ErrorCode::InviteNotFound,
        "invite_limit_reached" => ErrorCode::InviteLimitReached,
        "invite_used_protected" => ErrorCode::InviteUsedProtected,
        "invite_still_active" => ErrorCode::InviteStillActive,
        "account_not_found" => ErrorCode::AccountNotFound,
        "invalid_account_id" => ErrorCode::InvalidAccountId,
        "invalid_field_value" => ErrorCode::InvalidFieldValue,
        "invalid_field_length" => ErrorCode::InvalidFieldLength,
        "invalid_field_type" => ErrorCode::InvalidFieldType,
        "forbidden" => ErrorCode::Forbidden,
        _ => ErrorCode::InternalError,
    }
}

pub fn handle_account_error(
    server: &ServerInner,
    conn: &ConnState,
    is_chat: bool,
    request_id: Option<&str>,
    err: &AccountError,
) {
    let raw_code = err.code();
    let code = map_account_error_code(raw_code);
    let msg = match err {
        AccountError::Coded { message, .. } => Some(message.as_str()),
        _ => Some("请求处理失败，请稍后重试"),
    };
    server.send_error(&conn.handle, is_chat, request_id, code, msg);

    match code {
        ErrorCode::AuthenticationFailed => {
            server.audit("authentication_failed", &conn.peer);
            let count = conn.failed_auth.fetch_add(1, Ordering::AcqRel) + 1;
            if count >= 3 {
                conn.handle.close(1008, "authentication failed");
            }
        }
        ErrorCode::InvalidCurrentPassword => {
            server.audit("invalid_current_password", &conn.peer);
        }
        ErrorCode::InvalidInviteCode => {
            server.audit("invalid_invite_code", &conn.peer);
            let count = conn.failed_auth.fetch_add(1, Ordering::AcqRel) + 1;
            if count >= 5 {
                conn.handle.close(1008, "invalid invite code");
            }
        }
        ErrorCode::SessionExpired => {
            server.invalidate_conn(conn, InvalidateCode::SessionExpired);
        }
        _ => {}
    }
}

pub async fn dispatch_text_frame(server: &Arc<ServerInner>, conn: &Arc<ConnState>, raw: &str) {
    if server.stopping.load(Ordering::Acquire) || !conn.handle.is_open() {
        return;
    }
    conn.alive.store(true, Ordering::Release);
    conn.missed_pings.store(0, Ordering::Release);
    conn.last_activity
        .store(Utc::now().timestamp_millis(), Ordering::Release);

    let env = match parse_client_frame(raw) {
        Ok(e) => e,
        Err(FrameParseError::InvalidJson) => {
            server.send_error(&conn.handle, false, None, ErrorCode::InvalidJson, None);
            conn.handle.close(1007, "invalid JSON");
            return;
        }
        Err(err) => {
            server.send_error(
                &conn.handle,
                err.is_chat(),
                err.request_id(),
                err.error_code(),
                None,
            );
            return;
        }
    };

    let req_id = env.request_id.as_deref();
    let is_chat = env.frame.is_chat_namespace();

    // Unauthenticated & authenticated ping
    if let ClientFrame::Ping { id } = &env.frame {
        let safe_id = id.as_ref().map(|s| s.chars().take(64).collect());
        conn.handle.send_frame(&ServerFrame::Pong { id: safe_id });
        return;
    }

    // Pre-auth frames
    match &env.frame {
        ClientFrame::AccountPasswordReset { .. }
        | ClientFrame::AccountRegister { .. }
        | ClientFrame::AccountLogin { .. }
        | ClientFrame::AccountSession { .. } => {
            if let Err(err) = auth::handle_pre_auth(server, conn, req_id, &env.frame).await {
                handle_account_error(server, conn, false, req_id, &err);
            }
            return;
        }
        _ => {}
    }

    if conn.session_snapshot().is_none() {
        server.send_error(&conn.handle, is_chat, req_id, ErrorCode::AuthenticationRequired, None);
        return;
    }

    // Instant bypass for `chat.cancel` BEFORE DB session verification!
    if matches!(env.frame, ClientFrame::ChatCancel {}) {
        chat::handle_chat_cancel(server, conn, req_id);
        return;
    }

    let Some(session) = server.authorize_conn(conn).await else {
        return;
    };
    if !conn.handle.is_open() {
        return;
    }
    server.touch_last_seen(
        &session.account.id,
        false,
        conn.client_label.as_deref().unwrap_or(""),
    );

    let res: Result<(), AccountError> = match env.frame {
        ClientFrame::AccountInfo {}
        | ClientFrame::AccountSessions {}
        | ClientFrame::AccountBackupSession { .. }
        | ClientFrame::AccountRevokeBackupSessions {}
        | ClientFrame::AccountRevokeSession { .. }
        | ClientFrame::AccountLogout {}
        | ClientFrame::AccountBindQq { .. }
        | ClientFrame::AccountQqBindChallenge { .. }
        | ClientFrame::AccountRename { .. }
        | ClientFrame::AccountChangePassword { .. } => {
            auth::handle_account_frame(server, conn, &session, req_id, env.frame).await
        }
        ClientFrame::ChatImageUploadStart { images } => {
            upload::handle_upload_start(server, conn, &session, req_id, images);
            Ok(())
        }
        ClientFrame::ChatImageUploadChunk { upload_id, image_index, offset, data } => {
            upload::handle_upload_chunk(server, conn, &session, req_id, &upload_id, image_index, offset, &data);
            Ok(())
        }
        ClientFrame::ChatSend { .. } => {
            chat::handle_chat_send(server, conn, &session, req_id, env.frame).await
        }
        ClientFrame::ChatApprovalDecision { approval_id, decision } => {
            chat::handle_approval_decision(server, conn, &session, req_id, &approval_id, &decision);
            Ok(())
        }
        ClientFrame::ChatHistory { before_id, after_id, limit, scope } => {
            history::handle_history(server, conn, &session, req_id, before_id, after_id, limit, scope.as_deref()).await;
            Ok(())
        }
        ClientFrame::ChatHistorySearch { query, role, scope, before_id, limit } => {
            history::handle_history_search(
                server,
                conn,
                &session,
                req_id,
                &query,
                role.as_deref(),
                scope.as_deref(),
                before_id,
                limit,
            )
            .await;
            Ok(())
        }
        ClientFrame::ChatHistoryAround { target_id, scope, before, after } => {
            history::handle_history_around(
                server,
                conn,
                &session,
                req_id,
                target_id,
                scope.as_deref(),
                before,
                after,
            )
            .await;
            Ok(())
        }
        ClientFrame::ChatHistorySyncManifest { scope } => {
            history::handle_history_sync_manifest(server, conn, &session, req_id, scope.as_deref()).await;
            Ok(())
        }
        ClientFrame::ChatHistorySyncRange { start_id, end_id, after_id, limit, scope } => {
            history::handle_history_sync_range(
                server,
                conn,
                &session,
                req_id,
                start_id,
                end_id,
                after_id,
                limit,
                scope.as_deref(),
            )
            .await;
            Ok(())
        }
        ClientFrame::ChatMediaGet { media_id } => {
            history::handle_media_get(server, conn, &session, req_id, &media_id).await;
            Ok(())
        }
        ClientFrame::DrawPresets {}
        | ClientFrame::AdminDrawPresetUpsert { .. }
        | ClientFrame::AdminDrawPresetDelete { .. }
        | ClientFrame::ModelsGroupStatus { .. }
        | ClientFrame::AdminModelsTest { .. }
        | ClientFrame::AdminModelsTestCancel { .. }
        | ClientFrame::AdminEnrollmentRequest {}
        | ClientFrame::AdminEnrollmentConfirm { .. }
        | ClientFrame::AdminInviteList {}
        | ClientFrame::AdminInviteCreate { .. }
        | ClientFrame::AdminInviteRevoke { .. }
        | ClientFrame::AdminInviteDelete { .. }
        | ClientFrame::AdminInvitePruneExpired {}
        | ClientFrame::AdminInviteSetMode { .. }
        | ClientFrame::AdminAccountList {}
        | ClientFrame::AdminAccountBindQq { .. }
        | ClientFrame::AdminAccountUnbindQq { .. }
        | ClientFrame::AdminAccountRename { .. }
        | ClientFrame::AdminAccountDelete { .. }
        | ClientFrame::AdminEventsList { .. }
        | ClientFrame::AdminEventsAck { .. } => {
            admin::handle_admin_frame(server, conn, &session, req_id, env.frame).await
        }
        ClientFrame::SyncTasksList {}
        | ClientFrame::SyncTaskSubscribe { .. }
        | ClientFrame::SyncTaskUnsubscribe { .. }
        | ClientFrame::SyncDraftGet {}
        | ClientFrame::SyncDraftUpdate { .. } => {
            sync::handle_sync_frame(server, conn, &session, req_id, env.frame);
            Ok(())
        }
        ClientFrame::WorkspaceFileUploadStart { .. }
        | ClientFrame::WorkspaceFileUploadChunk { .. }
        | ClientFrame::WorkspaceFileList { .. }
        | ClientFrame::WorkspaceFileDownload { .. }
        | ClientFrame::WorkspaceFileDelete { .. } => {
            workspace_io::handle_workspace_io_frame(server, conn, &session, req_id, env.frame).await;
            Ok(())
        }
        ClientFrame::ChatQuestionAnswer { question_id, .. } => {
            // Progressive Stage D structured interaction frame: acknowledge safely if no active prompt matches.
            if let Some(rid) = req_id {
                conn.handle.send_frame(&ServerFrame::ChatQuestionResolved {
                    request_id: rid.to_string(),
                    question_id,
                    status: "resolved".to_string(),
                });
            }
            Ok(())
        }
        ClientFrame::ChatPlanDecision { plan_id, decision, .. } => {
            if let Some(rid) = req_id {
                conn.handle.send_frame(&ServerFrame::ChatPlanResolved {
                    request_id: rid.to_string(),
                    plan_id,
                    decision,
                });
            }
            Ok(())
        }
        ClientFrame::Ping { .. }
        | ClientFrame::AccountRegister { .. }
        | ClientFrame::AccountLogin { .. }
        | ClientFrame::AccountSession { .. }
        | ClientFrame::AccountPasswordReset { .. }
        | ClientFrame::ChatCancel {} => Ok(()),
    };

    if let Err(err) = res {
        handle_account_error(server, conn, is_chat, req_id, &err);
    }
}
