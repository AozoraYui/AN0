use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;

use an0_config::ShellSandboxMode;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

/// Which OS sandbox backend was selected or requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackend {
    /// `bubblewrap` (`bwrap`) mount-namespace isolation (zero `unsafe` code, kernel mount-RO enforced).
    Bwrap,
    /// Linux kernel Landlock LSM (detected via `/sys/kernel/security/lsm`).
    Landlock,
    /// Explicitly bypassed (`DangerFullAccess`) or explicitly allowed fallback.
    Unsandboxed,
}

impl SandboxBackend {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Bwrap => "bwrap",
            Self::Landlock => "landlock",
            Self::Unsandboxed => "unsandboxed",
        }
    }
}

/// Sandbox execution policy passed when building a sandboxed shell command.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub mode: ShellSandboxMode,
    /// Primary workspace directory (writable in `WorkspaceWrite` mode).
    pub workspace_root: PathBuf,
    /// Extra writable roots (e.g., `/tmp`, `target/`, session scratch dir).
    pub additional_writable_roots: Vec<PathBuf>,
    /// Whether to allow falling back to unsandboxed execution when no OS sandbox backend
    /// is available on the host. Default `false` (fail-closed).
    pub allow_unsandboxed_fallback: bool,
}

/// Precise failure attribution distinguishing sandbox runner failure vs. sandbox policy denial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxFailureKind {
    /// The sandbox itself is unavailable on this host (fail-closed).
    SandboxUnavailable,
    /// The sandbox runner (`bwrap`) failed to start or mount namespaces.
    RunnerFailure,
    /// The sandbox worked as intended and the kernel blocked an unauthorized write/access (`EACCES`/`EROFS`).
    SandboxDenial,
}

impl SandboxFailureKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SandboxUnavailable => "sandbox_unavailable",
            Self::RunnerFailure => "runner_failure",
            Self::SandboxDenial => "sandbox_denial",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxFailureAttribution {
    pub kind: SandboxFailureKind,
    pub code: String,
    pub message: String,
}

/// Prepared sandboxed `tokio::process::Command` plus metadata for observability & attribution.
pub struct PreparedSandboxedCommand {
    pub command: Command,
    pub backend: SandboxBackend,
    pub mode: ShellSandboxMode,
    pub fallback_audit_note: Option<String>,
}

static RUNNER_FAILURE_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)bwrap:\s*(?:setting up uid map|No permissions to creating new namespace|Can't bind mount|execvp|Creating new namespace failed|unshare)"),
        re(r"(?i)landlock_create_ruleset failed|landlock_restrict_self failed"),
    ]
});

static SANDBOX_DENIAL_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)Read-only file system"),
        re(r"(?i)Permission denied"),
        re(r"(?i)Operation not permitted"),
        re(r"只读文件系统|权限不够|不允许的操作"),
        re(r"(?i)\bEROFS\b|\bEACCES\b"),
    ]
});

/// Attribute a non-zero command exit under an active sandbox to either `runner_failure` or
/// `sandbox_denial`, returning `None` for ordinary command failures (e.g. compiler/test errors).
pub fn classify_sandbox_failure(
    backend: SandboxBackend,
    mode: ShellSandboxMode,
    exit_code: Option<i32>,
    stderr: &str,
) -> Option<SandboxFailureAttribution> {
    if backend == SandboxBackend::Unsandboxed || mode == ShellSandboxMode::DangerFullAccess {
        return None;
    }
    if exit_code == Some(0) {
        return None;
    }
    for pat in RUNNER_FAILURE_RES.iter() {
        if pat.is_match(stderr) {
            return Some(SandboxFailureAttribution {
                kind: SandboxFailureKind::RunnerFailure,
                code: "SANDBOX_RUNNER_FAILURE".into(),
                message: format!(
                    "沙箱运行器（{}）启动或挂载失败，而非命令业务逻辑报错。",
                    backend.as_str()
                ),
            });
        }
    }
    for pat in SANDBOX_DENIAL_RES.iter() {
        if pat.is_match(stderr) {
            return Some(SandboxFailureAttribution {
                kind: SandboxFailureKind::SandboxDenial,
                code: "SANDBOX_DENIAL".into(),
                message: format!(
                    "OS 沙箱（{} / {}）已内核级拦截越权写入或受保护路径访问。",
                    backend.as_str(),
                    mode.as_str()
                ),
            });
        }
    }
    None
}

/// Probe host capabilities for Linux Landlock LSM and `bwrap` binary (100% safe Rust).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSandboxCapabilities {
    pub landlock_active: bool,
    pub bwrap_path: Option<PathBuf>,
}

pub fn probe_host_sandbox_capabilities() -> HostSandboxCapabilities {
    HostSandboxCapabilities {
        landlock_active: detect_landlock_lsm(),
        bwrap_path: find_bwrap_binary(),
    }
}

