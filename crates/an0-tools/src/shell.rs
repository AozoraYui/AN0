use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use an0_config::ShellSandboxMode;
use an0_storage::PendingActionRow;
use async_trait::async_trait;
use chrono::Utc;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use uuid::Uuid;

use crate::file_access::normalize_lexically;
use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult, ToolRisk};
use crate::sandbox::{SandboxPolicy, build_sandboxed_bash_command, classify_sandbox_failure};
use crate::shell_safety::{
    classify_shell_command_risk, resolve_shell_working_directory, validate_shell_directory_safety,
};

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

const TMUX_TIMEOUT_MS: u64 = 5_000;
const PENDING_ACTION_TTL_MS: i64 = 5 * 60 * 1000;

static ANSI_OSC_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"\x1b\][\s\S]*?(?:\x07|\x1b\\)"));
static ANSI_DCS_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"\x1b[P^_][\s\S]*?\x1b\\"));
static ANSI_CSI_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"\x1b\[[0-?]*[ -/]*[@-~]"));
static ANSI_ESC_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\x1b[@-_]"));
static CTRL_CHAR_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]"));
static EXCESS_NEWLINES_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\n{4,}"));
static SESSION_NAME_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_.-]{1,64}$"));

static CONNECTION_LOSS_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)Connection to [^\s]+ closed\.?"),
        re(r"(?i)Connection closed by remote host"),
        re(r"(?i)Connection reset by peer"),
        re(r"(?i)client_loop: send disconnect"),
        re(r"(?i)(?:packet_write_wait|mux_client_request_session|write):?[^\n]{0,80}broken pipe"),
        re(r"(?i)ssh_exchange_identification"),
    ]
});

pub fn detect_shell_session_connection_state(output: &str) -> (&'static str, String) {
    for pattern in CONNECTION_LOSS_RES.iter() {
        if let Some(m) = pattern.find(output) {
            let reason: String = m.as_str().chars().take(300).collect();
            return ("disconnected", reason);
        }
    }
    ("connected", String::new())
}

pub fn sanitize_terminal_output(text: &str) -> String {
    let s1 = ANSI_OSC_RE.replace_all(text, "");
    let s2 = ANSI_DCS_RE.replace_all(&s1, "");
    let s3 = ANSI_CSI_RE.replace_all(&s2, "");
    let s4 = ANSI_ESC_RE.replace_all(&s3, "");
    let s5 = s4.replace('\r', "");
    let s6 = CTRL_CHAR_RE.replace_all(&s5, "");
    let lines = s6
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n");
    EXCESS_NEWLINES_RE
        .replace_all(&lines, "\n\n\n")
        .trim()
        .to_string()
}

