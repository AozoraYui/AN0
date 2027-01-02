use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};
use tracing::{info, warn};

use crate::checkpoint::WorkspaceUndoTool;
use crate::config_manage::ConfigManageTool;
use crate::deliverables::PresentFileTool;
use crate::goal_tools::{GoalCancelTool, GoalCreateTool, GoalListTool, GoalResumeTool};
use crate::jobs::{JobKillTool, JobListTool, JobOutputTool};
use crate::lesson_tools::{LessonListTool, LessonProposeTool, LessonReviewTool};
use crate::lsp::CodeIntelTool;
use crate::media_tools::{DrawImageTool, VisionRelayTool};
use crate::memory_tools::{MemorySearchTool, UserProfileUpdateTool};
use crate::net_tools::{WeatherTool, WebFetchTool, WebSearchTool};
use crate::protocol::{
    Tool, ToolContext, ToolError, ToolExecutionOutput, ToolPermission, normalize_tool_result,
};
use crate::schedule_tools::{
    ScheduleCreateTool, ScheduleDeleteTool, ScheduleEditTool, ScheduleListTool,
};
use crate::shell::{ShellExecTool, ShellSessionTool};
use crate::skills::SkillReadTool;
use crate::system_events::SystemEventsQueryTool;
use crate::system_info::SystemInfoTool;
use crate::todo::TodoWriteTool;
use crate::workspace::{
    ApplyPatchTool, WorkspaceListTool, WorkspacePatchTool, WorkspaceReadTool, WorkspaceSearchTool,
    WorkspaceSurveyTool, WorkspaceVerifyTool, WorkspaceWriteTool,
};
use crate::worktree::{EnterWorktreeTool, ExitWorktreeTool};

pub const MOBILE_ADMIN_READ_ONLY_TOOLS: &[&str] = &[
    "web_fetch",
    "system_info",
    "system_events_query",
    "workspace_list",
    "workspace_search",
    "workspace_read",
    "code_intel",
    "skill_read",
    "job_list",
    "job_output",
    "present_file",
    "subagent_explore",
    "schedule_list",
    "goal_list",
    "lesson_list",
];

/// Delegated whitelist for mobile admin accounts.
pub const MOBILE_ADMIN_DELEGATED_TOOLS: &[&str] = &[
    "web_fetch",
    "system_info",
    "system_events_query",
    "config_manage",
    "workspace_list",
    "workspace_survey",
    "workspace_search",
    "workspace_read",
    "workspace_patch",
    "workspace_write",
    "apply_patch",
    "workspace_undo",
    "workspace_verify",
    "code_intel",
    "shell_exec",
    "shell_session",
    "job_list",
    "job_output",
    "job_kill",
    "present_file",
    "skill_read",
    "todo_write",
    "enter_worktree",
    "exit_worktree",
    "subagent_explore",
    "schedule_create",
    "schedule_list",
    "schedule_edit",
    "schedule_delete",
    "goal_create",
    "goal_list",
    "goal_resume",
    "goal_cancel",
    "lesson_propose",
    "lesson_list",
    "lesson_review",
];

/// Built-in core tools registered by `an0-tools`.
pub const CORE_TOOL_NAMES: &[&str] = &[
    "web_search",
    "web_fetch",
    "weather",
    "system_info",
    "system_events_query",
    "config_manage",
    "workspace_list",
    "workspace_survey",
    "workspace_search",
    "workspace_read",
    "workspace_patch",
    "workspace_write",
    "apply_patch",
    "workspace_undo",
    "workspace_verify",
    "code_intel",
    "shell_exec",
    "shell_session",
    "job_list",
    "job_output",
    "job_kill",
    "present_file",
    "memory_search",
    "user_profile_update",
    "draw_image",
    "vision_relay",
    "skill_read",
    "todo_write",
    "enter_worktree",
    "exit_worktree",
    "subagent_explore",
    "schedule_create",
    "schedule_list",
    "schedule_edit",
    "schedule_delete",
    "goal_create",
    "goal_list",
    "goal_resume",
    "goal_cancel",
    "lesson_propose",
    "lesson_list",
    "lesson_review",
];

