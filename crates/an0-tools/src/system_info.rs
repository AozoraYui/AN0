use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use sysinfo::{Components, Disks, System};
use tokio::process::Command;

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = bytes as f64;
    let mut unit = 0usize;
    while val >= 1024.0 && unit + 1 < UNITS.len() {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.2} {}", UNITS[unit])
    }
}

fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}天 {hours}小时 {mins}分钟")
    } else if hours > 0 {
        format!("{hours}小时 {mins}分钟")
    } else {
        format!("{mins}分钟")
    }
}

async fn try_fastfetch() -> Option<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(2),
        Command::new("fastfetch")
            .arg("--pipe")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

#[derive(Debug, Clone, Default)]
pub struct HostResourceSnapshot {
    pub memory_used_percent: Option<f64>,
    pub swap_used_percent: Option<f64>,
    pub root_disk_used_percent: Option<f64>,
    pub root_disk_available_bytes: u64,
}

/// Lightweight numeric snapshot for periodic host watermark monitoring (no process/temp enumeration).
pub fn collect_host_resource_snapshot() -> HostResourceSnapshot {
    let mut snap = HostResourceSnapshot::default();
    if let Ok(mut sys) = System::new() {
        sys.refresh_memory();
        let total_mem = sys.total_memory();
        if total_mem > 0 {
            snap.memory_used_percent = Some((sys.used_memory() as f64 / total_mem as f64) * 100.0);
        }
        let total_swap = sys.total_swap();
        if total_swap > 0 {
            snap.swap_used_percent = Some((sys.used_swap() as f64 / total_swap as f64) * 100.0);
        }
    }
    if let Ok(disks) = Disks::new_with_refreshed_list() {
        for d in &disks {
            if d.mount_point() == std::path::Path::new("/") && d.total_space() > 0 {
                let total = d.total_space();
                let avail = d.available_space();
                let used = total.saturating_sub(avail);
                snap.root_disk_used_percent = Some((used as f64 / total as f64) * 100.0);
                snap.root_disk_available_bytes = avail;
                break;
            }
        }
    }
    snap
}

/// Returns available disk space (bytes) on the filesystem mounted at or above `path`.
pub fn available_disk_bytes_for_path(path: &std::path::Path) -> Option<u64> {
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            break;
        }
    }
    let canon = std::fs::canonicalize(&probe).unwrap_or(probe);
    let disks = Disks::new_with_refreshed_list().ok()?;
    let mut best_match: Option<(usize, u64)> = None;
    for d in &disks {
        let mp = d.mount_point();
        if canon.starts_with(mp) {
            let len = mp.as_os_str().len();
            if best_match.is_none_or(|(best_len, _)| len > best_len) {
                best_match = Some((len, d.available_space()));
            }
        }
    }
    best_match.map(|(_, avail)| avail)
}

pub fn collect_native_system_info() -> Value {
    let sys = System::new_all().ok();
    let hostname = System::host_name().unwrap_or_else(|_| "unknown".into());
    let os_version = System::long_os_version()
        .or_else(|_| System::os_version())
        .unwrap_or_else(|_| "unknown".into());
    let kernel = System::kernel_version().unwrap_or_else(|_| "unknown".into());
    let uptime_secs = System::uptime().unwrap_or(0);
    let load = System::load_average().ok();

    let (cpu_brand, cpu_cores, cpu_freq_mhz, total_mem, used_mem, total_swap, used_swap, proc_count) =
        if let Some(ref s) = sys {
            let cpus = s.cpus();
            let brand = cpus
                .first()
                .map(|c| c.brand().trim().to_string())
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| "unknown".into());
            let freq = cpus.first().map(|c| c.frequency()).unwrap_or(0);
            (
                brand,
                cpus.len(),
                freq,
                s.total_memory(),
                s.used_memory(),
                s.total_swap(),
                s.used_swap(),
                s.processes().len(),
            )
        } else {
            ("unknown".into(), 0, 0, 0, 0, 0, 0, 0)
        };

    let mut disk_lines: Vec<String> = Vec::new();
    if let Ok(disks) = Disks::new_with_refreshed_list() {
        for d in &disks {
            let fs_kind = d.file_system().to_string_lossy().to_ascii_lowercase();
            if matches!(
                fs_kind.as_str(),
                "tmpfs" | "devtmpfs" | "squashfs" | "overlay" | "proc" | "sysfs"
            ) || d.total_space() == 0
            {
                continue;
            }
            let total = d.total_space();
            let avail = d.available_space();
            let used = total.saturating_sub(avail);
            let pct = (used as f64 / total as f64) * 100.0;
            disk_lines.push(format!(
                "{} ({}) : {} / {} ({:.1}%)",
                d.mount_point().display(),
                fs_kind,
                format_bytes(used),
                format_bytes(total),
                pct
            ));
        }
    }

    let mut temp_lines: Vec<String> = Vec::new();
    if let Ok(comps) = Components::new_with_refreshed_list() {
        for c in comps.iter().take(12) {
            if let Some(t) = c.temperature() {
                temp_lines.push(format!("{}: {:.1}°C", c.label(), t));
            }
        }
    }

    let load_str = load
        .map(|l| format!("{:.2} / {:.2} / {:.2}", l.one, l.five, l.fifteen))
        .unwrap_or_else(|| "N/A".into());

    json!({
        "hostname": hostname,
        "osVersion": os_version,
        "kernel": kernel,
        "uptime": format_uptime(uptime_secs),
        "loadAverage": load_str,
        "cpuModel": cpu_brand,
        "cpuCores": cpu_cores,
        "cpuFreqMhz": cpu_freq_mhz,
        "memory": format!("{} / {} (Swap: {} / {})", format_bytes(used_mem), format_bytes(total_mem), format_bytes(used_swap), format_bytes(total_swap)),
        "disks": disk_lines,
        "temperatures": temp_lines,
        "processCount": proc_count
    })
}

