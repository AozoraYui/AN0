use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_storage::{EventCategory, EventSeverity, NewSystemEvent, SystemEventBus};
use async_trait::async_trait;
use chrono::Utc;
use dashmap::DashMap;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};
use crate::shell::sanitize_terminal_output;
use crate::spill::SpillStore;

/// Default bounded output ring buffer per background job (2 MiB).
pub const DEFAULT_JOB_RING_BUFFER_BYTES: usize = 2 * 1024 * 1024;
/// Maximum retained finished jobs per registry before evicting oldest completed entries.
const MAX_RETAINED_FINISHED_JOBS: usize = 64;
/// Default max blocking wait for `job_output` (`wait_ms`).
pub const MAX_JOB_OUTPUT_WAIT_MS: u64 = 15_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    Stopping,
    Completed,
    Killed,
    Failed,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Completed => "completed",
            Self::Killed => "killed",
            Self::Failed => "failed",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Killed | Self::Failed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSummary {
    pub job_id: String,
    pub kind: String,
    pub owner_user_id: String,
    pub command: String,
    pub cwd: String,
    pub status: JobStatus,
    pub pgid: Option<i32>,
    pub exit_code: Option<i32>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub total_output_bytes: usize,
    pub buffered_start_offset: usize,
    pub spilled_path: Option<String>,
    pub kill_reason: Option<String>,
}

struct JobOutputBuffer {
    /// Total bytes ever written to this job's combined output stream.
    total_bytes: usize,
    /// Starting byte offset corresponding to `buf[0]`.
    start_offset: usize,
    /// Bounded ring buffer of recent bytes (capped at `max_bytes`).
    buf: VecDeque<u8>,
    max_bytes: usize,
    /// Optional spill file path when output exceeds `max_bytes`.
    spilled_path: Option<String>,
}

impl JobOutputBuffer {
    fn new(max_bytes: usize) -> Self {
        Self {
            total_bytes: 0,
            start_offset: 0,
            buf: VecDeque::new(),
            max_bytes: max_bytes.max(4_096),
            spilled_path: None,
        }
    }

    fn append(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total_bytes += chunk.len();
        if chunk.len() >= self.max_bytes {
            let keep_from = chunk.len() - self.max_bytes;
            self.buf.clear();
            self.buf.extend(&chunk[keep_from..]);
            self.start_offset = self.total_bytes - self.buf.len();
            return;
        }
        self.buf.extend(chunk);
        if self.buf.len() > self.max_bytes {
            let drop_n = self.buf.len() - self.max_bytes;
            self.buf.drain(..drop_n);
            self.start_offset += drop_n;
        }
    }

    fn read_from(&self, offset_bytes: usize, max_bytes: usize) -> (Vec<u8>, usize, usize, bool) {
        let effective_start = offset_bytes.max(self.start_offset).min(self.total_bytes);
        let rel_start = effective_start.saturating_sub(self.start_offset);
        let avail = self.buf.len().saturating_sub(rel_start);
        let take = avail.min(max_bytes.max(1));
        let mut out = Vec::with_capacity(take);
        for b in self.buf.iter().skip(rel_start).take(take) {
            out.push(*b);
        }
        let next_offset = effective_start + out.len();
        let skipped_earlier = offset_bytes < self.start_offset;
        (out, effective_start, next_offset, skipped_earlier)
    }
}

struct JobState {
    status: JobStatus,
    exit_code: Option<i32>,
    finished_at_ms: Option<i64>,
    kill_reason: Option<String>,
    output: JobOutputBuffer,
}

struct ManagedJob {
    job_id: String,
    kind: String,
    owner_user_id: String,
    command: String,
    cwd: String,
    pgid: Option<i32>,
    started_at_ms: i64,
    state: Mutex<JobState>,
    notify: Notify,
}

