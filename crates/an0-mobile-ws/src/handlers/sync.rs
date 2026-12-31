use std::sync::Arc;

use an0_protocol::{
    ClientFrame, ErrorCode, MAX_SYNC_DRAFT_TEXT_CHARS, ProgressAction, ServerFrame,
};

use crate::state::{ConnSession, ConnState, ServerInner};
use crate::task_hub::DraftPatch;

pub fn handle_sync_frame(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    frame: ClientFrame,
) {
    match frame {
        ClientFrame::SyncTasksList {} => {
            let tasks = server.task_hub.list_account_tasks(&session.account.id, None);
            conn.handle.send_frame(&ServerFrame::SyncTasksSnapshot {
                request_id: req_id.map(ToString::to_string),
                tasks,
            });
        }
        ClientFrame::SyncTaskSubscribe { target_request_id } => {
            let target = target_request_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(tid) = target
                && server
                    .task_hub
                    .find_task_for_account(&session.account.id, tid)
                    .is_none()
            {
                server.send_error(
                    &conn.handle,
                    false,
                    req_id,
                    ErrorCode::RequestNotFound,
                    Some("目标任务不存在或不属于当前账号"),
                );
                return;
            }
            server
                .task_hub
                .subscribe(&session.account.id, &conn.conn_id, target);
            let tasks = server
                .task_hub
                .list_account_tasks(&session.account.id, target);
            conn.handle.send_frame(&ServerFrame::SyncTaskSubscribed {
                request_id: req_id.map(ToString::to_string),
                target_request_id: target.map(ToString::to_string),
                tasks: tasks.clone(),
            });

            // Catch up newly joined device with live process steps & open approval prompts
            for t in &tasks {
                if !t.steps.is_empty() {
                    conn.handle.send_frame(&ServerFrame::ChatProgress {
                        request_id: t.request_id.clone(),
                        action: ProgressAction::Snapshot,
                        step: None,
                        steps: Some(t.steps.clone()),
                    });
                }
                for apr in &t.pending_approvals {
                    conn.handle.send_frame(&ServerFrame::ChatApprovalRequired {
                        request_id: apr.request_id.clone(),
                        approval_id: apr.approval_id.clone(),
                        tool: apr.tool.clone(),
                        title: apr.title.clone(),
                        risk: apr.risk.clone(),
                        reason: apr.reason.clone(),
                        preview: apr.preview.clone(),
                        cwd: apr.cwd.clone(),
                        expires_at: apr.expires_at,
                        timeout_ms: apr.timeout_ms,
                    });
                }
            }
        }
        ClientFrame::SyncTaskUnsubscribe { target_request_id } => {
            let target = target_request_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            server
                .task_hub
                .unsubscribe(&session.account.id, &conn.conn_id, target);
            conn.handle.send_frame(&ServerFrame::SyncTaskUnsubscribed {
                request_id: req_id.map(ToString::to_string),
                target_request_id: target.map(ToString::to_string),
            });
        }
        ClientFrame::SyncDraftGet {} => {
            let draft = server.task_hub.get_draft(&session.account.id);
            conn.handle.send_frame(&ServerFrame::SyncDraftState {
                request_id: req_id.map(ToString::to_string),
                draft,
            });
        }
        ClientFrame::SyncDraftUpdate {
            text,
            cursor_pos,
            model_group,
            allow_draw,
            draw_only,
            draw_preset,
            clear,
        } => {
            if !server
                .rate_limiter
                .allow("sync-draft-account", &session.account.id, 120, 60_000)
            {
                server.send_error(&conn.handle, false, req_id, ErrorCode::RateLimited, None);
                return;
            }
            if text
                .as_ref()
                .is_some_and(|t| t.chars().count() > MAX_SYNC_DRAFT_TEXT_CHARS)
            {
                server.send_error(
                    &conn.handle,
                    false,
                    req_id,
                    ErrorCode::MessageTooLong,
                    Some("草稿文本长度超过上限"),
                );
                return;
            }
            if draw_preset.as_ref().is_some_and(|p| p.chars().count() > 64)
                || model_group.as_ref().is_some_and(|m| m.chars().count() > 32)
            {
                server.send_error(
                    &conn.handle,
                    false,
                    req_id,
                    ErrorCode::InvalidFieldLength,
                    None,
                );
                return;
            }
            let dev_name = {
                let d = conn.device_name.lock().unwrap_or_else(|e| e.into_inner());
                if d.trim().is_empty() {
                    conn.client_label
                        .clone()
                        .unwrap_or_else(|| format!("conn:{}", conn.conn_id))
                } else {
                    d.clone()
                }
            };
            let draft = server.task_hub.update_draft(
                &session.account.id,
                &dev_name,
                DraftPatch {
                    text,
                    cursor_pos,
                    model_group,
                    allow_draw,
                    draw_only,
                    draw_preset,
                    clear: clear.unwrap_or(false),
                },
            );
            conn.handle.send_frame(&ServerFrame::SyncDraftState {
                request_id: req_id.map(ToString::to_string),
                draft: draft.clone(),
            });

            // Fan out draft change to all OTHER subscribed connections of the same account
            let peers = server
                .task_hub
                .account_subscriber_conn_ids(&session.account.id, Some(&conn.conn_id));
            let notify_frame = ServerFrame::SyncDraftChanged { draft };
            for peer_cid in peers {
                if let Some(entry) = server.connections.get(&peer_cid) {
                    let st = entry.value();
                    if st.handle.is_open()
                        && st
                            .session_snapshot()
                            .is_some_and(|s| s.account.id == session.account.id)
                    {
                        st.handle.send_frame(&notify_frame);
                    }
                }
            }
        }
        _ => {}
    }
}
