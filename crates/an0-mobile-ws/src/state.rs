use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use an0_agent::{AgentEngine, GoalManager, NativeAgentEngine};
use an0_config::{ConfigStore, DrawPreset, MobileWsConfig, ModelGroup, RegistrationMode};
use an0_llm::LlmBackend;
use an0_net::{WebFetchClient, WebSearchClient};
use an0_protocol::{
    AccountSummary, ErrorCode, InvalidateCode, MOBILE_BACKPRESSURE_TERMINATE_BYTES, MemorySummary,
    ProcessStep, ProcessTracer, ProgressAction, ServerFrame,
};
use an0_storage::{
    AccountRecord, AccountStore, An0Db, EventCategory, EventSeverity, HandshakeAuth,
    HandshakeScope, HistoryMediaStore, NewSystemEvent, ServerAccessKey, SystemEventBus,
};
use an0_tools::{JobRegistry, LspManager, ToolRegistry, TurnCheckpointStore};
use an0_vector::VectorMemoryEngine;
use chrono::Utc;
use dashmap::DashMap;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::rate_limit::{AuthConcurrencyGate, RateLimiter};
use crate::task_hub::TaskHub;

const MAX_RECENT_REQUESTS: usize = 4096;
const RECENT_REQUEST_TTL_MS: i64 = 30 * 60 * 1000;

#[derive(Debug, Clone)]
pub enum OutboundCommand {
    Frame(String),
    Ping,
    Pong(Vec<u8>),
    Close { code: u16, reason: String },
    Terminate,
}

/// Thread-safe handle to a live WebSocket connection with a 2 MiB write backpressure guard.
#[derive(Clone)]
pub struct ConnHandle {
    pub conn_id: String,
    tx: mpsc::UnboundedSender<OutboundCommand>,
    queued_bytes: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    terminate_token: CancellationToken,
}

impl ConnHandle {
    pub fn new(
        conn_id: String,
        tx: mpsc::UnboundedSender<OutboundCommand>,
        queued_bytes: Arc<AtomicUsize>,
        closed: Arc<AtomicBool>,
        terminate_token: CancellationToken,
    ) -> Self {
        Self { conn_id, tx, queued_bytes, closed, terminate_token }
    }

    pub fn is_open(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && !self.tx.is_closed()
    }

    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::Acquire)
    }

    pub fn send_frame(&self, frame: &ServerFrame) -> bool {
        if !self.is_open() {
            return false;
        }
        let Ok(json) = serde_json::to_string(frame) else {
            return false;
        };
        let len = json.len();
        let next = self.queued_bytes.fetch_add(len, Ordering::AcqRel) + len;
        if next > MOBILE_BACKPRESSURE_TERMINATE_BYTES {
            self.queued_bytes.fetch_sub(len, Ordering::AcqRel);
            self.terminate();
            return false;
        }
        if self.tx.send(OutboundCommand::Frame(json)).is_err() {
            self.queued_bytes.fetch_sub(len, Ordering::AcqRel);
            return false;
        }
        true
    }

    pub fn send_ping(&self) -> bool {
        self.is_open() && self.tx.send(OutboundCommand::Ping).is_ok()
    }

    pub fn send_pong(&self, payload: Vec<u8>) -> bool {
        self.is_open() && self.tx.send(OutboundCommand::Pong(payload)).is_ok()
    }

    pub fn close(&self, code: u16, reason: impl Into<String>) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(OutboundCommand::Close { code, reason: reason.into() });
        }
    }

    pub fn terminate(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.tx.send(OutboundCommand::Terminate);
        self.terminate_token.cancel();
    }
}

#[derive(Debug, Clone)]
pub struct ConnSession {
    pub session_id: String,
    pub token_version: i64,
    pub expires_at: i64,
    pub account: AccountRecord,
}

#[derive(Debug, Clone)]
pub struct UploadedImageSlot {
    pub mime_type: String,
    pub size_bytes: usize,
    pub chunks: Vec<Vec<u8>>,
    pub assembled: Option<Vec<u8>>,
    pub received: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadStatus {
    Uploading,
    Complete,
    Consumed,
}

pub struct ImageUploadSession {
    pub id: String,
    pub request_id: String,
    pub session_id: String,
    pub account_id: String,
    pub images: Vec<UploadedImageSlot>,
    pub total_bytes: usize,
    pub next_image_index: usize,
    pub status: UploadStatus,
    pub timer_cancel: CancellationToken,
}

pub struct WorkspaceFileUploadSession {
    pub id: String,
    pub request_id: String,
    pub session_id: String,
    pub account_id: String,
    pub rel_path: String,
    pub target_path: PathBuf,
    pub temp_path: PathBuf,
    pub total_bytes: u64,
    pub received: u64,
    pub overwrite: bool,
    pub hasher: Sha256,
    pub timer_cancel: CancellationToken,
}

pub struct PendingApproval {
    pub request_id: String,
    pub account_id: String,
    pub tool_name: String,
    pub expires_at: i64,
    pub decision_tx: Option<oneshot::Sender<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskPhase {
    Generating,
    Committing,
}

#[derive(Debug, Clone)]
pub struct PausableTimer {
    total_ms: u64,
    remaining_ms: u64,
    running_since: Option<Instant>,
    paused_depth: u32,
}

impl PausableTimer {
    pub fn new(total_ms: u64) -> Self {
        Self {
            total_ms,
            remaining_ms: total_ms,
            running_since: (total_ms > 0).then(Instant::now),
            paused_depth: 0,
        }
    }

