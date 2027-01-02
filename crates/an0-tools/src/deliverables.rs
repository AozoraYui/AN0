use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::file_access::{PathCheckOptions, check_path_allowed, resolve_path_input};
use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};

/// Record of a workspace file modification performed during a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFileChange {
    pub path: String,
    /// `"added"` | `"modified"` | `"deleted"` | `"renamed"`
    pub kind: String,
    pub added_lines: usize,
    pub deleted_lines: usize,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_preview: Option<String>,
}

/// Deliverable file explicitly declared by the model via `present_file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentedDeliverable {
    pub path: String,
    pub title: String,
    pub description: String,
    pub size_bytes: u64,
}

/// Session/turn-scoped tracker accumulating workspace file modifications and declared deliverables.
#[derive(Debug, Default, Clone)]
pub struct DeliverablesTracker {
    changes: Arc<Mutex<BTreeMap<String, WorkspaceFileChange>>>,
    presented: Arc<Mutex<Vec<PresentedDeliverable>>>,
}

impl DeliverablesTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_change(
        &self,
        path: impl Into<String>,
        kind: impl Into<String>,
        added_lines: usize,
        deleted_lines: usize,
        tool: impl Into<String>,
    ) {
        self.record_change_with_diff(path, kind, added_lines, deleted_lines, tool, None);
    }

    pub fn record_change_with_diff(
        &self,
        path: impl Into<String>,
        kind: impl Into<String>,
        added_lines: usize,
        deleted_lines: usize,
        tool: impl Into<String>,
        diff_preview: Option<String>,
    ) {
        let path_str = path.into();
        let kind_str = kind.into();
        let tool_str = tool.into();
        let clean_diff = diff_preview.filter(|d| !d.trim().is_empty());
        let mut map = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(path_str.clone())
            .and_modify(|existing| {
                existing.added_lines += added_lines;
                existing.deleted_lines += deleted_lines;
                if kind_str == "deleted" {
                    existing.kind = "deleted".into();
                } else if existing.kind != "added" {
                    existing.kind = kind_str.clone();
                }
                existing.tool = tool_str.clone();
                if let Some(ref d) = clean_diff {
                    existing.diff_preview = Some(d.clone());
                }
            })
            .or_insert(WorkspaceFileChange {
                path: path_str,
                kind: kind_str,
                added_lines,
                deleted_lines,
                tool: tool_str,
                diff_preview: clean_diff,
            });
    }

    pub fn record_presented(&self, item: PresentedDeliverable) {
        let mut list = self.presented.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = list.iter_mut().find(|d| d.path == item.path) {
            *existing = item;
        } else {
            list.push(item);
        }
    }

    pub fn changes(&self) -> Vec<WorkspaceFileChange> {
        self.changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    pub fn presented(&self) -> Vec<PresentedDeliverable> {
        self.presented
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_empty(&self) -> bool {
        self.changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            && self
                .presented
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    }

    /// Format a concise end-of-turn summary suitable for `ProcessStep(Summary)` and observability.
    pub fn format_summary(&self) -> Option<String> {
        let changes = self.changes();
        let presented = self.presented();
        if changes.is_empty() && presented.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if !changes.is_empty() {
            let total_add: usize = changes.iter().map(|c| c.added_lines).sum();
            let total_del: usize = changes.iter().map(|c| c.deleted_lines).sum();
            let files: Vec<String> = changes
                .iter()
                .map(|c| {
                    format!(
                        "{} ({} +{} -{})",
                        c.path, c.kind, c.added_lines, c.deleted_lines
                    )
                })
                .collect();
            parts.push(format!(
                "改动 {} 个文件（+{} / -{}）：{}",
                changes.len(),
                total_add,
                total_del,
                files.join("；")
            ));
        }
        if !presented.is_empty() {
            let items: Vec<String> = presented
                .iter()
                .map(|d| format!("{}（{}，{} B）", d.path, d.title, d.size_bytes))
                .collect();
            parts.push(format!("交付文件 {} 个：{}", presented.len(), items.join("；")));
        }
        Some(parts.join(" | "))
    }
}

/// Compute simple line-level `(+added, -deleted)` counts between `before` and `after` strings.
pub fn compute_line_delta(before: &str, after: &str) -> (usize, usize) {
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let deleted = old_lines.len().saturating_sub(prefix + suffix);
    let added = new_lines.len().saturating_sub(prefix + suffix);
    (added, deleted)
}

/// Optional tool allowing the model to explicitly declare a deliverable file created in the workspace
/// so `AN0-APP` users can locate & download it directly.
pub struct PresentFileTool;

#[async_trait]
impl Tool for PresentFileTool {
    fn name(&self) -> &str {
        "present_file"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &str {
        "声明工作区内生成的交付物文件（报告、脚本、图表或导出数据），便于管理员在移动端工作区文件页一键定位下载。"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "present_file",
                "description": "声明一个已存在于受限工作区内的交付文件路径与说明，方便管理员直接定位下载。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "交付文件在工作区内的路径" },
                        "title": { "type": "string", "description": "可选，简短标题" },
                        "description": { "type": "string", "description": "可选，交付物用途或内容说明" }
                    },
                    "required": ["path"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if raw_path.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少参数 path。",
                "recoverable": true
            })));
        }

        let ro_roots = ctx.effective_read_only_roots();
        let resolved_path = resolve_path_input(raw_path, ctx);
        let check = check_path_allowed(
            &resolved_path,
            &ctx.paths,
            &PathCheckOptions {
                enforce_workspace_roots: true,
                block_sensitive: true,
                allowed_roots: ctx.effective_allowed_workspace_roots(),
                allowed_read_only_roots: ro_roots,
            },
        );
        if !check.allowed {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "path": raw_path,
                "error": check.reason.unwrap_or_else(|| "路径不在允许的工作区范围内".into()),
                "recoverable": true
            })));
        }
        let target = check.real_path;
        let meta = match std::fs::metadata(&target) {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "path": target.to_string_lossy(),
                    "error": "目标路径不是普通文件。",
                    "recoverable": true
                })));
            }
            Err(e) => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "path": target.to_string_lossy(),
                    "error": format!("交付文件不存在或不可读: {e}"),
                    "recoverable": true
                })));
            }
        };

        let title = args
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                target
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("deliverable")
                    .to_string()
            });
        let description = args
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        let item = PresentedDeliverable {
            path: target.to_string_lossy().to_string(),
            title: title.clone(),
            description: description.clone(),
            size_bytes: meta.len(),
        };
        ctx.deliverables.record_presented(item.clone());

        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "summary": format!("已声明交付物：{}（{} 字节）", item.path, item.size_bytes),
            "deliverable": item,
            "artifacts": [item]
        })))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn line_delta_and_deliverables_tracker_accumulate_cleanly() {
        assert_eq!(compute_line_delta("a\nb\nc\n", "a\nx\ny\nc\n"), (2, 1));
        assert_eq!(compute_line_delta("", "one\ntwo\n"), (2, 0));
        assert_eq!(compute_line_delta("one\ntwo\n", ""), (0, 2));

        let tracker = DeliverablesTracker::new();
        assert!(tracker.is_empty());
        tracker.record_change("/ws/src/main.rs", "modified", 5, 2, "workspace_patch");
        tracker.record_change("/ws/src/main.rs", "modified", 3, 1, "apply_patch");
        tracker.record_change("/ws/report.md", "added", 20, 0, "workspace_write");
        tracker.record_presented(PresentedDeliverable {
            path: "/ws/report.md".into(),
            title: "诊断报告".into(),
            description: "服务根因分析".into(),
            size_bytes: 512,
        });

        let changes = tracker.changes();
        assert_eq!(changes.len(), 2);
        let main_c = changes.iter().find(|c| c.path == "/ws/src/main.rs").unwrap();
        assert_eq!((main_c.added_lines, main_c.deleted_lines), (8, 3));

        let summary = tracker.format_summary().unwrap();
        assert!(summary.contains("改动 2 个文件（+28 / -3）"));
        assert!(summary.contains("交付文件 1 个"));
        assert!(summary.contains("诊断报告"));
    }
}