/// Complete built-in core tool catalog for skill catalog integrity checks.
/// External channel plugin tools & skills are registered dynamically at runtime via `ChannelPluginGateway`.
pub const ALL_KNOWN_SKILL_TOOLS: &[&str] = CORE_TOOL_NAMES;

pub fn is_delegated_mobile_admin_tool(tool_name: &str, ctx: &ToolContext) -> bool {
    let name = tool_name.trim();
    if name.is_empty() || !ctx.is_mobile() || !ctx.mobile_admin {
        return false;
    }
    (MOBILE_ADMIN_DELEGATED_TOOLS.contains(&name) || name.starts_with("mcp__"))
        && ctx.authorized_master_tool_names.contains(name)
}

/// Redline #1: Enforce server-side per-turn authorization scope both during planning and inside `ToolRegistry::execute`.
pub fn check_tool_authorization_scope(tool_name: &str, ctx: &ToolContext) -> Result<(), String> {
    if !ctx.enforce_tool_scope {
        return Ok(());
    }
    let name = tool_name.trim();
    if ctx.authorized_tool_names.is_empty() {
        return Err(format!(
            "工具 {} 没有本轮服务端授权范围，已阻止执行。",
            if name.is_empty() { "unknown" } else { name }
        ));
    }
    if !ctx.authorized_tool_names.contains(name) {
        return Err(format!(
            "工具 {} 不在本轮用户请求授权范围内，已阻止执行。",
            if name.is_empty() { "unknown" } else { name }
        ));
    }
    Ok(())
}