    pub fn total_budget_ms(&self) -> u64 {
        self.total_ms
    }

    pub fn is_paused(&self) -> bool {
        self.paused_depth > 0
    }

    pub fn remaining_ms(&self) -> Option<u64> {
        if self.total_ms == 0 {
            return None;
        }
        if self.paused_depth > 0 {
            return Some(self.remaining_ms);
        }
        let elapsed = self
            .running_since
            .map(|s| s.elapsed().as_millis() as u64)
            .unwrap_or(0);
        Some(self.remaining_ms.saturating_sub(elapsed))
    }

    pub fn pause(&mut self) {
        if self.total_ms == 0 {
            return;
        }
        if self.paused_depth == 0
            && let Some(since) = self.running_since.take()
        {
            let elapsed = since.elapsed().as_millis() as u64;
            self.remaining_ms = self.remaining_ms.saturating_sub(elapsed);
        }
        self.paused_depth = self.paused_depth.saturating_add(1);
    }

    pub fn resume(&mut self) {
        if self.total_ms == 0 || self.paused_depth == 0 {
            return;
        }
        self.paused_depth -= 1;
        if self.paused_depth == 0 {
            self.running_since = Some(Instant::now());
        }
    }
}

/// Active or detached (120s disconnect grace) chat/draw request tracked by the server.
pub struct ActiveTask {
    pub request_id: String,
    pub trace_id: String,
    pub owner: String,
    pub account_id: String,
    pub session_id: String,
    pub origin_device: String,
    pub workspace_files: Vec<(String, u64)>,
    pub session: Mutex<ConnSession>,
    pub cancel: CancellationToken,
    pub phase: Mutex<TaskPhase>,
    pub conn_id: Mutex<Option<String>>,
    pub handle: Mutex<Option<ConnHandle>>,
    pub access_version: AtomicI64,
    pub handshake_scope: HandshakeScope,
    pub detached: AtomicBool,
    pub allow_disconnect_grace: bool,
    pub grace_cancel: Mutex<Option<CancellationToken>>,
    pub model_group: ModelGroup,
    pub allow_draw: bool,
    pub draw_only: bool,
    pub draw_preset: Option<DrawPreset>,
    pub draw_model_group: Option<ModelGroup>,
    pub approval_mode: String,
    pub stream: bool,
    pub started_at_ms: i64,
    pub tracer: Mutex<ProcessTracer>,
    pub timeout_timer: Mutex<PausableTimer>,
    pub timeout_notify: Arc<Notify>,
}

impl ActiveTask {
    pub fn pause_timeout_for_approval(&self) {
        self.timeout_timer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pause();
        self.timeout_notify.notify_waiters();
    }

    pub fn resume_timeout_after_approval(&self) {
        self.timeout_timer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resume();
        self.timeout_notify.notify_waiters();
    }

    pub fn total_timeout_budget_ms(&self) -> u64 {
        self.timeout_timer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_budget_ms()
    }

    pub fn remaining_timeout_ms(&self) -> Option<u64> {
        self.timeout_timer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remaining_ms()
    }

    pub fn is_timeout_paused(&self) -> bool {
        self.timeout_timer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_paused()
    }
    pub fn phase(&self) -> TaskPhase {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_phase(&self, next: TaskPhase) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }

