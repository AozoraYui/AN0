use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "in_progress" | "in-progress" | "active" => Some(Self::InProgress),
            "completed" | "done" => Some(Self::Completed),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Debug, Default)]
struct TodoInner {
    items: Vec<TodoItem>,
    last_updated_step: usize,
}

/// Session-scoped lightweight todo checklist (last-write-wins).
#[derive(Debug, Default, Clone)]
pub struct TodoState {
    inner: Arc<Mutex<TodoInner>>,
}

impl TodoState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn replace(&self, items: Vec<TodoItem>, current_step: usize) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.items = items;
            guard.last_updated_step = current_step;
        }
    }

    pub fn snapshot(&self) -> (Vec<TodoItem>, usize) {
        self.inner
            .lock()
            .map(|g| (g.items.clone(), g.last_updated_step))
            .unwrap_or_default()
    }

    pub fn has_incomplete(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.items.iter().any(|it| it.status != TodoStatus::Completed))
            .unwrap_or(false)
    }

    /// Returns a gentle `<system-reminder>` when there are incomplete todo items and
    /// at least `reminder_steps` steps have elapsed since the last `todo_write`.
    pub fn stale_reminder(&self, current_step: usize, reminder_steps: usize) -> Option<String> {
        let (items, last_step) = self.snapshot();
        if items.is_empty() || reminder_steps == 0 {
            return None;
        }
        let incomplete: Vec<&TodoItem> = items
            .iter()
            .filter(|it| it.status != TodoStatus::Completed)
            .collect();
        if incomplete.is_empty() {
            return None;
        }
        if current_step.saturating_sub(last_step) < reminder_steps {
            return None;
        }
        let lines: Vec<String> = items
            .iter()
            .map(|it| {
                let mark = match it.status {
                    TodoStatus::Completed => "[x]",
                    TodoStatus::InProgress => "[-]",
                    TodoStatus::Pending => "[ ]",
                };
                format!("{mark} {}", it.content)
            })
            .collect();
        Some(format!(
            "<system-reminder>任务清单已连续 {} 步未更新，仍有 {} 项未完成，请核对当前进展并在必要时调用 todo_write 更新状态：\n{}</system-reminder>",
            current_step.saturating_sub(last_step),
            incomplete.len(),
            lines.join("\n")
        ))
    }

    pub fn format_summary(&self) -> String {
        let (items, _) = self.snapshot();
        if items.is_empty() {
            return "清单已清空".into();
        }
        let done = items
            .iter()
            .filter(|it| it.status == TodoStatus::Completed)
            .count();
        let active = items
            .iter()
            .find(|it| it.status == TodoStatus::InProgress)
            .map(|it| format!("；进行中：{}", it.content))
            .unwrap_or_default();
        format!("进度 {done}/{}{active}", items.len())
    }

    /// Serialize non-empty todo items as JSON (stored in `agent_tasks.plan_json` for Goal recovery).
    pub fn to_plan_json(&self) -> Option<String> {
        let (items, _) = self.snapshot();
        if items.is_empty() {
            return None;
        }
        serde_json::to_string(&json!({ "todos": items })).ok()
    }

    /// Restore todo items from a persisted `agent_tasks.plan_json` string.
    /// Returns the number of restored items (0 if absent or invalid).
    pub fn restore_from_plan_json(&self, raw: &str) -> usize {
        let Ok(val) = serde_json::from_str::<Value>(raw) else {
            return 0;
        };
        let Some(arr) = val
            .get("todos")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
        else {
            return 0;
        };
        let mut parsed = Vec::new();
        for item in arr.iter().take(50) {
            if let Ok(todo) = serde_json::from_value::<TodoItem>(item.clone())
                && !todo.content.trim().is_empty()
            {
                parsed.push(todo);
            }
        }
        let count = parsed.len();
        if count > 0 {
            self.replace(parsed, 0);
        }
        count
    }
}

pub struct TodoWriteTool;