impl ManagedJob {
    fn summary(&self) -> JobSummary {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        JobSummary {
            job_id: self.job_id.clone(),
            kind: self.kind.clone(),
            owner_user_id: self.owner_user_id.clone(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            status: st.status,
            pgid: self.pgid,
            exit_code: st.exit_code,
            started_at_ms: self.started_at_ms,
            finished_at_ms: st.finished_at_ms,
            total_output_bytes: st.output.total_bytes,
            buffered_start_offset: st.output.start_offset,
            spilled_path: st.output.spilled_path.clone(),
            kill_reason: st.kill_reason.clone(),
        }
    }
}

/// Server-wide registry of managed background jobs, strictly isolated by `owner_user_id`.
pub struct JobRegistry {
    jobs: DashMap<String, Arc<ManagedJob>>,
    ring_buffer_bytes: usize,
    event_bus: Option<Arc<SystemEventBus>>,
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_JOB_RING_BUFFER_BYTES, None)
    }
}

impl JobRegistry {
    pub fn new(ring_buffer_bytes: usize, event_bus: Option<Arc<SystemEventBus>>) -> Self {
        Self {
            jobs: DashMap::new(),
            ring_buffer_bytes: ring_buffer_bytes.max(16 * 1024),
            event_bus,
        }
    }