    pub fn session_snapshot(&self) -> ConnSession {
        self.session.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn emit_step(&self, server: &ServerInner, step: ProcessStep) {
        if self.phase() != TaskPhase::Generating || self.cancel.is_cancelled() {
            return;
        }
        let now_ms = Utc::now().timestamp_millis();
        let upserted = {
            let mut tracer = self.tracer.lock().unwrap_or_else(|e| e.into_inner());
            tracer.upsert(step, now_ms)
        };
        if let Some((s, is_update)) = upserted {
            let action = if is_update {
                ProgressAction::Update
            } else {
                ProgressAction::Append
            };
            server.send_for_task(
                self,
                &ServerFrame::ChatProgress {
                    request_id: self.request_id.clone(),
                    action,
                    step: Some(s),
                    steps: None,
                },
            );
        }
    }

    pub fn steps_snapshot(&self) -> Vec<ProcessStep> {
        self.tracer.lock().unwrap_or_else(|e| e.into_inner()).snapshot()
    }
}

pub struct AdminChallenge {
    pub account_id: String,
    pub session_id: String,
    pub digest: [u8; 32],
    pub expires_at: i64,
    pub attempts: u32,
}

pub struct ActiveModelTest {
    pub test_id: String,
    pub conn_id: String,
    pub cancel: CancellationToken,
}

pub struct ConnState {
    pub conn_id: String,
    pub handle: ConnHandle,
    pub peer: String,
    pub remote_ip: String,
    pub raw_user_agent: String,
    pub client_label: Option<String>,
    pub origin: String,
    pub forwarded_proto: String,
    pub rate_id: String,
    pub connected_at: i64,
    pub authenticated_at: AtomicI64,
    pub alive: AtomicBool,
    pub missed_pings: AtomicU32,
    pub last_activity: AtomicI64,
    pub access_version: AtomicI64,
    pub failed_auth: AtomicU32,
    pub chat_count: AtomicU64,
    pub invalidated: AtomicBool,
    pub auth_timer_cancel: CancellationToken,
    pub handshake: Mutex<HandshakeAuth>,
    pub session: Mutex<Option<ConnSession>>,
    pub device_name: Mutex<String>,
    pub active_requests: Mutex<HashMap<String, Arc<ActiveTask>>>,
    pub pending_approvals: Mutex<HashMap<String, PendingApproval>>,
    pub active_media_transfers: Mutex<HashMap<String, CancellationToken>>,
    pub image_uploads: Mutex<HashMap<String, ImageUploadSession>>,
    pub workspace_uploads: Mutex<HashMap<String, WorkspaceFileUploadSession>>,
}

impl ConnState {
    pub fn session_snapshot(&self) -> Option<ConnSession> {
        self.session.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn handshake_snapshot(&self) -> HandshakeAuth {
        self.handshake.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Optional sink for printing one-time console secrets (initial access key, admin enrollment code).
/// Never routed through the persistent file logger!
pub type ConsoleSecretWriter = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub fn default_console_secret_writer() -> ConsoleSecretWriter {
    Arc::new(|label: &str, secret: &str| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "\n[AN0] {label}\n{secret}\n");
        let _ = out.flush();
    })
}

pub struct ServerInner {
    pub config_store: Arc<ConfigStore>,
    pub config_override: Option<MobileWsConfig>,
    pub client: Arc<dyn LlmBackend>,
    pub account_store: Arc<AccountStore>,
    pub db: Arc<An0Db>,
    pub event_bus: Option<Arc<SystemEventBus>>,
    pub media_store: Arc<HistoryMediaStore>,
    pub vector: Option<Arc<VectorMemoryEngine>>,
    pub web_fetcher: Arc<WebFetchClient>,
    pub web_search: Arc<WebSearchClient>,
    pub tool_registry: Arc<ToolRegistry>,
    pub job_registry: Arc<JobRegistry>,
    pub checkpoint_store: Arc<TurnCheckpointStore>,
    pub lsp_manager: Arc<LspManager>,
    pub goal_manager: Arc<GoalManager>,
    pub agent_engine: Arc<AgentEngine>,
    pub native_agent_engine: Arc<NativeAgentEngine>,
    pub enable_agent_tools: bool,
    pub last_resolved_paths: Arc<DashMap<String, PathBuf>>,
    pub mobile_ws_config_file: PathBuf,
    pub enable_health_endpoints: bool,
    pub secret_writer: ConsoleSecretWriter,

    pub stopping: AtomicBool,
    pub started_at: AtomicI64,
    pub access_key: Mutex<ServerAccessKey>,
    pub admin_account_ids: Mutex<HashSet<String>>,
    pub registration_mode_override: Mutex<Option<RegistrationMode>>,
    pub draw_presets_override: Mutex<Option<Vec<DrawPreset>>>,

    pub available_model_groups: Vec<ModelGroup>,
    pub available_draw_model_groups: Vec<ModelGroup>,
    pub default_draw_model_group: Option<ModelGroup>,
    pub draw_image_available: bool,
    pub draw_only_available: bool,

    pub connections: DashMap<String, Arc<ConnState>>,
    pub active_owners: Mutex<HashSet<String>>,
    pub detached_tasks: Mutex<HashMap<String, Arc<ActiveTask>>>,
    pub active_model_tests: Mutex<HashMap<String, ActiveModelTest>>,
    pub admin_challenges: Mutex<HashMap<String, AdminChallenge>>,
    pub recent_requests: Mutex<HashMap<String, i64>>,
    pub last_seen_written_at: Mutex<HashMap<String, i64>>,
    pub reserved_upload_bytes: Mutex<(usize, HashMap<String, usize>)>,
    pub reserved_workspace_upload_bytes: Mutex<(u64, HashMap<String, u64>)>,
    pub task_hub: TaskHub,
    pub in_flight_count: AtomicUsize,
    pub pending_submissions: AtomicUsize,

