use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use an0_protocol::{ActiveTaskSummary, PendingApprovalSnapshot, SyncDraftState};
use chrono::Utc;
use tokio::sync::oneshot;

use crate::state::{ActiveTask, TaskPhase};

pub struct HubPendingApproval {
    pub approval_id: String,
    pub request_id: String,
    pub account_id: String,
    pub origin_conn_id: String,
    pub tool: String,
    pub title: String,
    pub risk: String,
    pub reason: String,
    pub preview: String,
    pub cwd: Option<String>,
    pub expires_at: i64,
    pub timeout_ms: u64,
    pub decision_tx: Option<oneshot::Sender<String>>,
}

impl HubPendingApproval {
    pub fn snapshot(&self) -> PendingApprovalSnapshot {
        PendingApprovalSnapshot {
            approval_id: self.approval_id.clone(),
            request_id: self.request_id.clone(),
            tool: self.tool.clone(),
            title: self.title.clone(),
            risk: self.risk.clone(),
            reason: self.reason.clone(),
            preview: self.preview.clone(),
            cwd: self.cwd.clone(),
            expires_at: self.expires_at,
            timeout_ms: self.timeout_ms,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DraftPatch {
    pub text: Option<String>,
    pub cursor_pos: Option<u64>,
    pub model_group: Option<String>,
    pub allow_draw: Option<bool>,
    pub draw_only: Option<bool>,
    pub draw_preset: Option<String>,
    pub clear: bool,
}

/// Multi-device real-time coordination hub (WS v4 progressive enhancement).
///
/// Design invariants:
/// - 100% opt-in: legacy v3 clients that never send `sync.*` frames receive zero extra frames.
/// - Strict per-`account_id` isolation: a connection may only subscribe to tasks, drafts, and
///   interactive approvals belonging to its own authenticated `account_id`.
/// - First-decision-wins atomic resolution for cross-device admin approvals.
#[derive(Default)]
pub struct TaskHub {
    active_tasks: Mutex<HashMap<String, Arc<ActiveTask>>>,
    account_subscribers: Mutex<HashMap<String, HashSet<String>>>,
    task_subscribers: Mutex<HashMap<String, HashSet<String>>>,
    pending_approvals: Mutex<HashMap<String, HubPendingApproval>>,
    drafts: Mutex<HashMap<String, SyncDraftState>>,
}

impl TaskHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_task(&self, task: Arc<ActiveTask>) {
        self.active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task.request_id.clone(), task);
    }

    pub fn unregister_task(&self, request_id: &str) {
        self.active_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(request_id);
        self.task_subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(request_id);
        self.cancel_approvals_for_request(request_id, "cancelled");
    }

    pub fn find_task_for_account(&self, account_id: &str, request_id: &str) -> Option<Arc<ActiveTask>> {
        let tasks = self.active_tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks
            .get(request_id)
            .filter(|t| t.account_id == account_id)
            .cloned()
    }

    pub fn subscribe(&self, account_id: &str, conn_id: &str, target_request_id: Option<&str>) {
        match target_request_id {
            Some(rid) if !rid.trim().is_empty() => {
                self.task_subscribers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(rid.trim().to_string())
                    .or_default()
                    .insert(conn_id.to_string());
            }
            _ => {
                self.account_subscribers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(account_id.to_string())
                    .or_default()
                    .insert(conn_id.to_string());
            }
        }
    }

    pub fn unsubscribe(&self, account_id: &str, conn_id: &str, target_request_id: Option<&str>) {
        match target_request_id {
            Some(rid) if !rid.trim().is_empty() => {
                let mut map = self.task_subscribers.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(set) = map.get_mut(rid.trim()) {
                    set.remove(conn_id);
                    if set.is_empty() {
                        map.remove(rid.trim());
                    }
                }
            }
            _ => {
                let mut map = self.account_subscribers.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(set) = map.get_mut(account_id) {
                    set.remove(conn_id);
                    if set.is_empty() {
                        map.remove(account_id);
                    }
                }
                let mut tmap = self.task_subscribers.lock().unwrap_or_else(|e| e.into_inner());
                tmap.retain(|_, set| {
                    set.remove(conn_id);
                    !set.is_empty()
                });
            }
        }
    }

    pub fn remove_connection(&self, conn_id: &str) {
        {
            let mut map = self.account_subscribers.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, set| {
                set.remove(conn_id);
                !set.is_empty()
            });
        }
        {
            let mut map = self.task_subscribers.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, set| {
                set.remove(conn_id);
                !set.is_empty()
            });
        }
    }

    /// Returns all subscribed connection IDs for `(account_id, request_id)` excluding `exclude_conn_id`.
    pub fn subscriber_conn_ids(
        &self,
        account_id: &str,
        request_id: &str,
        exclude_conn_id: Option<&str>,
    ) -> Vec<String> {
        let mut out = HashSet::new();
        if let Some(set) = self
            .account_subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account_id)
        {
            for cid in set {
                out.insert(cid.clone());
            }
        }
        if let Some(set) = self
            .task_subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(request_id)
        {
            for cid in set {
                out.insert(cid.clone());
            }
        }
        if let Some(ex) = exclude_conn_id {
            out.remove(ex);
        }
        out.into_iter().collect()
    }

    /// Returns all connections subscribed at the account level, excluding `exclude_conn_id`.
    pub fn account_subscriber_conn_ids(
        &self,
        account_id: &str,
        exclude_conn_id: Option<&str>,
    ) -> Vec<String> {
        let map = self.account_subscribers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(set) = map.get(account_id) else {
            return Vec::new();
        };
        set.iter()
            .filter(|cid| exclude_conn_id != Some(cid.as_str()))
            .cloned()
            .collect()
    }

    pub fn list_account_tasks(
        &self,
        account_id: &str,
        target_request_id: Option<&str>,
    ) -> Vec<ActiveTaskSummary> {
        let tasks: Vec<Arc<ActiveTask>> = {
            let map = self.active_tasks.lock().unwrap_or_else(|e| e.into_inner());
            map.values()
                .filter(|t| {
                    t.account_id == account_id
                        && !t.cancel.is_cancelled()
                        && target_request_id.is_none_or(|rid| t.request_id == rid)
                })
                .cloned()
                .collect()
        };
        let approvals_by_req: HashMap<String, Vec<PendingApprovalSnapshot>> = {
            let amap = self.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
            let mut grouped: HashMap<String, Vec<PendingApprovalSnapshot>> = HashMap::new();
            for entry in amap.values() {
                if entry.account_id == account_id {
                    grouped
                        .entry(entry.request_id.clone())
                        .or_default()
                        .push(entry.snapshot());
                }
            }
            grouped
        };
        let mut out = Vec::with_capacity(tasks.len());
        for task in tasks {
            let steps = task.steps_snapshot();
            let phase = match task.phase() {
                TaskPhase::Generating => "generating",
                TaskPhase::Committing => "committing",
            };
            out.push(ActiveTaskSummary {
                request_id: task.request_id.clone(),
                origin_device: task.origin_device.clone(),
                phase: phase.to_string(),
                model_group: task.model_group.as_str().to_string(),
                draw_only: task.draw_only,
                detached: task.detached.load(std::sync::atomic::Ordering::Acquire),
                started_at: task.started_at_ms,
                step_count: steps.len(),
                steps,
                pending_approvals: approvals_by_req
                    .get(&task.request_id)
                    .cloned()
                    .unwrap_or_default(),
            });
        }
        out.sort_by(|a, b| a.request_id.cmp(&b.request_id));
        out
    }

    pub fn register_approval(&self, entry: HubPendingApproval) {
        self.pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(entry.approval_id.clone(), entry);
    }

    pub fn remove_approval(&self, approval_id: &str) -> Option<HubPendingApproval> {
        self.pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(approval_id)
    }

    /// Atomically resolves an approval for `account_id` (first decision wins across all devices).
    /// Returns `(request_id, Some(decision_tx))` on success.
    pub fn resolve_approval(
        &self,
        account_id: &str,
        approval_id: &str,
    ) -> Option<(String, Option<oneshot::Sender<String>>)> {
        let mut map = self.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
        let matches = map
            .get(approval_id)
            .is_some_and(|p| p.account_id == account_id);
        if !matches {
            return None;
        }
        let mut entry = map.remove(approval_id)?;
        Some((entry.request_id, entry.decision_tx.take()))
    }

    pub fn cancel_approvals_for_request(&self, request_id: &str, reason: &str) {
        let removed: Vec<HubPendingApproval> = {
            let mut map = self.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, p)| p.request_id == request_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for mut p in removed {
            if let Some(tx) = p.decision_tx.take() {
                let _ = tx.send(reason.to_string());
            }
        }
    }

    pub fn cancel_approvals_for_account(&self, account_id: &str, reason: &str) {
        let removed: Vec<HubPendingApproval> = {
            let mut map = self.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, p)| p.account_id == account_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for mut p in removed {
            if let Some(tx) = p.decision_tx.take() {
                let _ = tx.send(reason.to_string());
            }
        }
    }

    /// Cancels any pending approval that no longer has ANY live recipient connection
    /// (neither its originating socket nor any subscribed device of the same account).
    pub fn cancel_orphaned_approvals(
        &self,
        closing_conn_id: &str,
        reason: &str,
        is_conn_live_for_account: impl Fn(&str, &str) -> bool,
    ) {
        let removed: Vec<HubPendingApproval> = {
            let mut map = self.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, p)| {
                    let origin_live = !p.origin_conn_id.is_empty()
                        && p.origin_conn_id != closing_conn_id
                        && is_conn_live_for_account(&p.origin_conn_id, &p.account_id);
                    if origin_live {
                        return false;
                    }
                    let subs = self.subscriber_conn_ids(
                        &p.account_id,
                        &p.request_id,
                        Some(closing_conn_id),
                    );
                    !subs
                        .iter()
                        .any(|cid| is_conn_live_for_account(cid, &p.account_id))
                })
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for mut p in removed {
            if let Some(tx) = p.decision_tx.take() {
                let _ = tx.send(reason.to_string());
            }
        }
    }

    pub fn get_draft(&self, account_id: &str) -> Option<SyncDraftState> {
        self.drafts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account_id)
            .cloned()
    }

    pub fn update_draft(
        &self,
        account_id: &str,
        device_name: &str,
        patch: DraftPatch,
    ) -> Option<SyncDraftState> {
        let mut map = self.drafts.lock().unwrap_or_else(|e| e.into_inner());
        if patch.clear {
            map.remove(account_id);
            return None;
        }
        let now = Utc::now().timestamp_millis();
        let prev = map.get(account_id).cloned();
        let next_rev = prev.as_ref().map(|d| d.revision.saturating_add(1)).unwrap_or(1);
        let state = SyncDraftState {
            text: patch
                .text
                .unwrap_or_else(|| prev.as_ref().map(|d| d.text.clone()).unwrap_or_default()),
            cursor_pos: patch.cursor_pos.or_else(|| prev.as_ref().and_then(|d| d.cursor_pos)),
            model_group: patch
                .model_group
                .or_else(|| prev.as_ref().and_then(|d| d.model_group.clone())),
            allow_draw: patch
                .allow_draw
                .or_else(|| prev.as_ref().and_then(|d| d.allow_draw)),
            draw_only: patch
                .draw_only
                .or_else(|| prev.as_ref().and_then(|d| d.draw_only)),
            draw_preset: patch
                .draw_preset
                .or_else(|| prev.as_ref().and_then(|d| d.draw_preset.clone())),
            updated_by_device: device_name.to_string(),
            updated_at: now,
            revision: next_rev,
        };
        map.insert(account_id.to_string(), state.clone());
        Some(state)
    }

    pub fn clear_account_state(&self, account_id: &str) {
        self.drafts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id);
        self.cancel_approvals_for_account(account_id, "invalidated");
    }
}