    /// Attach a running child process (spawned with `.process_group(0)`) to the registry and
    /// monitor its stdout/stderr/exit asynchronously.
    #[allow(clippy::too_many_arguments)]
    pub fn register_child(
        self: &Arc<Self>,
        kind: &str,
        owner_user_id: String,
        command: String,
        cwd: PathBuf,
        mut child: Child,
        initial_output: Vec<u8>,
        spill_store: Option<SpillStore>,
        spill_scope: String,
    ) -> JobSummary {
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let job_id = format!("{kind}-{short_id}");
        let pgid = child.id().map(|id| id as i32);
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let mut output_buf = JobOutputBuffer::new(self.ring_buffer_bytes);
        if !initial_output.is_empty() {
            output_buf.append(&initial_output);
        }

        let job = Arc::new(ManagedJob {
            job_id: job_id.clone(),
            kind: kind.to_string(),
            owner_user_id: owner_user_id.clone(),
            command: command.clone(),
            cwd: cwd.to_string_lossy().to_string(),
            pgid,
            started_at_ms: Utc::now().timestamp_millis(),
            state: Mutex::new(JobState {
                status: JobStatus::Running,
                exit_code: None,
                finished_at_ms: None,
                kill_reason: None,
                output: output_buf,
            }),
            notify: Notify::new(),
        });

        self.jobs.insert(job_id.clone(), Arc::clone(&job));
        self.evict_old_finished_jobs();

        // Spawn stdout reader
        if let Some(mut out) = stdout_pipe {
            let job_out = Arc::clone(&job);
            tokio::spawn(async move {
                let mut chunk = [0u8; 8192];
                loop {
                    match out.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            {
                                let mut st = job_out.state.lock().unwrap_or_else(|e| e.into_inner());
                                st.output.append(&chunk[..n]);
                            }
                            job_out.notify.notify_waiters();
                        }
                    }
                }
            });
        }

        // Spawn stderr reader
        if let Some(mut err) = stderr_pipe {
            let job_err = Arc::clone(&job);
            tokio::spawn(async move {
                let mut chunk = [0u8; 8192];
                loop {
                    match err.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            {
                                let mut st = job_err.state.lock().unwrap_or_else(|e| e.into_inner());
                                st.output.append(&chunk[..n]);
                            }
                            job_err.notify.notify_waiters();
                        }
                    }
                }
            });
        }

        // Spawn exit watcher + SpillStore overflow persistence + SystemEventBus notification
        let job_wait = Arc::clone(&job);
        let event_bus = self.event_bus.clone();
        tokio::spawn(async move {
            let wait_res = child.wait().await;
            let finished_at = Utc::now().timestamp_millis();
            let (final_status, exit_code, total_bytes, cmd_preview) = {
                let mut st = job_wait.state.lock().unwrap_or_else(|e| e.into_inner());
                let (status, code) = match wait_res {
                    Ok(es) => {
                        let c = es.code();
                        if st.status == JobStatus::Stopping {
                            (JobStatus::Killed, c)
                        } else if c == Some(0) {
                            (JobStatus::Completed, c)
                        } else {
                            (JobStatus::Failed, c)
                        }
                    }
                    Err(_) => {
                        if st.status == JobStatus::Stopping {
                            (JobStatus::Killed, None)
                        } else {
                            (JobStatus::Failed, None)
                        }
                    }
                };
                st.status = status;
                st.exit_code = code;
                st.finished_at_ms = Some(finished_at);

                // If output overflowed the ring buffer, persist current buffer snapshot to SpillStore.
                if st.output.start_offset > 0
                    && st.output.spilled_path.is_none()
                    && let Some(ref store) = spill_store
                {
                    let bytes: Vec<u8> = st.output.buf.iter().copied().collect();
                    let text = sanitize_terminal_output(&String::from_utf8_lossy(&bytes));
                    let sp = store.spill_if_oversized(
                        &job_wait.owner_user_id,
                        &spill_scope,
                        &format!("job_{}", job_wait.job_id),
                        &text,
                        0,
                    );
                    if let Some(ref sref) = sp.spilled {
                        st.output.spilled_path = Some(sref.locator.to_string_lossy().to_string());
                    }
                }
                (
                    status,
                    code,
                    st.output.total_bytes,
                    job_wait.command.chars().take(120).collect::<String>(),
                )
            };
            job_wait.notify.notify_waiters();

            if let Some(bus) = event_bus {
                let severity = match final_status {
                    JobStatus::Completed => EventSeverity::Info,
                    JobStatus::Killed | JobStatus::Failed => EventSeverity::Warn,
                    _ => EventSeverity::Info,
                };
                let summary_msg = format!(
                    "后台作业 {} {}：命令 `{cmd_preview}` 结束（status={}, exit={:?}, output={} bytes）",
                    job_wait.job_id,
                    match final_status {
                        JobStatus::Completed => "已完成",
                        JobStatus::Killed => "已终止",
                        _ => "执行失败",
                    },
                    final_status.as_str(),
                    exit_code,
                    total_bytes
                );
                let _ = bus.emit(
                    NewSystemEvent::new(
                        EventCategory::System,
                        severity,
                        "job_registry",
                        summary_msg,
                    )
                    .with_dedup_key(format!("job_done:{}", job_wait.job_id))
                    .with_payload(json!({
                        "job_id": job_wait.job_id,
                        "owner_user_id": job_wait.owner_user_id,
                        "status": final_status.as_str(),
                        "exit_code": exit_code,
                        "total_output_bytes": total_bytes,
                    })),
                );
            }
        });

        job.summary()
    }

    /// Attach a child process whose stdout/stderr pipes were already taken and are being forwarded
    /// into an unbounded channel (used by `shell_exec` foreground-timeout auto-detach).
    #[allow(clippy::too_many_arguments)]
    pub fn register_detached_child(
        self: &Arc<Self>,
        kind: &str,
        owner_user_id: String,
        command: String,
        cwd: PathBuf,
        child: Child,
        initial_output: Vec<u8>,
        mut live_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
        spill_store: Option<SpillStore>,
        spill_scope: String,
    ) -> JobSummary {
        let summary = self.register_child(
            kind,
            owner_user_id,
            command,
            cwd,
            child,
            initial_output,
            spill_store,
            spill_scope,
        );
        if let Some(entry) = self.jobs.get(&summary.job_id) {
            let job = Arc::clone(entry.value());
            tokio::spawn(async move {
                while let Some(chunk) = live_rx.recv().await {
                    if chunk.is_empty() {
                        continue;
                    }
                    {
                        let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.output.append(&chunk);
                    }
                    job.notify.notify_waiters();
                }
            });
        }
        summary
    }

    /// List all jobs owned by `owner_user_id` (newest first).
    pub fn list_for_owner(&self, owner_user_id: &str) -> Vec<JobSummary> {
        let mut out: Vec<JobSummary> = self
            .jobs
            .iter()
            .filter(|e| e.value().owner_user_id == owner_user_id)
            .map(|e| e.value().summary())
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.started_at_ms));
        out
    }

    /// Read incremental output from a job owned by `owner_user_id`, optionally waiting up to
    /// `wait_ms` (clamped to `MAX_JOB_OUTPUT_WAIT_MS`) for new bytes or job completion.
    pub async fn read_output(
        &self,
        owner_user_id: &str,
        job_id: &str,
        offset_bytes: usize,
        max_bytes: usize,
        wait_ms: u64,
    ) -> Result<Value, String> {
        let job = self
            .jobs
            .get(job_id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| format!("未找到后台作业: {job_id}"))?;
        if job.owner_user_id != owner_user_id {
            return Err("无权访问其他用户的后台作业。".into());
        }

        let capped_wait = wait_ms.min(MAX_JOB_OUTPUT_WAIT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(capped_wait);

        loop {
            let notified = job.notify.notified();
            let (has_new_or_done, payload) = {
                let st = job.state.lock().unwrap_or_else(|e| e.into_inner());
                let (bytes, eff_start, next_offset, skipped_earlier) =
                    st.output.read_from(offset_bytes, max_bytes.clamp(1_024, 65_536));
                let ready = !bytes.is_empty() || st.status.is_terminal();
                let text = sanitize_terminal_output(&String::from_utf8_lossy(&bytes));
                let val = json!({
                    "ok": true,
                    "job_id": job.job_id,
                    "status": st.status.as_str(),
                    "exit_code": st.exit_code,
                    "offset_bytes": eff_start,
                    "next_offset_bytes": next_offset,
                    "total_output_bytes": st.output.total_bytes,
                    "skipped_earlier_bytes": skipped_earlier,
                    "spilled_path": st.output.spilled_path,
                    "output": text,
                });
                (ready, val)
            };

            if has_new_or_done || capped_wait == 0 {
                return Ok(payload);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(payload);
            }
            let rem = deadline - now;
            if tokio::time::timeout(rem, notified).await.is_err() {
                // Re-read once on timeout to capture any trailing bytes.
                let st = job.state.lock().unwrap_or_else(|e| e.into_inner());
                let (bytes, eff_start, next_offset, skipped_earlier) =
                    st.output.read_from(offset_bytes, max_bytes.clamp(1_024, 65_536));
                let text = sanitize_terminal_output(&String::from_utf8_lossy(&bytes));
                return Ok(json!({
                    "ok": true,
                    "job_id": job.job_id,
                    "status": st.status.as_str(),
                    "exit_code": st.exit_code,
                    "offset_bytes": eff_start,
                    "next_offset_bytes": next_offset,
                    "total_output_bytes": st.output.total_bytes,
                    "skipped_earlier_bytes": skipped_earlier,
                    "spilled_path": st.output.spilled_path,
                    "output": text,
                }));
            }
        }
    }

    /// Gracefully terminate a job's process group (`SIGTERM`, then `SIGKILL` after grace period).
    pub async fn kill_job(
        &self,
        owner_user_id: &str,
        job_id: &str,
        reason: Option<String>,
    ) -> Result<JobSummary, String> {
        let job = self
            .jobs
            .get(job_id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| format!("未找到后台作业: {job_id}"))?;
        if job.owner_user_id != owner_user_id {
            return Err("无权终止其他用户的后台作业。".into());
        }

        let already_terminal = {
            let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.status.is_terminal() {
                true
            } else {
                st.status = JobStatus::Stopping;
                st.kill_reason = reason.clone();
                false
            }
        };
        if already_terminal {
            return Ok(job.summary());
        }

        if let Some(pgid) = job.pgid
            && pgid > 0
        {
            let _ = killpg(Pid::from_raw(pgid), Signal::SIGTERM);
        }

        // Wait up to 2s for graceful termination, then escalate to SIGKILL.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let notified = job.notify.notified();
            if job.state.lock().unwrap_or_else(|e| e.into_inner()).status.is_terminal() {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                if let Some(pgid) = job.pgid
                    && pgid > 0
                {
                    let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
                }
                let _ = tokio::time::timeout(Duration::from_secs(1), notified).await;
                break;
            }
            let _ = tokio::time::timeout(deadline - now, notified).await;
        }

        Ok(job.summary())
    }

    /// Cleanly terminate all running managed process groups on server graceful shutdown.
    pub async fn shutdown_all(&self) {
        let running: Vec<Arc<ManagedJob>> = self
            .jobs
            .iter()
            .map(|e| Arc::clone(e.value()))
            .filter(|j| {
                !j.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .status
                    .is_terminal()
            })
            .collect();
        if running.is_empty() {
            return;
        }
        for job in &running {
            {
                let mut st = job.state.lock().unwrap_or_else(|e| e.into_inner());
                if !st.status.is_terminal() {
                    st.status = JobStatus::Stopping;
                    st.kill_reason = Some("server_shutdown".into());
                }
            }
            if let Some(pgid) = job.pgid
                && pgid > 0
            {
                let _ = killpg(Pid::from_raw(pgid), Signal::SIGTERM);
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        for job in &running {
            if !job
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .status
                .is_terminal()
                && let Some(pgid) = job.pgid
                && pgid > 0
            {
                let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
            }
        }
    }

    fn evict_old_finished_jobs(&self) {
        let mut finished: Vec<(String, i64)> = self
            .jobs
            .iter()
            .filter_map(|e| {
                let st = e.value().state.lock().unwrap_or_else(|err| err.into_inner());
                if st.status.is_terminal() {
                    Some((e.key().clone(), st.finished_at_ms.unwrap_or(0)))
                } else {
                    None
                }
            })
            .collect();
        if finished.len() <= MAX_RETAINED_FINISHED_JOBS {
            return;
        }
        finished.sort_by_key(|(_, ts)| *ts);
        let to_remove = finished.len() - MAX_RETAINED_FINISHED_JOBS;
        for (id, _) in finished.into_iter().take(to_remove) {
            self.jobs.remove(&id);
        }
    }
}

// =========================================================================
// Tools: job_list, job_output, job_kill
// =========================================================================

pub struct JobListTool;

#[async_trait]
impl Tool for JobListTool {
    fn name(&self) -> &'static str {
        "job_list"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "列出当前用户运行中与近期已结束的后台受管作业及其状态与输出字节数。"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "job_list",
                "description": "列出当前用户运行中与近期已结束的后台作业及进度。",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "required": []
                }
            }
        })
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let jobs = ctx.job_registry.list_for_owner(&ctx.user_id);
        let running_count = jobs.iter().filter(|j| j.status == JobStatus::Running).count();
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "summary": format!("当前共有 {} 个后台作业（运行中 {} 个）", jobs.len(), running_count),
            "runningCount": running_count,
            "jobs": jobs
        })))
    }
}