    pub rate_limiter: RateLimiter,
    pub auth_gate: AuthConcurrencyGate,
    pub security_counters: Mutex<BTreeMap<String, u64>>,
    pub security_log_times: Mutex<HashMap<String, i64>>,
    pub shutdown_token: CancellationToken,
}

#[derive(Debug, Clone, Serialize)]
pub struct MobileServerStatus {
    pub protocol: u32,
    pub started: bool,
    pub started_at: i64,
    pub connections: usize,
    pub authenticated: usize,
    pub requests: usize,
    pub pending_model_calls: usize,
    pub access_key_version: i64,
    pub registration_enabled: bool,
    pub registration_mode: String,
    pub admin_accounts: usize,
    pub security: BTreeMap<String, u64>,
}

impl ServerInner {
    pub fn ws_config(&self) -> MobileWsConfig {
        let mut cfg = self
            .config_override
            .clone()
            .unwrap_or_else(|| self.config_store.get().mobile_ws.clone());
        if let Some(mode) = *self.registration_mode_override.lock().unwrap_or_else(|e| e.into_inner()) {
            cfg.registration_mode = mode;
            cfg.registration_enabled = mode != RegistrationMode::Closed;
        }
        cfg
    }

    pub fn registration_mode(&self) -> RegistrationMode {
        self.ws_config().registration_mode
    }

    pub fn registration_enabled(&self) -> bool {
        self.ws_config().registration_enabled
    }

    pub fn access_key_snapshot(&self) -> ServerAccessKey {
        self.access_key.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_admin_account(&self, account_id: &str) -> bool {
        self.admin_account_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&account_id.to_ascii_lowercase())
    }

    pub fn account_summary(&self, acct: &AccountRecord) -> AccountSummary {
        AccountSummary {
            id: acct.id.clone(),
            username: acct.username.clone(),
            qq_user_id: (!acct.qq_user_id.is_empty()).then(|| acct.qq_user_id.clone()),
            role: if self.is_admin_account(&acct.id) { "admin" } else { "user" }.to_string(),
        }
    }

    pub fn memory_summary(&self, acct: &AccountRecord) -> MemorySummary {
        MemorySummary { shared_with_qq: !acct.qq_user_id.is_empty() }
    }

    pub fn audit(&self, event: &str, peer: &str) {
        let count = {
            let mut map = self.security_counters.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(event.to_string()).or_insert(0);
            *entry += 1;
            *entry
        };
        let now = Utc::now().timestamp_millis();
        let should_log = {
            let mut times = self.security_log_times.lock().unwrap_or_else(|e| e.into_inner());
            let prev = times.get(event).copied().unwrap_or(0);
            if now - prev >= 60_000 {
                times.insert(event.to_string(), now);
                true
            } else {
                false
            }
        };
        if should_log {
            warn!(event, count, peer, "mobile security audit event");
        }
        let (category, severity) = match event {
            "password_changed"
            | "password_reset_completed"
            | "admin_enrollment_granted"
            | "admin_account_renamed"
            | "admin_account_deleted" => (EventCategory::Auth, EventSeverity::Info),
            "admin_enrollment_invalid_code" => (EventCategory::Security, EventSeverity::Error),
            _ => (EventCategory::Security, EventSeverity::Warn),
        };
        let ev = NewSystemEvent::new(
            category,
            severity,
            "mobile_ws",
            format!("安全审计: {event} (peer={peer})"),
        )
        .with_dedup_key(format!("mobile_audit:{event}:{peer}"))
        .with_payload(serde_json::json!({
            "audit_event": event,
            "peer": peer,
            "total_counter": count,
        }));
        self.emit_system_event(ev);
    }

    pub fn emit_system_event(&self, event: NewSystemEvent) {
        if let Some(ref bus) = self.event_bus {
            let _ = bus.emit(event);
        }
    }

    pub fn broadcast_to_admins(&self, frame: &ServerFrame) {
        for entry in self.connections.iter() {
            let st = entry.value();
            if let Some(sess) = st.session_snapshot()
                && self.is_admin_account(&sess.account.id)
            {
                st.handle.send_frame(frame);
            }
        }
    }

    pub fn send_error(
        &self,
        handle: &ConnHandle,
        is_chat: bool,
        request_id: Option<&str>,
        code: ErrorCode,
        message: Option<&str>,
    ) {
        let frame = if is_chat {
            ServerFrame::ChatError {
                code,
                request_id: request_id.map(ToString::to_string),
                message: message.map(ToString::to_string),
            }
        } else {
            ServerFrame::Error {
                code,
                request_id: request_id.map(ToString::to_string),
                message: message.map(ToString::to_string),
            }
        };
        handle.send_frame(&frame);
    }

