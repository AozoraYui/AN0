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

/// Sandbox execution policy passed when building a sandboxed shell or verifier command.
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub mode: ShellSandboxMode,
    /// Primary workspace directory (writable in `WorkspaceWrite` mode).
    pub workspace_root: PathBuf,
    /// Extra writable roots (e.g., active worktree, explicit allowed workspace roots).
    /// NEVER include `data_dir` or `config_dir`.
    pub additional_writable_roots: Vec<PathBuf>,
    /// Protected directories re-bound read-only AFTER writable binds (e.g. `data_dir` when nested
    /// inside `workspace_root`) so databases and backups cannot be mutated.
    pub protected_ro_paths: Vec<PathBuf>,
    /// Sensitive directories masked with empty `--tmpfs` AFTER writable binds (e.g. `config_dir`,
    /// `data/database`, `data/mobile_client_db`, `~/.ssh`) so secrets/DBs are neither readable nor writable.
    pub masked_paths: Vec<PathBuf>,
    /// Whether network access is permitted inside the sandbox (`false` adds `--unshare-net`).
    /// Always forced to `false` in `ReadOnly` mode.
    pub allow_network: bool,
    /// Whether to allow falling back to unsandboxed execution when no OS sandbox backend
    /// is available on the host. Default `false` (fail-closed).
    pub allow_unsandboxed_fallback: bool,
}

impl SandboxPolicy {
    /// Construct a hardened policy for AN0 runtime paths that protects `data_dir` and masks
    /// database/config directories even when they live inside `workspace_root`.
    pub fn for_runtime_paths(
        mode: ShellSandboxMode,
        paths: &an0_config::RuntimePaths,
        workspace_root: PathBuf,
        additional_writable_roots: Vec<PathBuf>,
        allow_network: bool,
        allow_unsandboxed_fallback: bool,
    ) -> Self {
        let mut protected_ro_paths = vec![paths.data_dir.clone()];
        let mut masked_paths = vec![
            paths.config_dir.clone(),
            paths.data_dir.join("database"),
            paths.data_dir.join("mobile_client_db"),
            paths.data_dir.join("backup"),
        ];
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            masked_paths.push(PathBuf::from(home.trim()).join(".ssh"));
        }
        // Never allow protected paths to sneak into writable roots.
        let filtered_extra: Vec<PathBuf> = additional_writable_roots
            .into_iter()
            .filter(|p| p != &paths.data_dir && p != &paths.config_dir)
            .collect();
        protected_ro_paths.retain(|p| p.exists());
        masked_paths.retain(|p| p.is_dir());
        Self {
            mode,
            workspace_root,
            additional_writable_roots: filtered_extra,
            protected_ro_paths,
            masked_paths,
            allow_network: allow_network && mode != ShellSandboxMode::ReadOnly,
            allow_unsandboxed_fallback,
        }
    }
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

fn is_sensitive_env_name(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    [
        "API_KEY",
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "PRIVATE_KEY",
        "CREDENTIAL",
        "COOKIE",
        "AUTH_HEADER",
        "AUTHORIZATION",
    ]
    .iter()
    .any(|kw| u.contains(kw))
}

/// Build a `tokio::process::Command` running `/bin/bash -c <script>` in `cwd` under the requested
/// `SandboxPolicy`. Follows strict Fail-Closed semantics: if `ReadOnly` or `WorkspaceWrite` is
/// requested and no OS sandbox backend is available, returns `Err(SandboxFailureAttribution)`
/// unless `allow_unsandboxed_fallback` is explicitly `true`.
///
/// Note: Because the workspace enforces `unsafe_code = "forbid"`, OS isolation uses `bubblewrap`
/// (`bwrap`) mount + PID (+ optional net) namespaces rather than `CommandExt::pre_exec` Landlock
/// syscalls. `detect_landlock_lsm()` is surfaced purely as host kernel diagnostics.
pub fn build_sandboxed_bash_command(
    script: &str,
    cwd: &Path,
    policy: &SandboxPolicy,
) -> Result<PreparedSandboxedCommand, SandboxFailureAttribution> {
    build_sandboxed_program_command("/bin/bash", &["-c", script], cwd, policy)
}