pub struct JobOutputTool;

#[async_trait]
impl Tool for JobOutputTool {
    fn name(&self) -> &'static str {
        "job_output"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "按字节偏移增量读取指定后台作业的输出日志，支持短时阻塞等待新输出或完成（最长 15s）。"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "job_output",
                "description": "按偏移增量读取后台作业日志，支持 wait_ms 短时阻塞等待新输出或完成（默认最长 15000ms）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string", "description": "后台作业 ID，例如 shell-a1b2c3d4" },
                        "offset_bytes": { "type": "integer", "description": "可选，起始字节偏移，默认 0" },
                        "wait_ms": { "type": "integer", "description": "可选，等待新输出或结束的毫秒数（0-15000，默认 2000）" },
                        "max_bytes": { "type": "integer", "description": "可选，本次最多读取字节数（1024-65536，默认 16384）" }
                    },
                    "required": ["job_id"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let job_id = args
            .get("job_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if job_id.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少参数 job_id。",
                "recoverable": true
            })));
        }
        let offset_bytes = args
            .get("offset_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let wait_ms = args
            .get("wait_ms")
            .and_then(Value::as_u64)
            .unwrap_or(2_000)
            .min(MAX_JOB_OUTPUT_WAIT_MS);
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(16_384) as usize;

        let res = tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            r = ctx.job_registry.read_output(&ctx.user_id, job_id, offset_bytes, max_bytes, wait_ms) => r,
        };
        match res {
            Ok(val) => Ok(ToolRawResult::Json(val)),
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "job_id": job_id,
                "error": err,
                "recoverable": true
            }))),
        }
    }
}