    pub fn send_for_task(&self, task: &ActiveTask, frame: &ServerFrame) -> bool {
        let mut primary_conn_id = task.conn_id.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut delivered = false;
        if let Some(h) = task.handle.lock().unwrap_or_else(|e| e.into_inner()).clone()
            && h.is_open()
        {
            delivered = h.send_frame(frame);
        } else {
            // Fallback: locate active socket holding the same session_id
            for entry in self.connections.iter() {
                let st = entry.value();
                if st.handle.is_open()
                    && st
                        .session_snapshot()
                        .is_some_and(|s| s.session_id == task.session_id)
                {
                    *task.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(st.handle.clone());
                    *task.conn_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(st.conn_id.clone());
                    primary_conn_id = Some(st.conn_id.clone());
                    delivered = st.handle.send_frame(frame);
                    break;
                }
            }
        }
        // WS v4 progressive TaskHub fanout: mirror live updates to other subscribed devices of the SAME account
        for sub_cid in self.task_hub.subscriber_conn_ids(
            &task.account_id,
            &task.request_id,
            primary_conn_id.as_deref(),
        ) {
            if let Some(entry) = self.connections.get(&sub_cid) {
                let st = entry.value();
                if st.handle.is_open()
                    && st
                        .session_snapshot()
                        .is_some_and(|s| s.account.id == task.account_id)
                {
                    delivered |= st.handle.send_frame(frame);
                }
            }
        }
        delivered
    }

    pub fn resolve_task_handles(&self, task: &ActiveTask) -> Vec<ConnHandle> {
        let mut handles = Vec::new();
        let mut seen = HashSet::new();
        if let Some(primary) = self.resolve_task_handle(task) {
            seen.insert(primary.conn_id.clone());
            handles.push(primary);
        }
        let primary_cid = task.conn_id.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for sub_cid in self.task_hub.subscriber_conn_ids(
            &task.account_id,
            &task.request_id,
            primary_cid.as_deref(),
        ) {
            if seen.contains(&sub_cid) {
                continue;
            }
            if let Some(entry) = self.connections.get(&sub_cid) {
                let st = entry.value();
                if st.handle.is_open()
                    && st
                        .session_snapshot()
                        .is_some_and(|s| s.account.id == task.account_id)
                {
                    seen.insert(sub_cid);
                    handles.push(st.handle.clone());
                }
            }
        }
        handles
    }

    pub fn resolve_task_handle(&self, task: &ActiveTask) -> Option<ConnHandle> {
        if let Some(h) = task.handle.lock().unwrap_or_else(|e| e.into_inner()).clone()
            && h.is_open()
        {
            return Some(h);
        }
        for entry in self.connections.iter() {
            let st = entry.value();
            if st.handle.is_open()
                && st
                    .session_snapshot()
                    .is_some_and(|s| s.session_id == task.session_id)
            {
                *task.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(st.handle.clone());
                *task.conn_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(st.conn_id.clone());
                return Some(st.handle.clone());
            }
        }
        None
    }

    pub fn invalidate_conn(&self, conn: &ConnState, code: InvalidateCode) {
        conn.invalidated.store(true, Ordering::Release);
        self.task_hub.remove_connection(&conn.conn_id);
        {
            let mut approvals = conn.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
            for (_, mut p) in approvals.drain() {
                if let Some(tx) = p.decision_tx.take() {
                    let _ = tx.send("invalidated".to_string());
                }
            }
        }
        self.task_hub.cancel_orphaned_approvals(
            &conn.conn_id,
            "invalidated",
            |cid, acct_id| {
                self.connections.get(cid).is_some_and(|e| {
                    e.value().handle.is_open()
                        && e.value()
                            .session_snapshot()
                            .is_some_and(|s| s.account.id == acct_id)
                })
            },
        );
        let ws_upload_ids: Vec<String> = conn
            .workspace_uploads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        for uid in ws_upload_ids {
            self.release_workspace_upload(conn, &uid);
        }
        {
            let tasks = conn.active_requests.lock().unwrap_or_else(|e| e.into_inner());
            for task in tasks.values() {
                task.cancel.cancel();
            }
        }
        {
            let mut media = conn.active_media_transfers.lock().unwrap_or_else(|e| e.into_inner());
            for (_, c) in media.drain() {
                c.cancel();
            }
        }
        {
            let tests = self.active_model_tests.lock().unwrap_or_else(|e| e.into_inner());
            for t in tests.values() {
                if t.conn_id == conn.conn_id {
                    t.cancel.cancel();
                }
            }
        }
        conn.handle.send_frame(&ServerFrame::AccountInvalidated { code });
        let reason = serde_json::to_value(code)
            .ok()
            .and_then(|v| v.as_str().map(ToString::to_string))
            .unwrap_or_else(|| "invalidated".to_string());
        conn.handle.close(1008, reason);
    }