pub fn validate_args_against_schema(tool: &dyn Tool, args: &Value) -> bool {
    let Some(obj) = args.as_object() else {
        return false;
    };
    let schema = tool.function_schema();
    let params = schema
        .pointer("/function/parameters")
        .unwrap_or(&Value::Null);
    if let Some(required) = params.get("required").and_then(Value::as_array) {
        for req in required {
            let Some(key) = req.as_str() else {
                continue;
            };
            match obj.get(key) {
                None | Some(Value::Null) => return false,
                Some(Value::String(s)) if s.is_empty() => return false,
                _ => {}
            }
        }
    }
    if let Some(props) = params.get("properties").and_then(Value::as_object) {
        for (key, val) in obj {
            let Some(prop) = props.get(key) else {
                continue;
            };
            if val.is_null() {
                continue;
            }
            if let Some(enum_vals) = prop.get("enum").and_then(Value::as_array)
                && !enum_vals.contains(val)
            {
                return false;
            }
            if let Some(ty) = prop.get("type").and_then(Value::as_str) {
                let ok = match ty {
                    "string" => val.is_string(),
                    "number" => val.is_number(),
                    "integer" => val.is_i64() || val.is_u64(),
                    "boolean" => val.is_boolean(),
                    "array" => val.is_array(),
                    "object" => val.is_object(),
                    _ => true,
                };
                if !ok {
                    return false;
                }
            }
        }
    }
    tool.validate_args(args)
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    order: Vec<String>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        if !self.tools.contains_key(&name) {
            self.order.push(name.clone());
        }
        self.tools.insert(name, tool);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.order.clone()
    }

    pub fn has(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn get_tools_for_actor(&self, enabled: &[String], is_master: bool) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for name in enabled {
            if !seen.insert(name.clone()) {
                continue;
            }
            if let Some(tool) = self.tools.get(name)
                && (is_master || tool.permission() != ToolPermission::Master)
            {
                out.push(name.clone());
            }
        }
        out
    }

    pub fn get_function_schemas_for(&self, enabled: &[String]) -> Vec<Value> {
        let enabled_set: HashSet<&str> = enabled.iter().map(String::as_str).collect();
        self.order
            .iter()
            .filter(|n| enabled_set.contains(n.as_str()))
            .filter_map(|n| self.tools.get(n))
            .map(|t| t.function_schema())
            .collect()
    }

    pub fn get_tool_summary_lines(&self, enabled: &[String]) -> Vec<String> {
        enabled
            .iter()
            .filter_map(|name| {
                let tool = self.tools.get(name)?;
                let perm = if tool.permission() == ToolPermission::Master {
                    " (仅主人)"
                } else {
                    ""
                };
                Some(format!("- {}{}: {}", tool.name(), perm, tool.description()))
            })
            .collect()
    }

    pub fn get_tool_detailed_lines(&self, enabled: &[String]) -> Vec<String> {
        enabled
            .iter()
            .filter_map(|name| {
                let tool = self.tools.get(name)?;
                let perm = if tool.permission() == ToolPermission::Master {
                    "仅主人"
                } else {
                    "按当前会话权限"
                };
                let schema = tool.function_schema();
                let params = schema
                    .pointer("/function/parameters/properties")
                    .and_then(Value::as_object);
                let required: HashSet<&str> = schema
                    .pointer("/function/parameters/required")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let mut lines = vec![
                    format!("- {}（{}）", tool.name(), perm),
                    format!("  简述：{}", tool.description()),
                ];
                if let Some(props) = params
                    && !props.is_empty()
                {
                    lines.push("  参数：".into());
                    for (k, prop) in props {
                        let req_label = if required.contains(k.as_str()) {
                            "必填"
                        } else {
                            "可选"
                        };
                        let ty = prop.get("type").and_then(Value::as_str).unwrap_or("any");
                        let desc = prop
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        lines.push(format!("    - {k} ({req_label}, {ty}): {desc}"));
                    }
                }
                Some(lines.join("\n"))
            })
            .collect()
    }

    pub async fn execute(
        &self,
        name: &str,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<ToolExecutionOutput, ToolError> {
        ctx.check_cancelled()?;

        // Layer 3 (Redline #1): Server-side scope enforcement right inside ToolRegistry::execute
        if let Err(err) = check_tool_authorization_scope(name, ctx) {
            warn!(tool = name, "tool blocked by per-turn authorization scope");
            let raw = json!({ "ok": false, "error": err, "securityBlocked": true, "status": "blocked" });
            let protocol = normalize_tool_result(name, &raw, 0, 1);
            return Ok(ToolExecutionOutput {
                success: false,
                data: raw,
                error: Some(err.clone()),
                formatted: format!("工具 {name} 执行失败：{err}"),
                protocol,
            });
        }

        let Some(tool) = self.tools.get(name) else {
            let err = format!("未知工具: {name}");
            let raw = json!({ "ok": false, "error": err });
            let protocol = normalize_tool_result(name, &raw, 0, 1);
            return Ok(ToolExecutionOutput {
                success: false,
                data: raw,
                error: Some(err.clone()),
                formatted: format!("工具 {name} 执行失败：{err}"),
                protocol,
            });
        };

        if !tool.channels().contains(ctx.channel_mask) {
            let err = format!("工具 {name} 在当前渠道不可用");
            let raw = json!({ "ok": false, "error": err, "status": "blocked" });
            let protocol = normalize_tool_result(name, &raw, 0, 1);
            return Ok(ToolExecutionOutput {
                success: false,
                data: raw,
                error: Some(err.clone()),
                formatted: format!("工具 {name} 执行失败：{err}"),
                protocol,
            });
        }

        if !validate_args_against_schema(tool.as_ref(), &args) {
            let err = format!("工具 {name} 的参数未通过 Schema 校验");
            warn!(tool = name, "tool args failed schema validation");
            let raw = json!({ "ok": false, "error": err, "recoverable": true });
            let protocol = normalize_tool_result(name, &raw, 0, 1);
            return Ok(ToolExecutionOutput {
                success: false,
                data: raw,
                error: Some(err.clone()),
                formatted: format!("工具 {name} 执行失败：{err}"),
                protocol,
            });
        }

        // Layer 2: Role & Mobile Admin 11-tool delegated whitelist check
        let delegated_mobile_admin = is_delegated_mobile_admin_tool(name, ctx);
        if tool.permission() == ToolPermission::Master && !ctx.is_master && !delegated_mobile_admin
        {
            let err = "权限不足：此工具仅限机器人主人使用".to_string();
            warn!(tool = name, "non-master attempted to call master-only tool");
            let raw = json!({ "ok": false, "error": err, "status": "blocked" });
            let protocol = normalize_tool_result(name, &raw, 0, 1);
            return Ok(ToolExecutionOutput {
                success: false,
                data: raw,
                error: Some(err.clone()),
                formatted: format!("工具 {name} 执行失败：{err}"),
                protocol,
            });
        }

        let started = Instant::now();
        info!(tool = name, request_id = %ctx.request_id, "executing tool");
        match tool.execute(args, ctx).await {
            Ok(raw_result) => {
                ctx.check_cancelled()?;
                let elapsed = started.elapsed().as_millis() as u64;
                let formatted = tool.format_result(&raw_result);
                let val = raw_result.into_value();
                let protocol = normalize_tool_result(name, &val, elapsed, 1);
                info!(
                    tool = name,
                    ok = protocol.ok,
                    elapsed_ms = elapsed,
                    status = protocol.status.as_str(),
                    "tool execution completed"
                );
                Ok(ToolExecutionOutput {
                    success: true,
                    data: val,
                    error: if protocol.ok {
                        None
                    } else {
                        Some(protocol.error.clone())
                    },
                    formatted,
                    protocol,
                })
            }
            Err(ToolError::Cancelled) => Err(ToolError::Cancelled),
            Err(ToolError::Failed(err)) => {
                let elapsed = started.elapsed().as_millis() as u64;
                warn!(tool = name, elapsed_ms = elapsed, error = %err, "tool execution error");
                let raw = json!({ "ok": false, "error": err });
                let protocol = normalize_tool_result(name, &raw, elapsed, 1);
                Ok(ToolExecutionOutput {
                    success: false,
                    data: raw,
                    error: Some(err.clone()),
                    formatted: format!("工具 {name} 执行失败：{err}"),
                    protocol,
                })
            }
        }
    }
}