pub struct SystemInfoTool;

#[async_trait]
impl Tool for SystemInfoTool {
    fn name(&self) -> &'static str {
        "system_info"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "查询服务器实时系统状态（CPU、内存、温度、磁盘、负载、进程数），默认使用纯 Rust sysinfo 采集，零强制外部子进程。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "system_info",
                "description": "查询服务器实时系统状态（CPU、内存、温度、磁盘、负载等）",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }
        })
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let (native, fastfetch) = tokio::join!(
            tokio::task::spawn_blocking(collect_native_system_info),
            try_fastfetch()
        );
        let info = native.map_err(|e| ToolError::Failed(format!("采集系统信息失败: {e}")))?;

        let mut text = String::from("\n\n【以下是从服务器获取到的实时系统状态信息：】\n");
        if let Some(ff) = fastfetch {
            text.push_str(&format!("\n```\n{ff}\n```\n"));
            if let Some(temps) = info.get("temperatures").and_then(Value::as_array)
                && !temps.is_empty()
            {
                text.push_str("\n温度:\n");
                for t in temps {
                    if let Some(s) = t.as_str() {
                        text.push_str(&format!("  {s}\n"));
                    }
                }
            }
            if let Some(pc) = info.get("processCount").and_then(Value::as_u64) {
                text.push_str(&format!("\n进程数: {pc}\n"));
            }
        } else {
            text.push_str(&format!(
                "\n主机名: {}\n系统版本: {} (Kernel {})\n运行时间: {}\n负载 (1/5/15m): {}\n\nCPU: {} ({} 核心, {} MHz)\n内存: {}\n进程数: {}\n",
                info["hostname"].as_str().unwrap_or("N/A"),
                info["osVersion"].as_str().unwrap_or("N/A"),
                info["kernel"].as_str().unwrap_or("N/A"),
                info["uptime"].as_str().unwrap_or("N/A"),
                info["loadAverage"].as_str().unwrap_or("N/A"),
                info["cpuModel"].as_str().unwrap_or("N/A"),
                info["cpuCores"].as_u64().unwrap_or(0),
                info["cpuFreqMhz"].as_u64().unwrap_or(0),
                info["memory"].as_str().unwrap_or("N/A"),
                info["processCount"].as_u64().unwrap_or(0),
            ));
            if let Some(temps) = info.get("temperatures").and_then(Value::as_array) {
                text.push_str("\n温度:\n");
                if temps.is_empty() {
                    text.push_str("  (传感器不可用)\n");
                } else {
                    for t in temps {
                        if let Some(s) = t.as_str() {
                            text.push_str(&format!("  {s}\n"));
                        }
                    }
                }
            }
            if let Some(disks) = info.get("disks").and_then(Value::as_array)
                && !disks.is_empty()
            {
                text.push_str("\n磁盘:\n");
                for d in disks {
                    if let Some(s) = d.as_str() {
                        text.push_str(&format!("  {s}\n"));
                    }
                }
            }
        }
        text.push_str("【系统信息结束】\n");
        Ok(ToolRawResult::Text(text))
    }
}