    pub fn abort_detached_tasks(&self, account_id: Option<&str>, session_id: Option<&str>) {
        let mut detached = self.detached_tasks.lock().unwrap_or_else(|e| e.into_inner());
        let to_abort: Vec<String> = detached
            .iter()
            .filter(|(_, t)| {
                let acct_ok = account_id.is_none_or(|a| t.account_id == a);
                let sess_ok = session_id.is_none_or(|s| t.session_id == s);
                (account_id.is_none() && session_id.is_none())
                    || (account_id.is_some() && acct_ok)
                    || (session_id.is_some() && sess_ok)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in to_abort {
            if let Some(task) = detached.remove(&key) {
                if let Some(gc) = task.grace_cancel.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    gc.cancel();
                }
                task.cancel.cancel();
            }
        }
    }

    pub fn invalidate_sessions(
        &self,
        account_id: Option<&str>,
        session_id: Option<&str>,
        except_conn_id: Option<&str>,
        preserve_detached: bool,
    ) {
        if !preserve_detached {
            self.abort_detached_tasks(account_id, session_id);
            if let Some(acct) = account_id {
                self.task_hub.clear_account_state(acct);
            }
        }
        if let Some(acct) = account_id {
            let lower = acct.to_ascii_lowercase();
            self.admin_challenges
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&lower);
            if let Some(t) = self
                .active_model_tests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&lower)
            {
                t.cancel.cancel();
            }
        } else if let Some(sid) = session_id {
            self.admin_challenges
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|_, ch| ch.session_id != sid);
        }

        let targets: Vec<Arc<ConnState>> = self
            .connections
            .iter()
            .filter_map(|entry| {
                let st = entry.value();
                if except_conn_id.is_some_and(|ex| ex == st.conn_id) {
                    return None;
                }
                let sess = st.session_snapshot()?;
                let matched = account_id.is_some_and(|a| sess.account.id == a)
                    || session_id.is_some_and(|s| sess.session_id == s);
                matched.then(|| Arc::clone(st))
            })
            .collect();
        for st in targets {
            if preserve_detached {
                let migratable: Vec<Arc<ActiveTask>> = {
                    let mut reqs = st.active_requests.lock().unwrap_or_else(|e| e.into_inner());
                    let keys: Vec<String> = reqs
                        .iter()
                        .filter(|(_, t)| t.allow_disconnect_grace && !t.cancel.is_cancelled())
                        .map(|(k, _)| k.clone())
                        .collect();
                    keys.into_iter().filter_map(|k| reqs.remove(&k)).collect()
                };
                if !migratable.is_empty() {
                    let mut detached = self.detached_tasks.lock().unwrap_or_else(|e| e.into_inner());
                    for task in migratable {
                        task.detached.store(true, Ordering::Release);
                        *task.handle.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        *task.conn_id.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        let key = format!("{}:{}", task.session_id, task.request_id);
                        detached.insert(key, task);
                    }
                }
            }
            self.invalidate_conn(&st, InvalidateCode::SessionRevoked);
        }
    }

    pub fn reattach_detached_tasks(&self, conn: &ConnState, session: &ConnSession) -> usize {
        let matched: Vec<Arc<ActiveTask>> = {
            let mut detached = self.detached_tasks.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<String> = detached
                .iter()
                .filter(|(_, t)| t.session_id == session.session_id && t.account_id == session.account.id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| detached.remove(&k)).collect()
        };

        let mut count = 0usize;
        for task in matched {
            if task.cancel.is_cancelled() {
                continue;
            }
            if let Some(gc) = task.grace_cancel.lock().unwrap_or_else(|e| e.into_inner()).take() {
                gc.cancel();
            }
            task.detached.store(false, Ordering::Release);
            *task.conn_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn.conn_id.clone());
            *task.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn.handle.clone());
            task.access_version
                .store(conn.access_version.load(Ordering::Acquire), Ordering::Release);
            {
                let mut t_sess = task.session.lock().unwrap_or_else(|e| e.into_inner());
                t_sess.token_version = session.token_version;
                t_sess.expires_at = session.expires_at;
            }
            conn.active_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(task.request_id.clone(), Arc::clone(&task));

            let steps = task.steps_snapshot();
            if !steps.is_empty() {
                conn.handle.send_frame(&ServerFrame::ChatProgress {
                    request_id: task.request_id.clone(),
                    action: ProgressAction::Snapshot,
                    step: None,
                    steps: Some(steps),
                });
            }
            count += 1;
        }
        if count > 0 {
            info!(
                account = %session.account.username,
                conn_id = %conn.conn_id,
                count,
                "reattached detached in-flight mobile tasks"
            );
        }
        count
    }

    pub fn notify_account_bound(&self, acct: &AccountRecord, except_conn_id: Option<&str>) {
        self.abort_detached_tasks(Some(&acct.id), None);
        for entry in self.connections.iter() {
            let st = entry.value();
            let mut s_guard = st.session.lock().unwrap_or_else(|e| e.into_inner());
            let Some(ref mut sess) = *s_guard else {
                continue;
            };
            if sess.account.id != acct.id {
                continue;
            }
            sess.account = acct.clone();
            drop(s_guard);

            let reqs: Vec<(String, Arc<ActiveTask>)> = st
                .active_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();
            for (req_id, task) in reqs {
                task.cancel.cancel();
                self.send_error(&st.handle, true, Some(&req_id), ErrorCode::AccountChanged, None);
            }
            if except_conn_id != Some(st.conn_id.as_str()) {
                st.handle.send_frame(&ServerFrame::AccountChanged {
                    account: self.account_summary(acct),
                    memory: self.memory_summary(acct),
                });
            }
        }
    }