pub struct JobKillTool;

#[async_trait]
impl Tool for JobKillTool {
    fn name(&self) -> &'static str {
        "job_kill"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "终止指定后台作业及其整个进程组（先 SIGTERM，宽限后 SIGKILL 彻底清理）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "job_kill",
                "description": "终止指定的后台作业进程组。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "job_id": { "type": "string", "description": "要终止的后台作业 ID" },
                        "reason": { "type": "string", "description": "可选，终止原因说明" }
                    },
                    "required": ["job_id"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let job_id = args
            .get("job_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if job_id.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少参数 job_id。",
                "recoverable": true
            })));
        }
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        match ctx.job_registry.kill_job(&ctx.user_id, job_id, reason).await {
            Ok(summary) => Ok(ToolRawResult::Json(json!({
                "ok": true,
                "summary": format!("后台作业 {} 已处于 {} 状态", summary.job_id, summary.status.as_str()),
                "job": summary
            }))),
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "job_id": job_id,
                "error": err,
                "recoverable": true
            }))),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::process::Stdio;
    use tokio::process::Command;

    use super::*;

    #[tokio::test]
    async fn job_registry_runs_isolates_owners_reads_output_and_kills_process_group_cleanly() {
        let reg = Arc::new(JobRegistry::new(64 * 1024, None));

        // 1. Short-lived job completes and exposes incremental output
        let child = Command::new("/bin/bash")
            .arg("-c")
            .arg("echo line1; sleep 0.05; echo line2")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let summary = reg.register_child(
            "shell",
            "user_a".into(),
            "echo line1; echo line2".into(),
            PathBuf::from("/tmp"),
            child,
            Vec::new(),
            None,
            "test".into(),
        );
        assert!(summary.job_id.starts_with("shell-"));

        // Owner isolation: user_b cannot list or read user_a's job
        assert!(reg.list_for_owner("user_b").is_empty());
        assert!(reg.read_output("user_b", &summary.job_id, 0, 4096, 100).await.is_err());

        // Read until complete
        let mut offset = 0usize;
        let mut collected = String::new();
        for _ in 0..10 {
            let v = reg
                .read_output("user_a", &summary.job_id, offset, 4096, 500)
                .await
                .unwrap();
            collected.push_str(v["output"].as_str().unwrap_or(""));
            offset = v["next_offset_bytes"].as_u64().unwrap() as usize;
            if v["status"].as_str() == Some("completed") {
                break;
            }
        }
        assert!(collected.contains("line1"));
        assert!(collected.contains("line2"));

        // 2. Long-lived job with sub-process gets killed cleanly via pgid (no orphan left alive)
        let long_child = Command::new("/bin/bash")
            .arg("-c")
            .arg("sleep 30 & echo started; wait")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let long_sum = reg.register_child(
            "shell",
            "user_a".into(),
            "sleep 30".into(),
            PathBuf::from("/tmp"),
            long_child,
            Vec::new(),
            None,
            "test".into(),
        );
        let pgid = long_sum.pgid.unwrap();
        let _ = reg
            .read_output("user_a", &long_sum.job_id, 0, 4096, 500)
            .await
            .unwrap();
        let killed = reg
            .kill_job("user_a", &long_sum.job_id, Some("unit_test_stop".into()))
            .await
            .unwrap();
        assert_eq!(killed.status, JobStatus::Killed);
        // Verify process group no longer exists (killpg with signal 0 returns ESRCH)
        tokio::time::sleep(Duration::from_millis(80)).await;
        let alive = nix::sys::signal::killpg(Pid::from_raw(pgid), None).is_ok();
        assert!(!alive, "process group {pgid} must be dead with zero orphan processes");
    }
}
