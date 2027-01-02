use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use an0_config::RuntimePaths;
use an0_protocol::PluginSkillDocument;
use an0_storage::{EventCategory, EventSeverity, NewSystemEvent, SystemEventBus};
use an0_tools::parse_skill_markdown;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const MIN_RESTART_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RESTART_BACKOFF: Duration = Duration::from_secs(30);
const HEALTHY_RUN_RESET: Duration = Duration::from_secs(60);

fn default_config_file() -> String {
    "config.yaml".to_string()
}

fn default_config_template() -> String {
    "config.template.yaml".to_string()
}

fn default_skills_dir() -> String {
    "skills".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEntrySpec {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Standard manifest placed at `<AN0_ROOT>/plugins/<plugin-name>/plugin.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub entry: PluginEntrySpec,
    #[serde(default = "default_config_file")]
    pub config_file: String,
    #[serde(default = "default_config_template")]
    pub config_template: String,
    #[serde(default = "default_skills_dir")]
    pub skills_dir: String,
}

#[derive(Debug, Default, Deserialize)]
struct PluginConfigSwitch {
    #[serde(default)]
    enabled: bool,
}

#[derive(Debug, Clone)]
pub struct DiscoveredPlugin {
    pub manifest: PluginManifest,
    pub dir: PathBuf,
    pub config_path: PathBuf,
    pub skills_path: PathBuf,
    pub enabled: bool,
    pub resolved_command: Option<PathBuf>,
}

/// Loads all `SKILL.md` files from a plugin's `skills/` directory as `PluginSkillDocument`s
/// so external plugins can publish their skills dynamically during `channel.register`.
pub fn load_plugin_skills(skills_dir: &Path) -> Vec<PluginSkillDocument> {
    let Ok(read_dir) = fs::read_dir(skills_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = read_dir
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let ft = entry.file_type().ok()?;
            if !ft.is_dir() {
                return None;
            }
            Some((name, entry.path()))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (_name, dir) in dirs {
        let path = dir.join("SKILL.md");
        if let Ok(content) = fs::read_to_string(&path)
            && let Some(def) = parse_skill_markdown(&content, path)
        {
            out.push(PluginSkillDocument {
                name: def.name,
                description: def.description,
                triggers: def.triggers,
                tools: def.tools,
                priority: def.priority,
                audience: def.audience,
                body: def.body,
            });
        }
    }
    out
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_plugin_command(root_dir: &Path, plugin_dir: &Path, raw_cmd: &str) -> Option<PathBuf> {
    let cmd = raw_cmd.trim();
    if cmd.is_empty() {
        return None;
    }
    let cmd_path = Path::new(cmd);
    if cmd_path.is_absolute() {
        return is_executable_file(cmd_path).then(|| cmd_path.to_path_buf());
    }
    if cmd.contains('/') || cmd.contains('\\') {
        let rel = plugin_dir.join(cmd_path);
        if is_executable_file(&rel) {
            return Some(rel);
        }
    }

    let mut candidates = vec![
        plugin_dir.join("bin").join(cmd),
        plugin_dir.join(cmd),
        root_dir.join("bin").join(cmd),
        root_dir.join("target").join("release").join(cmd),
        root_dir.join("target").join("debug").join(cmd),
    ];
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push(exe_dir.join(cmd));
    }
    candidates.push(PathBuf::from("/opt/an0/bin").join(cmd));
    candidates.push(PathBuf::from("/usr/local/bin").join(cmd));

    for cand in candidates {
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }

    // Fall back to PATH lookup (for script runtimes like `node` / `python3` / system binaries).
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(cmd);
            if is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

/// Discovers all channel plugins under `<AN0_ROOT>/plugins/*/plugin.yaml`.
/// Automatically bootstraps a missing `config.yaml` from `config.template.yaml` (default `enabled: false`).
pub fn discover_plugins(root_dir: &Path, plugins_dir: &Path) -> Vec<DiscoveredPlugin> {
    let Ok(read_dir) = fs::read_dir(plugins_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = read_dir
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let ft = e.file_type().ok()?;
            if !ft.is_dir() {
                return None;
            }
            Some((name, e.path()))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (_name, dir) in dirs {
        let manifest_path = dir.join("plugin.yaml");
        if !manifest_path.is_file() {
            continue;
        }
        let raw_manifest = match fs::read_to_string(&manifest_path) {
            Ok(s) => s,
            Err(err) => {
                warn!(path = %manifest_path.display(), error = %err, "failed to read plugin.yaml");
                continue;
            }
        };
        let manifest: PluginManifest = match serde_yaml_ng::from_str(&raw_manifest) {
            Ok(m) => m,
            Err(err) => {
                warn!(path = %manifest_path.display(), error = %err, "failed to parse plugin.yaml");
                continue;
            }
        };
        if manifest.id.trim().is_empty() {
            continue;
        }
        let config_path = dir.join(&manifest.config_file);
        if !config_path.exists() {
            let tpl = dir.join(&manifest.config_template);
            if tpl.is_file() {
                let _ = fs::copy(&tpl, &config_path);
            }
        }
        let enabled = match fs::read_to_string(&config_path) {
            Ok(raw_cfg) => match serde_yaml_ng::from_str::<PluginConfigSwitch>(&raw_cfg) {
                Ok(sw) => sw.enabled,
                Err(err) => {
                    warn!(
                        plugin_id = %manifest.id,
                        path = %config_path.display(),
                        error = %err,
                        "failed to parse plugin config.yaml; treating plugin as disabled"
                    );
                    false
                }
            },
            Err(_) => false,
        };
        let skills_path = dir.join(&manifest.skills_dir);
        let resolved_command = resolve_plugin_command(root_dir, &dir, &manifest.entry.command);
        out.push(DiscoveredPlugin {
            manifest,
            dir,
            config_path,
            skills_path,
            enabled,
            resolved_command,
        });
    }
    out
}

pub struct PluginSupervisorOptions {
    pub paths: RuntimePaths,
    pub gateway_ws_url: Option<String>,
    pub gateway_uds: Option<PathBuf>,
    pub auth_token: String,
    pub event_bus: Option<Arc<SystemEventBus>>,
}

/// Manages the lifecycle of all `enabled: true` external channel plugins discovered under `<AN0_ROOT>/plugins/`.
pub struct PluginSupervisor {
    shutdown: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
    launched_ids: Vec<String>,
}

impl PluginSupervisor {
    pub fn start(
        plugins: Vec<DiscoveredPlugin>,
        opts: PluginSupervisorOptions,
        parent_cancel: CancellationToken,
    ) -> Self {
        let shutdown = parent_cancel.child_token();
        let mut tasks = Vec::new();
        let mut launched_ids = Vec::new();

        for plugin in plugins.into_iter().filter(|p| p.enabled) {
            let id = plugin.manifest.id.clone();
            let Some(cmd_path) = plugin.resolved_command.clone() else {
                warn!(
                    plugin_id = %id,
                    command = %plugin.manifest.entry.command,
                    "enabled plugin executable not found; skipping launch (build plugin binary first)"
                );
                if let Some(ref bus) = opts.event_bus {
                    bus.emit(
                        NewSystemEvent::new(
                            EventCategory::Channel,
                            EventSeverity::Warn,
                            "plugin-supervisor",
                            format!(
                                "已启用插件 `{id}` 缺少可执行文件 `{}`，请先编译或安装该插件",
                                plugin.manifest.entry.command
                            ),
                        )
                        .with_dedup_key(format!("plugin:missing_bin:{id}"))
                        .with_payload(json!({
                            "plugin_id": id,
                            "command": plugin.manifest.entry.command,
                            "dir": plugin.dir.to_string_lossy(),
                        })),
                    );
                }
                continue;
            };

            launched_ids.push(id.clone());
            let stop = shutdown.clone();
            let paths = opts.paths.clone();
            let ws_url = opts.gateway_ws_url.clone();
            let uds = opts.gateway_uds.clone();
            let token = opts.auth_token.clone();
            let bus = opts.event_bus.clone();

            tasks.push(tokio::spawn(async move {
                run_plugin_supervision_loop(plugin, cmd_path, paths, ws_url, uds, token, bus, stop)
                    .await;
            }));
        }

        Self {
            shutdown,
            tasks,
            launched_ids,
        }
    }

    pub fn launched_ids(&self) -> &[String] {
        &self.launched_ids
    }

    pub async fn shutdown(self) {
        self.shutdown.cancel();
        for task in self.tasks {
            let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_plugin_supervision_loop(
    plugin: DiscoveredPlugin,
    cmd_path: PathBuf,
    paths: RuntimePaths,
    gateway_ws_url: Option<String>,
    gateway_uds: Option<PathBuf>,
    auth_token: String,
    event_bus: Option<Arc<SystemEventBus>>,
    cancel: CancellationToken,
) {
    let id = plugin.manifest.id.clone();
    let mut backoff = MIN_RESTART_BACKOFF;

    loop {
        if cancel.is_cancelled() {
            break;
        }

        let mut cmd = Command::new(&cmd_path);
        cmd.args(&plugin.manifest.entry.args)
            .current_dir(&plugin.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("AN0_ROOT", &paths.root_dir)
            .env("AN0_DATA_DIR", &paths.data_dir)
            .env("AN0_CONFIG_DIR", &paths.config_dir)
            .env("AN0_PLUGIN_ID", &id)
            .env("AN0_PLUGIN_DIR", &plugin.dir)
            .env("AN0_PLUGIN_CONFIG", &plugin.config_path);

        if let Some(ref ws) = gateway_ws_url {
            cmd.env("AN0_GATEWAY_WS_URL", ws);
        }
        if let Some(ref sock) = gateway_uds {
            cmd.env("AN0_GATEWAY_UNIX_SOCKET", sock);
        }
        if !auth_token.is_empty() {
            cmd.env("AN0_CHANNEL_PLUGIN_TOKEN", &auth_token);
        }
        for (k, v) in &plugin.manifest.entry.env {
            cmd.env(k, v);
        }

        let started_at = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(c) => {
                info!(plugin_id = %id, executable = %cmd_path.display(), "launched external channel plugin");
                c
            }
            Err(err) => {
                warn!(plugin_id = %id, error = %err, "failed to spawn channel plugin");
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(MAX_RESTART_BACKOFF);
                continue;
            }
        };

        let stdout_task = child.stdout.take().map(|out| {
            let pid = id.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        info!(plugin_id = %pid, "[plugin:{pid}] {line}");
                    }
                }
            })
        });
        let stderr_task = child.stderr.take().map(|err_io| {
            let pid = id.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err_io).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        warn!(plugin_id = %pid, "[plugin:{pid}] {line}");
                    }
                }
            })
        });

        let exited_cleanly = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                true
            }
            status = child.wait() => {
                match status {
                    Ok(st) => {
                        warn!(plugin_id = %id, exit = %st, "channel plugin exited unexpectedly");
                    }
                    Err(err) => {
                        warn!(plugin_id = %id, error = %err, "error awaiting channel plugin");
                    }
                }
                false
            }
        };

        if let Some(t) = stdout_task {
            let _ = t.await;
        }
        if let Some(t) = stderr_task {
            let _ = t.await;
        }

        if exited_cleanly || cancel.is_cancelled() {
            break;
        }

        if started_at.elapsed() >= HEALTHY_RUN_RESET {
            backoff = MIN_RESTART_BACKOFF;
        }
        if let Some(ref bus) = event_bus {
            bus.emit(
                NewSystemEvent::new(
                    EventCategory::Channel,
                    EventSeverity::Warn,
                    "plugin-supervisor",
                    format!("渠道插件 `{id}` 异常退出，将在 {}s 后自动重启", backoff.as_secs()),
                )
                .with_dedup_key(format!("plugin:restarting:{id}")),
            );
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_RESTART_BACKOFF);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn discovers_plugins_and_respects_enabled_switch() {
        let tmp = TempDir::new().unwrap();
        let plugins_dir = tmp.path().join("plugins");
        let p1 = plugins_dir.join("demo-off");
        let p2 = plugins_dir.join("demo-on");
        fs::create_dir_all(&p1).unwrap();
        fs::create_dir_all(&p2).unwrap();

        fs::write(
            p1.join("plugin.yaml"),
            "id: demo-off\nname: Demo Off\nentry:\n  command: /bin/true\n",
        )
        .unwrap();
        fs::write(p1.join("config.template.yaml"), "enabled: false\n").unwrap();

        fs::write(
            p2.join("plugin.yaml"),
            "id: demo-on\nname: Demo On\nentry:\n  command: /bin/true\n",
        )
        .unwrap();
        fs::write(p2.join("config.yaml"), "enabled: true\n").unwrap();

        let found = discover_plugins(tmp.path(), &plugins_dir);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].manifest.id, "demo-off");
        assert!(!found[0].enabled);
        assert!(found[0].config_path.exists()); // bootstrapped from template
        assert_eq!(found[1].manifest.id, "demo-on");
        assert!(found[1].enabled);
    }
}