#[async_trait]
impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        "todo_write"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::All
    }

    fn description(&self) -> &str {
        "更新当前会话的轻量任务清单（全量替换，支持 pending / in_progress / completed），用于多步任务的进度追踪。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "todo_write",
                "description": "创建或全量更新当前会话的任务清单（pending / in_progress / completed），帮助追踪多步骤任务进度。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "todos": {
                            "type": "array",
                            "description": "完整任务列表（每次调用全量替换）",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "content": { "type": "string", "description": "任务内容" },
                                    "status": {
                                        "type": "string",
                                        "enum": ["pending", "in_progress", "completed"],
                                        "description": "任务状态"
                                    }
                                },
                                "required": ["content", "status"]
                            }
                        }
                    },
                    "required": ["todos"]
                }
            }
        })
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let Some(arr) = args.get("todos").and_then(Value::as_array) else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少 todos 数组参数。",
                "recoverable": true
            })));
        };
        if arr.len() > 50 {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "任务清单最多支持 50 项。",
                "recoverable": true
            })));
        }

        let mut items = Vec::with_capacity(arr.len());
        for (idx, raw) in arr.iter().enumerate() {
            let content = raw
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if content.is_empty() {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "error": format!("第 {} 项缺少非空 content。", idx + 1),
                    "recoverable": true
                })));
            }
            let status_raw = raw.get("status").and_then(Value::as_str).unwrap_or("");
            let Some(status) = TodoStatus::parse(status_raw) else {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "error": format!("第 {} 项的 status 无效：{status_raw}（仅支持 pending/in_progress/completed）。", idx + 1),
                    "recoverable": true
                })));
            };
            items.push(TodoItem {
                content: content.chars().take(240).collect(),
                status,
            });
        }

        let step = ctx
            .todo_step_counter
            .load(std::sync::atomic::Ordering::Relaxed);
        ctx.todo_state.replace(items.clone(), step);

        let completed = items
            .iter()
            .filter(|i| i.status == TodoStatus::Completed)
            .count();
        let in_progress = items
            .iter()
            .filter(|i| i.status == TodoStatus::InProgress)
            .count();
        let pending = items
            .iter()
            .filter(|i| i.status == TodoStatus::Pending)
            .count();

        let summary = ctx.todo_state.format_summary();
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "changed": true,
            "total": items.len(),
            "completed": completed,
            "in_progress": in_progress,
            "pending": pending,
            "todos": items,
            "summary": format!("已更新任务清单（{summary}）"),
            "facts": {
                "total": items.len(),
                "completed": completed,
                "in_progress": in_progress,
                "pending": pending
            }
        })))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【任务清单更新失败】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
        let mut out = format!("\n\n【任务清单】\n{summary}\n");
        if let Some(arr) = v.get("todos").and_then(Value::as_array) {
            for item in arr {
                let status = item.get("status").and_then(Value::as_str).unwrap_or("pending");
                let content = item.get("content").and_then(Value::as_str).unwrap_or("");
                let mark = match status {
                    "completed" => "[x]",
                    "in_progress" => "[-]",
                    _ => "[ ]",
                };
                out.push_str(&format!("- {mark} {content}\n"));
            }
        }
        out.push_str("【任务清单结束】\n");
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn todo_state_emits_stale_reminder_only_when_overdue_and_incomplete() {
        let state = TodoState::new();
        assert!(state.stale_reminder(10, 5).is_none());

        state.replace(
            vec![
                TodoItem {
                    content: "读取源码".into(),
                    status: TodoStatus::Completed,
                },
                TodoItem {
                    content: "修改并校验".into(),
                    status: TodoStatus::InProgress,
                },
            ],
            2,
        );
        assert!(state.stale_reminder(6, 5).is_none());
        let rem = state.stale_reminder(7, 5).expect("should remind");
        assert!(rem.contains("修改并校验"));
        assert!(rem.contains("todo_write"));

        state.replace(
            vec![TodoItem {
                content: "修改并校验".into(),
                status: TodoStatus::Completed,
            }],
            7,
        );
        assert!(state.stale_reminder(20, 5).is_none());
    }
}