fn paginate_chars(text: &str, offset_chars: usize, max_chars: usize) -> (String, usize, usize, bool) {
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    let start = offset_chars.min(total);
    let end = (start + max_chars).min(total);
    let slice: String = chars[start..end].iter().collect();
    (slice, start, end, end < total)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

async fn save_high_risk_pending_shell(
    ctx: &ToolContext,
    tool_name: &str,
    payload: Value,
    summary_text: &str,
) -> Result<ToolRawResult, ToolError> {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().timestamp_millis();
    let expires_at = now + PENDING_ACTION_TTL_MS;
    let payload_json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
    let row = PendingActionRow {
        pending_id: id.clone(),
        user_id: ctx.user_id.clone(),
        group_id: ctx.group_id.clone(),
        action_type: tool_name.to_string(),
        risk_level: "high".to_string(),
        payload_json,
        created_at: now,
        expires_at,
        claimed_until: None,
    };
    ctx.db
        .save_pending_action(row)
        .await
        .map_err(|e| ToolError::Failed(format!("保存待确认命令失败: {e}")))?;
    Ok(ToolRawResult::Json(json!({
        "ok": true,
        "pending": true,
        "needs_confirmation": true,
        "toolName": tool_name,
        "pendingId": id,
        "expiresAt": expires_at,
        "risk": "high",
        "summary": summary_text,
        "payload": payload
    })))
}

// =========================================================================
// 1. shell_exec
// =========================================================================

pub struct ShellExecTool;

#[async_trait]
impl Tool for ShellExecTool {
    fn name(&self) -> &'static str {
        "shell_exec"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "在服务器执行 Shell 命令并返回 stdout/stderr，支持工作目录安全校验、进程组超时/取消强杀和字符分页。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "shell_exec",
                "description": "在服务器执行一条 bash 命令（独立进程组 + OS 沙箱），支持 cwd、timeout_ms、run_in_background、detach_on_timeout 和输出分页。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "要执行的 Shell 命令" },
                        "cwd": { "type": "string", "description": "可选，工作目录" },
                        "timeout_ms": { "type": "integer", "description": "可选，超时毫秒数" },
                        "run_in_background": { "type": "boolean", "description": "可选，是否立即以后台受管 Job 启动并返回 job_id，默认 false" },
                        "detach_on_timeout": { "type": "boolean", "description": "可选，前台超时后是否自动转为后台受管 Job 而非强杀，默认跟随配置" },
                        "offset_chars": { "type": "integer", "description": "可选，输出分页起始字符偏移，默认 0" },
                        "max_output_chars": { "type": "integer", "description": "可选，单次返回最大字符数" }
                    },
                    "required": ["command"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if command.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少要执行的 Shell 命令 command。",
                "recoverable": true
            })));
        }
        if command.contains('\0') {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "命令包含非法 NUL 字符。"
            })));
        }

        let cfg = ctx.config.get();
        let feat = &cfg.models.features;
        let requested_cwd = args.get("cwd").and_then(Value::as_str);
        let user_msg = if !ctx.original_user_message.is_empty() {
            ctx.original_user_message.as_str()
        } else {
            ctx.user_message.as_str()
        };
        let effective_ws = ctx.effective_workspace_dir();
        let resolved_dir = resolve_shell_working_directory(
            requested_cwd,
            &effective_ws,
            &ctx.paths,
            &command,
            user_msg,
        );
        let safety = validate_shell_directory_safety(
            &command,
            &resolved_dir.directory,
            user_msg,
            &ctx.paths,
            "shell_exec",
        );
        if !safety.ok && !ctx.skip_directory_safety {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "command": command,
                "cwd": resolved_dir.directory.to_string_lossy(),
                "error": format!("{} 已阻止执行。请先向主人确认下一步应该切换到哪个目录或如何处理。", safety.reason),
                "recoverable": false,
                "needs_user_action": true
            })));
        }

        let risk = classify_shell_command_risk(&command);
        if risk == ToolRisk::High && !ctx.confirmed_pending_action {
            return save_high_risk_pending_shell(
                ctx,
                "shell_exec",
                json!({
                    "command": command,
                    "cwd": resolved_dir.directory.to_string_lossy(),
                    "userMessage": user_msg
                }),
                &format!("高风险命令等待确认：{command}"),
            )
            .await;
        }

        let default_timeout = feat.shell_exec_timeout_ms.max(1_000);
        let max_timeout = feat.shell_exec_max_timeout_ms.max(default_timeout);
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(default_timeout)
            .clamp(500, max_timeout);
        let max_output_chars = args
            .get("max_output_chars")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(feat.shell_exec_max_output_chars)
            .clamp(500, 60_000);
        let offset_chars = args
            .get("offset_chars")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);
        let max_buffer = feat.shell_exec_max_buffer.clamp(65_536, 32 * 1024 * 1024);
        let run_in_background = args
            .get("run_in_background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let detach_on_timeout = args
            .get("detach_on_timeout")
            .and_then(Value::as_bool)
            .unwrap_or(feat.shell_detach_on_timeout);

        // Resolve effective OS sandbox mode:
        // - Explicit `ctx.sandbox_mode_override` takes precedence (e.g., ReadOnly for triage/explore,
        //   or DangerFullAccess for explicit full_access / approved privilege escalation).
        // - High-risk commands explicitly confirmed by the admin bypass WorkspaceWrite restriction
        //   (e.g., `systemctl restart`, `dnf`).
        let effective_sandbox_mode = ctx.sandbox_mode_override.unwrap_or_else(|| {
            if risk == ToolRisk::High && ctx.confirmed_pending_action {
                ShellSandboxMode::DangerFullAccess
            } else {
                feat.shell_sandbox_mode
            }
        });
        // SECURITY: NEVER expose `ctx.paths.data_dir` or `config_dir` as writable in WorkspaceWrite!
        // `SandboxPolicy::for_runtime_paths` seals nested `data/database`, `data/mobile_client_db`,
        // `data/backup`, `config/`, and `~/.ssh` via post-bind `--ro-bind`/`--tmpfs`.
        let extra_writable_roots = ctx.effective_allowed_workspace_roots();
        let sandbox_policy = SandboxPolicy::for_runtime_paths(
            effective_sandbox_mode,
            &ctx.paths,
            effective_ws.clone(),
            extra_writable_roots,
            true,
            feat.sandbox_allow_unsandboxed_fallback,
        );

        let mut prepared = match build_sandboxed_bash_command(
            &command,
            &resolved_dir.directory,
            &sandbox_policy,
        ) {
            Ok(p) => p,
            Err(attr) => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "success": false,
                    "command": command,
                    "cwd": resolved_dir.directory.to_string_lossy(),
                    "code": attr.code,
                    "sandboxFailure": attr,
                    "error": attr.message,
                    "recoverable": false
                })));
            }
        };
        if let Some(ref note) = prepared.fallback_audit_note {
            tracing::warn!(%note, command = %command, "sandbox fallback audit");
        }
        let sandbox_backend = prepared.backend;
        let sandbox_mode = prepared.mode;

        let mut child = prepared
            .command
            .spawn()
            .map_err(|e| ToolError::Failed(format!("启动 bash 失败: {e}")))?;

        let spill_store = ctx.effective_spill_store();
        let spill_scope = ctx.spill_scope_key();

        // Background mode: immediately hand off child to JobRegistry and return job_id.
        if run_in_background {
            let summary = ctx.job_registry.register_child(
                "shell",
                ctx.user_id.clone(),
                command.clone(),
                resolved_dir.directory.clone(),
                child,
                Vec::new(),
                Some(spill_store),
                spill_scope,
            );
            return Ok(ToolRawResult::Json(json!({
                "ok": true,
                "success": true,
                "background": true,
                "detached": true,
                "job_id": summary.job_id,
                "status": summary.status.as_str(),
                "command": command,
                "cwd": resolved_dir.directory.to_string_lossy(),
                "sandbox": {
                    "backend": sandbox_backend.as_str(),
                    "mode": sandbox_mode.as_str()
                },
                "summary": format!("命令已转入后台运行（job_id={}），可用 job_output 查看日志或 job_kill 终止。", summary.job_id),
                "next_hints": [
                    format!("调用 job_output({{\"job_id\":\"{}\",\"offset_bytes\":0,\"wait_ms\":3000}}) 查看增量输出", summary.job_id)
                ]
            })));
        }

        let pid = child.id().map(|id| id as i32);
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let shared_stdout: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let shared_stderr: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let detach_tx_slot: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>>> =
            Arc::new(Mutex::new(None));

        let out_buf_ref = Arc::clone(&shared_stdout);
        let out_tx_slot = Arc::clone(&detach_tx_slot);
        let out_handle = tokio::spawn(async move {
            if let Some(mut p) = stdout_pipe {
                let mut chunk = [0u8; 8192];
                loop {
                    match p.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let tx_opt = out_tx_slot
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            if let Some(tx) = tx_opt {
                                let _ = tx.send(chunk[..n].to_vec());
                            } else {
                                let mut guard =
                                    out_buf_ref.lock().unwrap_or_else(|e| e.into_inner());
                                let rem = max_buffer.saturating_sub(guard.len());
                                if rem > 0 {
                                    guard.extend_from_slice(&chunk[..n.min(rem)]);
                                }
                            }
                        }
                    }
                }
            }
        });
        let err_buf_ref = Arc::clone(&shared_stderr);
        let err_tx_slot = Arc::clone(&detach_tx_slot);
        let err_handle = tokio::spawn(async move {
            if let Some(mut p) = stderr_pipe {
                let mut chunk = [0u8; 8192];
                loop {
                    match p.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let tx_opt = err_tx_slot
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            if let Some(tx) = tx_opt {
                                let _ = tx.send(chunk[..n].to_vec());
                            } else {
                                let mut guard =
                                    err_buf_ref.lock().unwrap_or_else(|e| e.into_inner());
                                let rem = max_buffer.saturating_sub(guard.len());
                                if rem > 0 {
                                    guard.extend_from_slice(&chunk[..n.min(rem)]);
                                }
                            }
                        }
                    }
                }
            }
        });

        let kill_group = |pid_opt: Option<i32>| {
            if let Some(p) = pid_opt
                && p > 0
            {
                let _ = killpg(Pid::from_raw(p), Signal::SIGKILL);
            }
        };

        let mut timed_out = false;
        let exit_status = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                kill_group(pid);
                let _ = child.kill().await;
                let _ = child.wait().await;
                out_handle.abort();
                err_handle.abort();
                return Err(ToolError::Cancelled);
            }
            res = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()) => {
                match res {
                    Ok(Ok(status)) => Some(status),
                    Ok(Err(e)) => {
                        kill_group(pid);
                        return Err(ToolError::Failed(format!("等待命令退出失败: {e}")));
                    }
                    Err(_) => {
                        if detach_on_timeout {
                            // Auto-detach long-running command into managed background Job instead of killing it,
                            // switching reader tasks over to live channel forwarding so zero trailing bytes are lost.
                            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                            *detach_tx_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
                            let mut initial = shared_stdout.lock().unwrap_or_else(|e| e.into_inner()).clone();
                            let err_init = shared_stderr.lock().unwrap_or_else(|e| e.into_inner()).clone();
                            if !err_init.is_empty() {
                                if !initial.is_empty() {
                                    initial.push(b'\n');
                                }
                                initial.extend_from_slice(&err_init);
                            }
                            let tail_preview = sanitize_terminal_output(&String::from_utf8_lossy(&initial));
                            let tail_snippet: String = tail_preview
                                .chars()
                                .rev()
                                .take(2_000)
                                .collect::<String>()
                                .chars()
                                .rev()
                                .collect();
                            let summary = ctx.job_registry.register_detached_child(
                                "shell",
                                ctx.user_id.clone(),
                                command.clone(),
                                resolved_dir.directory.clone(),
                                child,
                                initial,
                                rx,
                                Some(spill_store),
                                spill_scope,
                            );
                            return Ok(ToolRawResult::Json(json!({
                                "ok": true,
                                "success": true,
                                "partial": true,
                                "detached": true,
                                "background": true,
                                "timedOut": false,
                                "job_id": summary.job_id,
                                "status": summary.status.as_str(),
                                "command": command,
                                "cwd": resolved_dir.directory.to_string_lossy(),
                                "sandbox": {
                                    "backend": sandbox_backend.as_str(),
                                    "mode": sandbox_mode.as_str()
                                },
                                "tailOutput": tail_snippet,
                                "summary": format!("前台等待 {}ms 未结束，已自动转为后台受管作业（job_id={}）继续运行。", timeout_ms, summary.job_id),
                                "next_hints": [
                                    format!("调用 job_output({{\"job_id\":\"{}\",\"offset_bytes\":0,\"wait_ms\":5000}}) 查看后续输出，或调用 job_kill 终止", summary.job_id)
                                ]
                            })));
                        }
                        timed_out = true;
                        kill_group(pid);
                        let _ = child.kill().await;
                        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                        None
                    }
                }
            }
        };

        let _ = tokio::time::timeout(Duration::from_secs(2), out_handle).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), err_handle).await;
        let stdout_bytes = shared_stdout.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let stderr_bytes = shared_stderr.lock().unwrap_or_else(|e| e.into_inner()).clone();

        let stdout_clean = sanitize_terminal_output(&String::from_utf8_lossy(&stdout_bytes));
        let stderr_clean = sanitize_terminal_output(&String::from_utf8_lossy(&stderr_bytes));
        let spill_inline_budget = feat
            .agent_spill_inline_chars
            .min(max_output_chars)
            .max(1000);

        let (stdout_page, start_c, end_c, stdout_more, stdout_spill) = if offset_chars > 0 {
            let (s, sc, ec, more) = paginate_chars(&stdout_clean, offset_chars, max_output_chars);
            (s, sc, ec, more, None)
        } else {
            let out_spill = spill_store.spill_if_oversized(
                &ctx.user_id,
                &spill_scope,
                "shell_exec_stdout",
                &stdout_clean,
                spill_inline_budget,
            );
            let total_c = stdout_clean.chars().count();
            let more = out_spill.truncated && out_spill.spilled.is_none();
            (out_spill.inline_text, 0, total_c.min(spill_inline_budget), more, out_spill.spilled)
        };

        let stderr_budget = (spill_inline_budget / 2).max(2000);
        let stderr_spill_outcome = spill_store.spill_if_oversized(
            &ctx.user_id,
            &spill_scope,
            "shell_exec_stderr",
            &stderr_clean,
            stderr_budget,
        );
        let stderr_page = stderr_spill_outcome.inline_text;
        let stderr_more = stderr_spill_outcome.truncated && stderr_spill_outcome.spilled.is_none();
        let stderr_spill = stderr_spill_outcome.spilled;

        let exit_code = exit_status.and_then(|s| s.code());
        let ok = !timed_out && exit_code == Some(0);
        let has_more = stdout_more || stderr_more;
        let sandbox_failure = classify_sandbox_failure(
            sandbox_backend,
            sandbox_mode,
            exit_code,
            &stderr_clean,
        );
        let mut next_hints: Vec<String> = Vec::new();
        if let Some(ref sp) = stdout_spill {
            next_hints.push(sp.retrieval_hint.clone());
        }
        if let Some(ref sp) = stderr_spill {
            next_hints.push(sp.retrieval_hint.clone());
        }
        if let Some(ref sf) = sandbox_failure {
            next_hints.push(sf.message.clone());
        }

        Ok(ToolRawResult::Json(json!({
            "ok": ok,
            "success": ok,
            "verified": ok && !has_more,
            "partial": has_more,
            "recoverable": !ok,
            "command": command,
            "cwd": resolved_dir.directory.to_string_lossy(),
            "code": exit_code,
            "exitCode": exit_code,
            "timedOut": timed_out,
            "sandbox": {
                "backend": sandbox_backend.as_str(),
                "mode": sandbox_mode.as_str()
            },
            "sandboxFailure": sandbox_failure,
            "stdout": stdout_page,
            "stderr": stderr_page,
            "totalChars": stdout_clean.chars().count(),
            "spill": {
                "stdout": stdout_spill,
                "stderr": stderr_spill
            },
            "next_hints": next_hints,
            "paging": {
                "offsetChars": start_c,
                "endChars": end_c,
                "totalChars": stdout_clean.chars().count(),
                "hasMore": has_more,
                "nextOffsetChars": if stdout_more { Value::from(end_c) } else { Value::Null }
            },
            "error": if timed_out {
                format!("命令执行超过 {}ms 超时，已终止进程组", timeout_ms)
            } else if !ok {
                format!("命令退出码: {:?}", exit_code)
            } else {
                String::new()
            },
            "summary": if timed_out {
                format!("shell_exec 超时（{}ms）", timeout_ms)
            } else if ok {
                format!("shell_exec 执行成功（exit=0，输出 {} 字符）", stdout_clean.chars().count())
            } else {
                format!("shell_exec 执行失败（exit={:?}）", exit_code)
            }
        })))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("pending").and_then(Value::as_bool) == Some(true) {
            return format!(
                "\n\n【高风险命令待确认】\n{}\n请在确认后继续执行。\n【待确认结束】\n",
                v.get("summary").and_then(Value::as_str).unwrap_or("")
            );
        }
        let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let cmd = v.get("command").and_then(Value::as_str).unwrap_or("");
        let cwd = v.get("cwd").and_then(Value::as_str).unwrap_or("");
        let code = v
            .get("code")
            .and_then(Value::as_i64)
            .map(|c| c.to_string())
            .unwrap_or_else(|| "null".to_string());
        let stdout = v.get("stdout").and_then(Value::as_str).unwrap_or("");
        let stderr = v.get("stderr").and_then(Value::as_str).unwrap_or("");
        let err = v.get("error").and_then(Value::as_str).unwrap_or("");
        let mut out = format!(
            "\n\n【Shell 执行{}】\n命令: {cmd}\n目录: {cwd}\n退出码: {code}\n",
            if ok { "结果" } else { "失败" }
        );
        if !err.is_empty() && !ok {
            out.push_str(&format!("错误: {err}\n"));
        }
        if !stdout.is_empty() {
            out.push_str(&format!("标准输出:\n{stdout}\n"));
        }
        if !stderr.is_empty() {
            out.push_str(&format!("标准错误:\n{stderr}\n"));
        }
        if v.pointer("/paging/hasMore").and_then(Value::as_bool) == Some(true)
            && let Some(next_off) = v.pointer("/paging/nextOffsetChars").and_then(Value::as_u64)
        {
            out.push_str(&format!(
                "（输出未读完，如需继续查看请带 offset_chars={next_off} 重试）\n"
            ));
        }
        out.push_str("【Shell 执行结束】\n");
        out
    }
}