fn detect_landlock_lsm() -> bool {
    std::fs::read_to_string("/sys/kernel/security/lsm")
        .map(|s| s.split(',').any(|item| item.trim() == "landlock"))
        .unwrap_or(false)
}

fn find_bwrap_binary() -> Option<PathBuf> {
    for candidate in ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"] {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let p = dir.join("bwrap");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Build a `tokio::process::Command` running `/bin/bash -c <script>` in `cwd` under the requested
/// `SandboxPolicy`. Follows strict Fail-Closed semantics: if `ReadOnly` or `WorkspaceWrite` is
/// requested and no OS sandbox backend is available, returns `Err(SandboxFailureAttribution)`
/// unless `allow_unsandboxed_fallback` is explicitly `true`.
pub fn build_sandboxed_bash_command(
    script: &str,
    cwd: &Path,
    policy: &SandboxPolicy,
) -> Result<PreparedSandboxedCommand, SandboxFailureAttribution> {
    if policy.mode == ShellSandboxMode::DangerFullAccess {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg("-c")
            .arg(script)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        return Ok(PreparedSandboxedCommand {
            command: cmd,
            backend: SandboxBackend::Unsandboxed,
            mode: policy.mode,
            fallback_audit_note: None,
        });
    }

    let caps = probe_host_sandbox_capabilities();

    // Use `bwrap` (bubblewrap) mount-namespace isolation:
    // - Mounts `/` read-only (`--ro-bind / /`), `/dev` minimal device nodes (`--dev /dev`),
    //   `/proc` (`--proc /proc`), and kills child if parent dies (`--die-with-parent`).
    // - In `ReadOnly` mode: zero writable bind mounts (only `/dev/null` etc. inside `--dev /dev`).
    // - In `WorkspaceWrite` mode: selectively bind-mounts only `workspace_root` and explicit
    //   `additional_writable_roots` as writable; the rest of the filesystem stays kernel `EROFS`.
    if let Some(bwrap) = caps.bwrap_path {
        let mut cmd = Command::new(bwrap);
        cmd.arg("--ro-bind")
            .arg("/")
            .arg("/")
            .arg("--dev")
            .arg("/dev")
            .arg("--proc")
            .arg("/proc")
            .arg("--die-with-parent");
        if policy.mode == ShellSandboxMode::WorkspaceWrite {
            for root in collect_writable_roots(policy, cwd) {
                if root.exists() {
                    cmd.arg("--bind").arg(&root).arg(&root);
                }
            }
        }
        cmd.arg("--chdir")
            .arg(cwd)
            .arg("--")
            .arg("/bin/bash")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        return Ok(PreparedSandboxedCommand {
            command: cmd,
            backend: SandboxBackend::Bwrap,
            mode: policy.mode,
            fallback_audit_note: None,
        });
    }

    // Fail-closed unless administrator explicitly opted into unsandboxed fallback.
    if policy.allow_unsandboxed_fallback {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg("-c")
            .arg(script)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        return Ok(PreparedSandboxedCommand {
            command: cmd,
            backend: SandboxBackend::Unsandboxed,
            mode: policy.mode,
            fallback_audit_note: Some(format!(
                "SANDBOX_FALLBACK_AUDIT: host lacks bwrap (landlock_lsm={}); executed unsandboxed under explicit sandbox_allow_unsandboxed_fallback=true (requested mode={})",
                caps.landlock_active,
                policy.mode.as_str()
            )),
        });
    }

    Err(SandboxFailureAttribution {
        kind: SandboxFailureKind::SandboxUnavailable,
        code: "SANDBOX_UNAVAILABLE".into(),
        message: format!(
            "策略要求 OS 沙箱模式 `{}`，但当前宿主未找到可用的 bwrap 沙箱（landlock_lsm={}），且未开启 sandbox_allow_unsandboxed_fallback，已按 Fail-Closed 原则拒绝执行。",
            policy.mode.as_str(),
            caps.landlock_active
        ),
    })
}

fn collect_writable_roots(policy: &SandboxPolicy, cwd: &Path) -> Vec<PathBuf> {
    if policy.mode != ShellSandboxMode::WorkspaceWrite {
        return Vec::new();
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        let canon = std::fs::canonicalize(&p).unwrap_or(p);
        if !roots.contains(&canon) {
            roots.push(canon);
        }
    };
    if policy.workspace_root.exists() {
        push_unique(policy.workspace_root.clone());
    }
    if cwd.exists() && cwd.starts_with(&policy.workspace_root) {
        push_unique(cwd.to_path_buf());
    }
    for extra in &policy.additional_writable_roots {
        if extra.exists() {
            push_unique(extra.clone());
        }
    }
    roots
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn linux_sandbox_readonly_blocks_writes_and_workspace_write_isolates_outside() {
        let caps = probe_host_sandbox_capabilities();
        if caps.bwrap_path.is_none() {
            // Host has no bwrap; verify fail-closed behavior.
            let tmp = TempDir::new().unwrap();
            let err = build_sandboxed_bash_command(
                "echo hi",
                tmp.path(),
                &SandboxPolicy {
                    mode: ShellSandboxMode::ReadOnly,
                    workspace_root: tmp.path().to_path_buf(),
                    additional_writable_roots: Vec::new(),
                    allow_unsandboxed_fallback: false,
                },
            )
            .err()
            .expect("expected fail-closed error");
            assert_eq!(err.kind, SandboxFailureKind::SandboxUnavailable);
            return;
        }

        let ws = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let outside_probe = outside.path().join("escaped.txt");
        let inside_probe = ws.path().join("allowed.txt");

        // 1. ReadOnly mode MUST block writing even inside workspace & /tmp
        let mut ro = build_sandboxed_bash_command(
            &format!("touch '{}'", inside_probe.display()),
            ws.path(),
            &SandboxPolicy {
                mode: ShellSandboxMode::ReadOnly,
                workspace_root: ws.path().to_path_buf(),
                additional_writable_roots: Vec::new(),
                allow_unsandboxed_fallback: false,
            },
        )
        .unwrap();
        let ro_out = ro.command.output().await.unwrap();
        assert!(
            !ro_out.status.success(),
            "ReadOnly sandbox must block touch; backend={:?}",
            ro.backend
        );
        assert!(!inside_probe.exists());
        let ro_stderr = String::from_utf8_lossy(&ro_out.stderr);
        let attr = classify_sandbox_failure(
            ro.backend,
            ro.mode,
            ro_out.status.code(),
            &ro_stderr,
        )
        .expect("expected sandbox_denial attribution");
        assert_eq!(attr.kind, SandboxFailureKind::SandboxDenial);

        // 2. WorkspaceWrite mode allows writes inside workspace_root
        let mut ww_in = build_sandboxed_bash_command(
            &format!("echo ok > '{}'", inside_probe.display()),
            ws.path(),
            &SandboxPolicy {
                mode: ShellSandboxMode::WorkspaceWrite,
                workspace_root: ws.path().to_path_buf(),
                additional_writable_roots: Vec::new(),
                allow_unsandboxed_fallback: false,
            },
        )
        .unwrap();
        let in_out = ww_in.command.output().await.unwrap();
        assert!(
            in_out.status.success(),
            "WorkspaceWrite must allow writing inside workspace: stderr={}",
            String::from_utf8_lossy(&in_out.stderr)
        );
        assert!(inside_probe.exists());

        // 3. WorkspaceWrite mode MUST block writes outside workspace_root
        let mut ww_out = build_sandboxed_bash_command(
            &format!("touch '{}'", outside_probe.display()),
            ws.path(),
            &SandboxPolicy {
                mode: ShellSandboxMode::WorkspaceWrite,
                workspace_root: ws.path().to_path_buf(),
                additional_writable_roots: Vec::new(),
                allow_unsandboxed_fallback: false,
            },
        )
        .unwrap();
        let out_res = ww_out.command.output().await.unwrap();
        assert!(
            !out_res.status.success(),
            "WorkspaceWrite must block writes outside workspace"
        );
        assert!(!outside_probe.exists());
        let out_stderr = String::from_utf8_lossy(&out_res.stderr);
        let out_attr = classify_sandbox_failure(
            ww_out.backend,
            ww_out.mode,
            out_res.status.code(),
            &out_stderr,
        )
        .expect("expected sandbox_denial attribution for outside write");
        assert_eq!(out_attr.kind, SandboxFailureKind::SandboxDenial);
    }

    #[test]
    fn failure_attribution_separates_runner_failure_from_sandbox_denial() {
        let rf = classify_sandbox_failure(
            SandboxBackend::Bwrap,
            ShellSandboxMode::WorkspaceWrite,
            Some(1),
            "bwrap: Creating new namespace failed: Operation not permitted",
        )
        .unwrap();
        assert_eq!(rf.kind, SandboxFailureKind::RunnerFailure);

        let sd = classify_sandbox_failure(
            SandboxBackend::Bwrap,
            ShellSandboxMode::ReadOnly,
            Some(1),
            "touch: 无法 touch '/tmp/x': 只读文件系统",
        )
        .unwrap();
        assert_eq!(sd.kind, SandboxFailureKind::SandboxDenial);

        assert!(classify_sandbox_failure(
            SandboxBackend::Bwrap,
            ShellSandboxMode::WorkspaceWrite,
            Some(101),
            "error[E0425]: cannot find value `foo` in this scope",
        )
        .is_none());
    }
}