    pub fn notify_account_profile_updated(&self, acct: &AccountRecord, except_conn_id: Option<&str>) {
        for entry in self.connections.iter() {
            let st = entry.value();
            let updated_acct = {
                let mut s_guard = st.session.lock().unwrap_or_else(|e| e.into_inner());
                let Some(ref mut sess) = *s_guard else {
                    continue;
                };
                if sess.account.id != acct.id {
                    continue;
                }
                sess.account.username = acct.username.clone();
                sess.account.clone()
            };
            if except_conn_id != Some(st.conn_id.as_str()) {
                st.handle.send_frame(&ServerFrame::AccountChanged {
                    account: self.account_summary(&updated_acct),
                    memory: self.memory_summary(&updated_acct),
                });
            }
        }
    }

    pub fn close_onboarding_sockets(&self, invite_id: Option<&str>) {
        let targets: Vec<Arc<ConnState>> = self
            .connections
            .iter()
            .filter_map(|entry| {
                let st = entry.value();
                if st.session_snapshot().is_some() {
                    return None;
                }
                let hs = st.handshake_snapshot();
                if hs.scope != HandshakeScope::InviteOnboarding {
                    return None;
                }
                if invite_id.is_some_and(|id| hs.invite_id.as_deref() != Some(id)) {
                    return None;
                }
                Some(Arc::clone(st))
            })
            .collect();
        for st in targets {
            self.invalidate_conn(&st, InvalidateCode::InviteRevoked);
        }
    }