pub fn build_core_tool_registry() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(WebSearchTool));
    reg.register(Arc::new(WebFetchTool));
    reg.register(Arc::new(WeatherTool));
    reg.register(Arc::new(SystemInfoTool));
    reg.register(Arc::new(SystemEventsQueryTool));
    reg.register(Arc::new(ConfigManageTool));
    reg.register(Arc::new(WorkspaceListTool));
    reg.register(Arc::new(WorkspaceSurveyTool));
    reg.register(Arc::new(WorkspaceSearchTool));
    reg.register(Arc::new(WorkspaceReadTool));
    reg.register(Arc::new(WorkspacePatchTool));
    reg.register(Arc::new(WorkspaceWriteTool));
    reg.register(Arc::new(ApplyPatchTool));
    reg.register(Arc::new(WorkspaceUndoTool));
    reg.register(Arc::new(WorkspaceVerifyTool));
    reg.register(Arc::new(CodeIntelTool));
    reg.register(Arc::new(ShellExecTool));
    reg.register(Arc::new(ShellSessionTool));
    reg.register(Arc::new(JobListTool));
    reg.register(Arc::new(JobOutputTool));
    reg.register(Arc::new(JobKillTool));
    reg.register(Arc::new(PresentFileTool));
    reg.register(Arc::new(MemorySearchTool));
    reg.register(Arc::new(UserProfileUpdateTool));
    reg.register(Arc::new(DrawImageTool));
    reg.register(Arc::new(VisionRelayTool));
    reg.register(Arc::new(SkillReadTool));
    reg.register(Arc::new(TodoWriteTool));
    reg.register(Arc::new(EnterWorktreeTool));
    reg.register(Arc::new(ExitWorktreeTool));
    reg.register(Arc::new(ScheduleCreateTool));
    reg.register(Arc::new(ScheduleListTool));
    reg.register(Arc::new(ScheduleEditTool));
    reg.register(Arc::new(ScheduleDeleteTool));
    reg.register(Arc::new(GoalCreateTool));
    reg.register(Arc::new(GoalListTool));
    reg.register(Arc::new(GoalResumeTool));
    reg.register(Arc::new(GoalCancelTool));
    reg.register(Arc::new(LessonProposeTool));
    reg.register(Arc::new(LessonListTool));
    reg.register(Arc::new(LessonReviewTool));
    reg
}