/// Build a `tokio::process::Command` executing `program` with `args` inside `cwd` under `policy`.
/// Used by both `shell_exec` and `workspace_verify` so build/lint subprocesses (`cargo`, `gradlew`,
/// `node`, `python3`) are constrained by the same Fail-Closed OS sandbox boundaries.
pub fn build_sandboxed_program_command(
    program: &str,
    args: &[&str],
    cwd: &Path,
    policy: &SandboxPolicy,
) -> Result<PreparedSandboxedCommand, SandboxFailureAttribution> {
    if policy.mode == ShellSandboxMode::DangerFullAccess {
        let mut cmd = Command::new(program);
        cmd.args(args)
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

    // Use `bwrap` (bubblewrap) mount + PID (+ optional net) namespace isolation:
    // 1. Mounts `/` read-only (`--ro-bind / /`), minimal `/dev`, `/proc`, `--unshare-pid`, `--die-with-parent`.
    // 2. Isolates network (`--unshare-net`) when `ReadOnly` or `!policy.allow_network`.
    // 3. In `WorkspaceWrite`: mounts an ephemeral private `--tmpfs /tmp` (when workspace isn't inside `/tmp`)
    //    and selectively bind-mounts only `workspace_root` and explicit `additional_writable_roots`.
    // 4. AFTER all writable mounts, re-applies `--ro-bind` for `protected_ro_paths` and `--tmpfs`
    //    for `masked_paths` (skipping `cwd` ancestors) so nested `data/database` & `config/` stay sealed.
    // 5. Scrubs sensitive process env vars (`*_API_KEY`, `*_TOKEN`, `*_SECRET`, etc.).
    if let Some(bwrap) = caps.bwrap_path {
        let canon_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let canon_ws =
            std::fs::canonicalize(&policy.workspace_root).unwrap_or_else(|_| policy.workspace_root.clone());
        let mut cmd = Command::new(bwrap);
        cmd.arg("--ro-bind")
            .arg("/")
            .arg("/")
            .arg("--dev")
            .arg("/dev")
            .arg("--proc")
            .arg("/proc")
            .arg("--unshare-pid")
            .arg("--die-with-parent");

        if policy.mode == ShellSandboxMode::ReadOnly || !policy.allow_network {
            cmd.arg("--unshare-net");
        }

        if policy.mode == ShellSandboxMode::WorkspaceWrite {
            // Give commands an ephemeral private `/tmp` when the workspace itself does not live in `/tmp`
            // (production `/root/AN0` gets isolated `/tmp`; TempDir unit tests in `/tmp` stay accessible).
            let ws_in_tmp = canon_ws.starts_with("/tmp") || canon_cwd.starts_with("/tmp");
            if !ws_in_tmp {
                cmd.arg("--tmpfs").arg("/tmp");
            }
            for root in collect_writable_roots(policy, cwd) {
                if root.exists() {
                    cmd.arg("--bind").arg(&root).arg(&root);
                }
            }
        }

        // Apply read-only & tmpfs shields AFTER writable binds so nested sensitive directories
        // inside `workspace_root` (e.g. `data/database`, `config/`) are never exposed or writable.
        for ro in &policy.protected_ro_paths {
            if ro.exists() {
                let canon_ro = std::fs::canonicalize(ro).unwrap_or_else(|_| ro.clone());
                if !canon_cwd.starts_with(&canon_ro) {
                    cmd.arg("--ro-bind").arg(&canon_ro).arg(&canon_ro);
                }
            }
        }
        for mask in &policy.masked_paths {
            if mask.is_dir() {
                let canon_mask = std::fs::canonicalize(mask).unwrap_or_else(|_| mask.clone());
                if !canon_cwd.starts_with(&canon_mask) {
                    cmd.arg("--tmpfs").arg(&canon_mask);
                }
            }
        }

        // Scrub secret-like environment variables inherited from the server process.
        for (k, _) in std::env::vars_os() {
            if let Some(name) = k.to_str()
                && is_sensitive_env_name(name)
            {
                cmd.arg("--unsetenv").arg(name);
            }
        }

        cmd.arg("--chdir")
            .arg(cwd)
            .arg("--")
            .arg(program)
            .args(args)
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
        let mut cmd = Command::new(program);
        cmd.args(args)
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
                    protected_ro_paths: Vec::new(),
                    masked_paths: Vec::new(),
                    allow_network: false,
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
        let nested_db_dir = ws.path().join("data").join("database");
        let nested_cfg_dir = ws.path().join("config");
        std::fs::create_dir_all(&nested_db_dir).unwrap();
        std::fs::create_dir_all(&nested_cfg_dir).unwrap();
        let db_file = nested_db_dir.join("an0.db");
        let cfg_file = nested_cfg_dir.join("models_config.yaml");
        std::fs::write(&db_file, "sqlite-secret").unwrap();
        std::fs::write(&cfg_file, "api_key: sk-top-secret").unwrap();

        // 1. ReadOnly mode MUST block writing even inside workspace & /tmp
        let mut ro = build_sandboxed_bash_command(
            &format!("touch '{}'", inside_probe.display()),
            ws.path(),
            &SandboxPolicy {
                mode: ShellSandboxMode::ReadOnly,
                workspace_root: ws.path().to_path_buf(),
                additional_writable_roots: Vec::new(),
                protected_ro_paths: Vec::new(),
                masked_paths: Vec::new(),
                allow_network: false,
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

        // 2. WorkspaceWrite mode allows writes inside workspace_root while sealing nested data/database & config/
        let runtime_paths = an0_config::RuntimePaths::from_root(ws.path());
        let hardened_policy = SandboxPolicy::for_runtime_paths(
            ShellSandboxMode::WorkspaceWrite,
            &runtime_paths,
            ws.path().to_path_buf(),
            Vec::new(),
            true,
            false,
        );
        let mut ww_in = build_sandboxed_bash_command(
            &format!("echo ok > '{}'", inside_probe.display()),
            ws.path(),
            &hardened_policy,
        )
        .unwrap();
        let in_out = ww_in.command.output().await.unwrap();
        assert!(
            in_out.status.success(),
            "WorkspaceWrite must allow writing inside workspace: stderr={}",
            String::from_utf8_lossy(&in_out.stderr)
        );
        assert!(inside_probe.exists());

        // 2b. Nested `data/database/an0.db` and `config/models_config.yaml` MUST be sealed/invisible
        let mut ww_sealed = build_sandboxed_bash_command(
            &format!(
                "cat '{}' '{}' 2>&1; echo tamper > '{}'",
                db_file.display(),
                cfg_file.display(),
                ws.path().join("data").join("evil.txt").display()
            ),
            ws.path(),
            &hardened_policy,
        )
        .unwrap();
        let sealed_out = ww_sealed.command.output().await.unwrap();
        let sealed_combined = format!(
            "{}{}",
            String::from_utf8_lossy(&sealed_out.stdout),
            String::from_utf8_lossy(&sealed_out.stderr)
        );
        assert!(!sealed_combined.contains("sqlite-secret"));
        assert!(!sealed_combined.contains("sk-top-secret"));
        assert!(!ws.path().join("data").join("evil.txt").exists());
        assert_eq!(std::fs::read_to_string(&db_file).unwrap(), "sqlite-secret");

        // 3. WorkspaceWrite mode MUST block writes outside workspace_root
        let mut ww_out = build_sandboxed_bash_command(
            &format!("touch '{}'", outside_probe.display()),
            ws.path(),
            &hardened_policy,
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