    pub fn handle_access_key_rotated(
        &self,
        new_key: ServerAccessKey,
        revoke_client_keys: bool,
        revoke_invites: bool,
    ) {
        let next_version = new_key.version;
        *self.access_key.lock().unwrap_or_else(|e| e.into_inner()) = new_key;
        self.admin_challenges
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        let conns: Vec<Arc<ConnState>> = self.connections.iter().map(|e| Arc::clone(e.value())).collect();
        for st in conns {
            let scope = st.handshake_snapshot().scope;
            let should_kick = match scope {
                HandshakeScope::Global => true,
                HandshakeScope::ClientKey => revoke_client_keys,
                HandshakeScope::InviteOnboarding => revoke_client_keys || revoke_invites,
            };
            if should_kick {
                self.invalidate_conn(&st, InvalidateCode::ServerAccessRotated);
            } else {
                st.access_version.store(next_version, Ordering::Release);
                st.handshake.lock().unwrap_or_else(|e| e.into_inner()).access_version = next_version;
            }
        }

        let mut detached = self.detached_tasks.lock().unwrap_or_else(|e| e.into_inner());
        let mut to_remove = Vec::new();
        for (k, task) in detached.iter() {
            let should_abort = match task.handshake_scope {
                HandshakeScope::Global => true,
                HandshakeScope::ClientKey => revoke_client_keys,
                HandshakeScope::InviteOnboarding => revoke_client_keys || revoke_invites,
            };
            if should_abort {
                to_remove.push(k.clone());
            } else {
                task.access_version.store(next_version, Ordering::Release);
            }
        }
        for k in to_remove {
            if let Some(task) = detached.remove(&k) {
                if let Some(gc) = task.grace_cancel.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    gc.cancel();
                }
                task.cancel.cancel();
            }
        }
        self.audit(
            if revoke_client_keys { "access_rotated_all" } else { "access_rotated" },
            "",
        );
    }

    pub fn record_request_id(&self, account_id: &str, request_id: &str) -> Result<(), ErrorCode> {
        let now = Utc::now().timestamp_millis();
        let key = format!("{account_id}:{request_id}");
        let mut map = self.recent_requests.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&key).copied().unwrap_or(0) > now {
            return Err(ErrorCode::DuplicateRequestId);
        }
        if map.len() >= MAX_RECENT_REQUESTS {
            map.retain(|_, exp| *exp > now);
            if map.len() >= MAX_RECENT_REQUESTS {
                return Err(ErrorCode::ServerBusy);
            }
        }
        map.insert(key, now + RECENT_REQUEST_TTL_MS);
        Ok(())
    }

    pub fn release_image_upload(&self, conn: &ConnState, upload_id: &str) {
        let removed = conn
            .image_uploads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(upload_id);
        let Some(upload) = removed else {
            return;
        };
        upload.timer_cancel.cancel();
        let mut res = self.reserved_upload_bytes.lock().unwrap_or_else(|e| e.into_inner());
        res.0 = res.0.saturating_sub(upload.total_bytes);
        let next_acct = res
            .1
            .get(&upload.account_id)
            .copied()
            .unwrap_or(0)
            .saturating_sub(upload.total_bytes);
        if next_acct > 0 {
            res.1.insert(upload.account_id, next_acct);
        } else {
            res.1.remove(&upload.account_id);
        }
    }

    pub fn release_workspace_upload(&self, conn: &ConnState, upload_id: &str) {
        let removed = conn
            .workspace_uploads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(upload_id);
        let Some(upload) = removed else {
            return;
        };
        upload.timer_cancel.cancel();
        let _ = std::fs::remove_file(&upload.temp_path);
        let mut res = self
            .reserved_workspace_upload_bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        res.0 = res.0.saturating_sub(upload.total_bytes);
        let next_acct = res
            .1
            .get(&upload.account_id)
            .copied()
            .unwrap_or(0)
            .saturating_sub(upload.total_bytes);
        if next_acct > 0 {
            res.1.insert(upload.account_id, next_acct);
        } else {
            res.1.remove(&upload.account_id);
        }
    }

    pub fn touch_last_seen(&self, account_id: &str, force: bool, client_version: &str) {
        if self.stopping.load(Ordering::Acquire) || account_id.is_empty() {
            return;
        }
        let now = Utc::now().timestamp_millis();
        let should_write = {
            let mut map = self.last_seen_written_at.lock().unwrap_or_else(|e| e.into_inner());
            let prev = map.get(account_id).copied().unwrap_or(0);
            if !force && now - prev < 60_000 {
                false
            } else {
                if map.len() > 2048 {
                    map.retain(|_, t| now - *t <= 10 * 60_000);
                }
                map.insert(account_id.to_string(), now);
                true
            }
        };
        if should_write {
            let store = Arc::clone(&self.account_store);
            let acct = account_id.to_string();
            let ver = client_version.to_string();
            tokio::spawn(async move {
                let _ = store.touch_account_last_seen(&acct, now, &ver).await;
            });
        }
    }

    pub async fn authorize_conn(&self, conn: &ConnState) -> Option<ConnSession> {
        let current_ver = self.access_key_snapshot().version;
        if conn.access_version.load(Ordering::Acquire) != current_ver {
            self.invalidate_conn(conn, InvalidateCode::ServerAccessRotated);
            return None;
        }
        let existing = conn.session_snapshot()?;
        let now = Utc::now().timestamp_millis();
        match self.account_store.get_session(&existing.session_id, now).await {
            Ok(Some((acct, tv, exp))) if tv == existing.token_version => {
                let refreshed = ConnSession {
                    session_id: existing.session_id,
                    token_version: tv,
                    expires_at: exp,
                    account: acct,
                };
                *conn.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(refreshed.clone());
                Some(refreshed)
            }
            _ => {
                self.invalidate_conn(conn, InvalidateCode::SessionExpired);
                None
            }
        }
    }

    pub fn online_account_ids(&self) -> HashSet<String> {
        self.connections
            .iter()
            .filter_map(|e| e.value().session_snapshot().map(|s| s.account.id))
            .collect()
    }

    pub fn online_account_client_versions(&self) -> HashMap<String, (String, i64)> {
        let mut versions: HashMap<String, (String, i64)> = HashMap::new();
        for entry in self.connections.iter() {
            let st = entry.value();
            let Some(sess) = st.session_snapshot() else {
                continue;
            };
            let Some(label) = st.client_label.as_ref().filter(|l| !l.is_empty()) else {
                continue;
            };
            let auth_at = st.authenticated_at.load(Ordering::Acquire).max(st.connected_at);
            let replace = versions
                .get(&sess.account.id)
                .is_none_or(|(_, prev_at)| auth_at >= *prev_at);
            if replace {
                versions.insert(sess.account.id, (label.clone(), auth_at));
            }
        }
        versions
    }

    pub fn get_draw_presets(&self) -> Vec<DrawPreset> {
        if let Some(custom) = self.draw_presets_override.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return custom;
        }
        self.config_store.get().draw_presets.clone()
    }

    pub fn save_draw_presets(&self, presets: &[DrawPreset]) -> Result<(), String> {
        if self.draw_presets_override.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            *self.draw_presets_override.lock().unwrap_or_else(|e| e.into_inner()) = Some(presets.to_vec());
            return Ok(());
        }
        self.config_store
            .save_draw_presets(presets)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn status(&self) -> MobileServerStatus {
        let cfg = self.ws_config();
        let authenticated = self
            .connections
            .iter()
            .filter(|e| e.value().session_snapshot().is_some())
            .count();
        MobileServerStatus {
            protocol: an0_protocol::MOBILE_WS_PROTOCOL,
            started: !self.stopping.load(Ordering::Acquire),
            started_at: self.started_at.load(Ordering::Acquire),
            connections: self.connections.len(),
            authenticated,
            requests: self.in_flight_count.load(Ordering::Acquire),
            pending_model_calls: self.pending_submissions.load(Ordering::Acquire),
            access_key_version: self.access_key_snapshot().version,
            registration_enabled: cfg.registration_enabled,
            registration_mode: cfg.registration_mode.as_str().to_string(),
            admin_accounts: self.admin_account_ids.lock().unwrap_or_else(|e| e.into_inner()).len(),
            security: self.security_counters.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }
    }
}

pub fn sha256_bytes(value: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(value.as_bytes());
    h.finalize().into()
}