// =========================================================================
// 2. shell_session (persistent tmux session + anti-hallucination guard)
// =========================================================================

pub struct ShellSessionTool;

async fn exec_tmux(args: &[&str], ctx: &ToolContext) -> Result<(i32, String, String), String> {
    ctx.check_cancelled().map_err(|e| e.to_string())?;
    let fut = Command::new("tmux")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    let output = tokio::select! {
        _ = ctx.cancel.cancelled() => return Err("请求已取消".into()),
        res = tokio::time::timeout(Duration::from_millis(TMUX_TIMEOUT_MS), fut) => {
            match res {
                Ok(Ok(o)) => o,
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err("ENOENT: 未找到 tmux，请先在服务器安装 tmux。".into());
                }
                Ok(Err(e)) => return Err(format!("执行 tmux 失败: {e}")),
                Err(_) => return Err("tmux 命令超时".into()),
            }
        }
    };
    Ok((
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

fn normalize_session_name(raw: Option<&str>, default_name: &str) -> Result<String, String> {
    let val = raw.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(default_name);
    if !SESSION_NAME_RE.is_match(val) {
        return Err("Shell 会话名只能包含字母、数字、下划线、点和短横线，长度 1-64。".into());
    }
    Ok(val.to_string())
}

async fn read_pane_cwd(session: &str, fallback: &Path, ctx: &ToolContext) -> PathBuf {
    if let Ok((0, out, _)) =
        exec_tmux(&["display-message", "-p", "-t", session, "#{pane_current_path}"], ctx).await
    {
        let trimmed = out.trim();
        if !trimmed.is_empty() {
            return normalize_lexically(Path::new(trimmed));
        }
    }
    normalize_lexically(fallback)
}

async fn ensure_tmux_session(
    session: &str,
    cwd: &Path,
    ctx: &ToolContext,
) -> Result<(bool, PathBuf), String> {
    let (code, _, stderr) = exec_tmux(&["has-session", "-t", session], ctx).await?;
    if code == 0 {
        let cur = read_pane_cwd(session, cwd, ctx).await;
        return Ok((false, cur));
    }
    if code != 1 {
        return Err(if stderr.trim().is_empty() {
            format!("tmux has-session 失败 (code={code})")
        } else {
            stderr.trim().to_string()
        });
    }
    let cwd_str = cwd.to_string_lossy().into_owned();
    let (ncode, _, nerr) =
        exec_tmux(&["new-session", "-d", "-s", session, "-c", &cwd_str], ctx).await?;
    if ncode != 0 {
        return Err(if nerr.trim().is_empty() {
            format!("创建 tmux 会话失败 (code={ncode})")
        } else {
            nerr.trim().to_string()
        });
    }
    Ok((true, normalize_lexically(cwd)))
}

async fn capture_tmux_pane(
    session: &str,
    cwd: &Path,
    lines: usize,
    max_chars: usize,
    ctx: &ToolContext,
) -> Result<Value, String> {
    let (_, cur_dir) = ensure_tmux_session(session, cwd, ctx).await?;
    let start_arg = format!("-{lines}");
    let (code, stdout, stderr) =
        exec_tmux(&["capture-pane", "-t", session, "-p", "-S", &start_arg], ctx).await?;
    if code != 0 {
        return Err(if stderr.trim().is_empty() {
            format!("capture-pane 失败 (code={code})")
        } else {
            stderr.trim().to_string()
        });
    }
    let cleaned = sanitize_terminal_output(&stdout);
    let total_chars = cleaned.chars().count();
    let truncated = total_chars > max_chars;
    let output: String = if truncated {
        let skip = total_chars - max_chars;
        cleaned.chars().skip(skip).collect()
    } else {
        cleaned
    };
    let (conn_state, conn_err) = detect_shell_session_connection_state(&output);
    Ok(json!({
        "ok": true,
        "sessionName": session,
        "currentDirectory": cur_dir.to_string_lossy(),
        "lines": lines,
        "output": output,
        "connectionState": conn_state,
        "connectionError": conn_err,
        "truncated": truncated,
        "totalChars": total_chars
    }))
}

fn meaningful_output_delta(before: &str, after: &str, input: &str) -> String {
    let b = before.trim_end();
    let a = after.trim_end();
    if a.is_empty() || a == b {
        return String::new();
    }
    let delta = if let Some(rest) = a.strip_prefix(b) {
        rest.to_string()
    } else {
        let b_tail: String = b.chars().rev().take(2000).collect();
        let a_tail_chars: Vec<char> = a.chars().collect();
        let a_tail: String = a_tail_chars
            .iter()
            .skip(a_tail_chars.len().saturating_sub(2000))
            .collect();
        let b_tail_fwd: String = b_tail.chars().rev().collect();
        if b_tail_fwd == a_tail {
            return String::new();
        }
        a_tail
    };
    let cleaned_delta = delta.replace('\r', "").trim().to_string();
    if cleaned_delta.is_empty() {
        return String::new();
    }
    let cleaned_input = input.replace('\r', "").trim().to_string();
    if cleaned_input.is_empty() {
        return cleaned_delta;
    }
    if cleaned_delta == cleaned_input {
        return String::new();
    }
    if let Some(rem) = cleaned_delta.strip_prefix(&cleaned_input)
        && rem.trim().is_empty()
    {
        return String::new();
    }
    cleaned_delta
}

#[async_trait]
impl Tool for ShellSessionTool {
    fn name(&self) -> &'static str {
        "shell_session"
    }

    fn is_concurrency_safe(&self, args: &Value) -> bool {
        matches!(
            args.get("action")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref(),
            Some("status" | "read" | "capture")
        )
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "操作持久 tmux Shell 会话（默认 ai-shell），支持 status/read/send/interrupt/clear/restart/close 及 SSH 断连防幻觉检测。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "shell_session",
                "description": "读写或管理持久 tmux Shell 会话。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["status", "read", "send", "interrupt", "clear", "restart", "close"], "description": "操作类型" },
                        "session_name": { "type": "string", "description": "可选，会话名，默认 ai-shell" },
                        "input": { "type": "string", "description": "action=send 时要输入的命令或文本" },
                        "enter": { "type": "boolean", "description": "action=send 时是否按回车，默认 true" },
                        "cwd": { "type": "string", "description": "可选，新建或发送时的目录" },
                        "lines": { "type": "integer", "description": "捕获历史行数（20-2000）" },
                        "read_after_send": { "type": "boolean", "description": "发送后是否等待并回读窗口输出，默认 true" }
                    },
                    "required": ["action"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let cfg = ctx.config.get();
        let feat = &cfg.models.features;
        // Enforce ReadOnly sandbox guard on tmux sessions (tmux runs outside bwrap).
        let effective_sandbox_mode = ctx
            .sandbox_mode_override
            .unwrap_or(feat.shell_sandbox_mode);
        if effective_sandbox_mode == ShellSandboxMode::ReadOnly
            && !matches!(action.as_str(), "status" | "read" | "capture")
        {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "code": "SANDBOX_READ_ONLY_DENIED",
                "error": format!("当前会话处于 ReadOnly 沙箱模式，禁止通过 shell_session 执行写操作 `{action}`。"),
                "recoverable": false
            })));
        }
        let session = match normalize_session_name(
            args.get("session_name").and_then(Value::as_str),
            &feat.shell_session_name,
        ) {
            Ok(s) => s,
            Err(e) => return Ok(ToolRawResult::Json(json!({ "ok": false, "error": e, "recoverable": true }))),
        };
        let cwd = args
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| ctx.effective_workspace_dir());
        let lines = args
            .get("lines")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(feat.shell_session_capture_lines)
            .clamp(20, 2000);
        let max_chars = feat.shell_session_max_output_chars.max(1000);

        // In ReadOnly mode, do NOT auto-create a new tmux session; only inspect an existing one.
        if effective_sandbox_mode == ShellSandboxMode::ReadOnly
            && matches!(action.as_str(), "status" | "read" | "capture")
        {
            match exec_tmux(&["has-session", "-t", &session], ctx).await {
                Ok((0, _, _)) => {}
                _ => {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": true,
                        "verified": true,
                        "action": action,
                        "sessionName": session,
                        "exists": false,
                        "summary": format!("ReadOnly 模式下未检测到已存在的 tmux 会话 {session}（未自动创建）。")
                    })));
                }
            }
        }

        match action.as_str() {
            "status" => match ensure_tmux_session(&session, &cwd, ctx).await {
                Ok((created, cur)) => Ok(ToolRawResult::Json(json!({
                    "ok": true,
                    "verified": true,
                    "action": "status",
                    "sessionName": session,
                    "created": created,
                    "currentDirectory": cur.to_string_lossy(),
                    "summary": format!("tmux 会话 {session} 运行正常（目录：{}）", cur.display())
                }))),
                Err(e) => Ok(ToolRawResult::Json(json!({ "ok": false, "sessionName": session, "error": e }))),
            },
            "read" => match capture_tmux_pane(&session, &cwd, lines, max_chars, ctx).await {
                Ok(mut snap) => {
                    snap["action"] = json!("read");
                    snap["verified"] = json!(true);
                    Ok(ToolRawResult::Json(snap))
                }
                Err(e) => Ok(ToolRawResult::Json(json!({ "ok": false, "sessionName": session, "error": e }))),
            },
            "interrupt" => {
                if let Err(e) = ensure_tmux_session(&session, &cwd, ctx).await {
                    return Ok(ToolRawResult::Json(json!({ "ok": false, "error": e })));
                }
                match exec_tmux(&["send-keys", "-t", &session, "C-c"], ctx).await {
                    Ok((0, _, _)) => Ok(ToolRawResult::Json(json!({
                        "ok": true,
                        "verified": true,
                        "action": "interrupt",
                        "sessionName": session,
                        "summary": format!("已向 tmux 会话 {session} 发送 Ctrl-C")
                    }))),
                    Ok((_, _, err)) => Ok(ToolRawResult::Json(json!({ "ok": false, "error": err }))),
                    Err(e) => Ok(ToolRawResult::Json(json!({ "ok": false, "error": e }))),
                }
            }
            "clear" => {
                if let Err(e) = ensure_tmux_session(&session, &cwd, ctx).await {
                    return Ok(ToolRawResult::Json(json!({ "ok": false, "error": e })));
                }
                let _ = exec_tmux(&["send-keys", "-t", &session, "C-l"], ctx).await;
                let _ = exec_tmux(&["clear-history", "-t", &session], ctx).await;
                Ok(ToolRawResult::Json(json!({
                    "ok": true,
                    "verified": true,
                    "action": "clear",
                    "sessionName": session,
                    "summary": format!("已清空 tmux 会话 {session} 历史缓冲区")
                })))
            }
            "restart" => {
                let _ = exec_tmux(&["kill-session", "-t", &session], ctx).await;
                match ensure_tmux_session(&session, &cwd, ctx).await {
                    Ok((_, cur)) => Ok(ToolRawResult::Json(json!({
                        "ok": true,
                        "verified": true,
                        "action": "restart",
                        "sessionName": session,
                        "currentDirectory": cur.to_string_lossy(),
                        "summary": format!("已重启 tmux 会话 {session}")
                    }))),
                    Err(e) => Ok(ToolRawResult::Json(json!({ "ok": false, "error": e }))),
                }
            }
            "close" => match exec_tmux(&["kill-session", "-t", &session], ctx).await {
                Ok((0, _, _)) => Ok(ToolRawResult::Json(json!({
                    "ok": true,
                    "verified": true,
                    "action": "close",
                    "closed": true,
                    "sessionName": session,
                    "summary": format!("已关闭 tmux 会话 {session}")
                }))),
                Ok((1, _, _)) => Ok(ToolRawResult::Json(json!({
                    "ok": true,
                    "verified": true,
                    "action": "close",
                    "closed": false,
                    "sessionName": session,
                    "summary": format!("tmux 会话 {session} 不存在，无需关闭")
                }))),
                Ok((_, _, err)) => Ok(ToolRawResult::Json(json!({ "ok": false, "error": err }))),
                Err(e) => Ok(ToolRawResult::Json(json!({ "ok": false, "error": e }))),
            },
            "send" => {
                let input = args
                    .get("input")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if input.trim().is_empty() {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": "缺少要发送到 Shell 会话的 input。",
                        "recoverable": true
                    })));
                }
                if input.chars().count() > 4000 || input.contains('\0') {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": "输入过长（上限 4000 字符）或包含非法 NUL 字符。"
                    })));
                }
                let enter = args.get("enter").and_then(Value::as_bool).unwrap_or(true);
                let user_msg = if !ctx.original_user_message.is_empty() {
                    ctx.original_user_message.as_str()
                } else {
                    ctx.user_message.as_str()
                };
                if enter && classify_shell_command_risk(&input) == ToolRisk::High && !ctx.confirmed_pending_action {
                    return save_high_risk_pending_shell(
                        ctx,
                        "shell_session",
                        json!({ "action": "send", "session_name": session, "input": input, "enter": enter }),
                        &format!("高风险 tmux 命令等待确认：{input}"),
                    )
                    .await;
                }

                let (_, pane_cwd) = match ensure_tmux_session(&session, &cwd, ctx).await {
                    Ok(v) => v,
                    Err(e) => return Ok(ToolRawResult::Json(json!({ "ok": false, "error": e }))),
                };
                let resolved_dir = resolve_shell_working_directory(
                    args.get("cwd").and_then(Value::as_str),
                    &pane_cwd,
                    &ctx.paths,
                    &input,
                    user_msg,
                );
                let input_to_send = if resolved_dir.auto_selected {
                    format!(
                        "cd {} && {}",
                        shell_quote(&resolved_dir.directory.to_string_lossy()),
                        input
                    )
                } else {
                    input.clone()
                };
                let safety = validate_shell_directory_safety(
                    &input_to_send,
                    &pane_cwd,
                    user_msg,
                    &ctx.paths,
                    "shell_session",
                );
                if !safety.ok && !ctx.skip_directory_safety {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "sessionName": session,
                        "input": input,
                        "currentDirectory": pane_cwd.to_string_lossy(),
                        "error": format!("{} 已停止输入，命令没有发送到 tmux。请先向主人确认下一步应该切换到哪个目录或如何处理。", safety.reason),
                        "needs_user_action": true
                    })));
                }

                let before_snap = if enter {
                    capture_tmux_pane(&session, &cwd, lines, max_chars, ctx)
                        .await
                        .ok()
                } else {
                    None
                };
                if let Some(ref b) = before_snap
                    && b.get("connectionState").and_then(Value::as_str) == Some("disconnected")
                {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "operationOk": false,
                        "sessionName": session,
                        "input": input,
                        "connectionState": "disconnected",
                        "connectionError": b.get("connectionError").and_then(Value::as_str).unwrap_or(""),
                        "commandOutcome": "unknown",
                        "recoverable": true,
                        "needs_user_action": true,
                        "error": "当前 tmux 窗口仍显示远端 Shell/SSH 连接已断开，未发送新命令。请先重新建立连接。",
                        "summary": "远端 Shell/SSH 连接尚未恢复，命令没有发送到 tmux",
                        "next_hints": ["请先重新建立远端 SSH/Shell 连接，再重新执行目标命令。"],
                        "output": b.get("output").and_then(Value::as_str).unwrap_or("")
                    })));
                }

                if let Err(e) = exec_tmux(&["send-keys", "-t", &session, "-l", "--", &input_to_send], ctx).await {
                    return Ok(ToolRawResult::Json(json!({ "ok": false, "error": e })));
                }
                if enter
                    && let Err(e) = exec_tmux(&["send-keys", "-t", &session, "C-m"], ctx).await
                {
                    return Ok(ToolRawResult::Json(json!({ "ok": false, "error": e })));
                }

                let read_after_send = args
                    .get("read_after_send")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
                    && enter;
                let before_out = before_snap
                    .as_ref()
                    .and_then(|v| v.get("output").and_then(Value::as_str))
                    .unwrap_or("");
                let mut latest_snap: Option<Value> = None;
                let mut output_delta = String::new();
                let mut wait_timed_out = false;

                if read_after_send {
                    let delay_ms = feat.shell_session_after_send_delay_ms.min(10_000);
                    let timeout_ms = feat.shell_session_after_send_timeout_ms;
                    let poll_ms = feat.shell_session_after_send_poll_ms.clamp(250, 5_000);
                    let started = Instant::now();
                    if delay_ms > 0 {
                        tokio::select! {
                            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
                            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                        }
                    }
                    loop {
                        match capture_tmux_pane(&session, &cwd, lines, max_chars, ctx).await {
                            Ok(snap) => {
                                let after_out =
                                    snap.get("output").and_then(Value::as_str).unwrap_or("");
                                let delta = meaningful_output_delta(before_out, after_out, &input_to_send);
                                latest_snap = Some(snap);
                                if !delta.is_empty() {
                                    output_delta = delta;
                                    break;
                                }
                            }
                            Err(_) => {
                                latest_snap = None;
                                break;
                            }
                        }
                        if started.elapsed() >= Duration::from_millis(timeout_ms) {
                            wait_timed_out = true;
                            break;
                        }
                        tokio::select! {
                            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
                            _ = tokio::time::sleep(Duration::from_millis(poll_ms)) => {}
                        }
                    }
                }

                let final_out = latest_snap
                    .as_ref()
                    .and_then(|v| v.get("output").and_then(Value::as_str))
                    .unwrap_or("");
                let combined_obs = format!("{output_delta}\n{final_out}");
                let (conn_state, conn_err) = detect_shell_session_connection_state(&combined_obs);
                let conn_lost = conn_state == "disconnected";
                let read_failed = enter && (!read_after_send || latest_snap.is_none());
                let outcome_unknown = conn_lost || wait_timed_out || read_failed;

                Ok(ToolRawResult::Json(json!({
                    "ok": !outcome_unknown,
                    "operationOk": true,
                    "action": "send",
                    "sessionName": session,
                    "input": input,
                    "executedInput": input_to_send,
                    "output": final_out,
                    "outputDelta": output_delta,
                    "connectionState": conn_state,
                    "connectionError": conn_err,
                    "commandOutcome": if outcome_unknown { "unknown" } else { "observed" },
                    "recoverable": outcome_unknown,
                    "needs_user_action": outcome_unknown,
                    "error": if conn_lost {
                        "远端 Shell 连接已断开；本次命令的执行结果无法确认。"
                    } else if wait_timed_out {
                        "等待 tmux 输出超时；本次命令是否完成无法确认。"
                    } else if read_failed {
                        "命令已发送，但 tmux 窗口回读失败；本次命令是否完成无法确认。"
                    } else {
                        ""
                    },
                    "summary": if conn_lost {
                        "tmux 已接收命令，但远端 Shell 连接已断开，命令结果无法确认"
                    } else if wait_timed_out {
                        "tmux 已接收命令，但等待窗口输出超时，命令结果无法确认"
                    } else if read_failed {
                        "tmux 已接收命令，但窗口回读失败，命令结果无法确认"
                    } else {
                        "tmux 已接收命令并读取到窗口输出"
                    },
                    "next_hints": if conn_lost {
                        vec!["请先重新建立远端 SSH/Shell 连接，再重新执行目标命令；不能据此判断服务器发生了重启。"]
                    } else if outcome_unknown {
                        vec!["请用 action=read 查看 tmux 当前状态；确认命令是否完成前不要重复执行可能产生副作用的命令。"]
                    } else {
                        Vec::<&str>::new()
                    }
                })))
            }
            _ => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "不支持的 action，仅支持 status/read/send/interrupt/clear/restart/close。",
                "recoverable": true
            }))),
        }
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("pending").and_then(Value::as_bool) == Some(true) {
            return format!(
                "\n\n【高风险 tmux 命令待确认】\n{}\n【待确认结束】\n",
                v.get("summary").and_then(Value::as_str).unwrap_or("")
            );
        }
        let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let session = v.get("sessionName").and_then(Value::as_str).unwrap_or("");
        let action = v.get("action").and_then(Value::as_str).unwrap_or("");
        let output = v.get("output").and_then(Value::as_str).unwrap_or("");
        let err = v.get("error").and_then(Value::as_str).unwrap_or("");
        let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
        let mut text = format!(
            "\n\n【tmux 会话结果】\n会话: {session} · 动作: {action} · 状态: {}\n",
            if ok { "成功" } else { "异常/未知" }
        );
        if !summary.is_empty() {
            text.push_str(&format!("说明: {summary}\n"));
        }
        if !err.is_empty() {
            text.push_str(&format!("提示: {err}\n"));
        }
        if !output.is_empty() {
            text.push_str(&format!("窗口输出:\n{output}\n"));
        }
        text.push_str("【tmux 会话结束】\n");
        text
    }
}
