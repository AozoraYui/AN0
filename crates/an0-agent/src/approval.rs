use std::collections::HashSet;

use an0_config::RuntimePaths;
use an0_net::classify_web_fetch_target;
use an0_tools::{ToolRisk, classify_tool_call_risk, resolve_shell_working_directory};
use async_trait::async_trait;
use serde_json::Value;

use crate::intent::{is_explicit_web_fetch_origin, is_explicit_web_fetch_url};

pub const MOBILE_APPROVAL_TIMEOUT_MS: u64 = 180_000;

const ASK_APPROVAL_TOOLS: &[&str] = &[
    "shell_exec",
    "shell_session",
    "job_kill",
    "workspace_patch",
    "workspace_write",
    "apply_patch",
    "workspace_undo",
    "enter_worktree",
    "exit_worktree",
    "schedule_create",
    "schedule_edit",
    "schedule_delete",
    "goal_cancel",
    "lesson_review",
    "web_search",
    "web_fetch",
    "weather",
    "draw_image",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    Ask,
    Auto,
    FullAccess,
    UserRestricted,
}

impl ApprovalMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" => Self::Ask,
            "full_access" => Self::FullAccess,
            "user_restricted" => Self::UserRestricted,
            _ => Self::Auto,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::FullAccess => "full_access",
            Self::UserRestricted => "user_restricted",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalEvaluation {
    pub needs_approval: bool,
    pub risk: ToolRisk,
    pub reason: String,
    pub approved_private_origin: Option<String>,
    pub title: String,
    pub preview: String,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ApprovalDecision {
    pub approved: bool,
    pub decision: String,
    pub approval_id: Option<String>,
    pub wait_ms: Option<u64>,
    pub error: Option<String>,
}

#[async_trait]
pub trait ApprovalRequester: Send + Sync {
    async fn request_approval(
        &self,
        tool_name: &str,
        args: &Value,
        eval: &ApprovalEvaluation,
        round: usize,
        call_index: usize,
    ) -> ApprovalDecision;
}

pub fn build_approval_preview(
    tool_name: &str,
    args: &Value,
    user_message: &str,
    paths: &RuntimePaths,
) -> (String, String, Option<String>) {
    let title = match tool_name {
        "shell_exec" => "执行服务器命令",
        "shell_session" => "操作持久 Shell 会话",
        "workspace_list" => "浏览工作区目录",
        "workspace_survey" => "概览工作区结构",
        "workspace_search" => "搜索工作区代码",
        "workspace_read" => "读取工作区文件",
        "workspace_patch" => "修改工作区文件",
        "workspace_write" => "写入工作区文件",
        "apply_patch" => "应用多文件补丁",
        "workspace_undo" => "撤回工作区改动",
        "workspace_verify" => "校验工作区改动",
        "code_intel" => "查询 LSP 代码智能",
        "job_list" => "查看后台任务列表",
        "job_output" => "读取后台任务输出",
        "job_kill" => "终止后台任务",
        "present_file" => "声明工作区交付文件",
        "enter_worktree" => "创建隔离 Git Worktree",
        "exit_worktree" => "退出并清理 Git Worktree",
        "subagent_explore" => "运行只读探索子代理",
        "schedule_create" => "创建定时日程任务",
        "schedule_list" => "查看定时日程列表",
        "schedule_edit" => "修改定时日程任务",
        "schedule_delete" => "删除定时日程任务",
        "goal_create" => "创建持久 Goal 长目标",
        "goal_list" => "查看 Goal 目标列表",
        "goal_resume" => "恢复暂停的 Goal 目标",
        "goal_cancel" => "取消 Goal 目标",
        "lesson_propose" => "提交经验教训提案",
        "lesson_list" => "查看经验教训列表",
        "lesson_review" => "审批经验教训条目",
        "skill_read" => "读取 Skill 规范",
        "todo_write" => "更新任务清单",
        "config_manage" => "读取/修改配置",
        "system_info" => "查看系统状态",
        "system_events_query" => "查询系统运行事件",
        "web_fetch" => "读取网页内容",
        "web_search" => "联网搜索",
        "weather" => "查询天气",
        "memory_search" => "检索语义记忆",
        "user_profile_update" => "更新个人档案",
        "draw_image" => "调用 AI 绘图",
        name if name.starts_with("mcp__") => "调用外部 MCP 工具",
        _ => tool_name,
    }
    .to_string();

    match tool_name {
        "shell_exec" => {
            let cmd = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let resolved = resolve_shell_working_directory(
                args.get("cwd").and_then(Value::as_str),
                &paths.workspace_dir,
                paths,
                &cmd,
                user_message,
            );
            (
                title,
                cmd.chars().take(600).collect(),
                Some(resolved.directory.to_string_lossy().into_owned()),
            )
        }
        "shell_session" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("status")
                .trim();
            let input = args
                .get("input")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let preview = if input.is_empty() {
                format!("action={action}")
            } else {
                format!("[{action}] {input}")
            };
            let cwd = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            (title, preview.chars().take(600).collect(), cwd)
        }
        "workspace_read" => {
            let p = args.get("path").and_then(Value::as_str).unwrap_or("");
            let start = args.get("start_line").and_then(Value::as_u64);
            let end = args.get("end_line").and_then(Value::as_u64);
            let range = match (start, end) {
                (Some(s), Some(e)) => format!(" (L{s}-L{e})"),
                (Some(s), None) => format!(" (L{s}+)"),
                _ => String::new(),
            };
            (title, format!("{p}{range}"), None)
        }
        "workspace_search" => {
            let q = args
                .get("query")
                .or_else(|| args.get("pattern"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let p = args.get("path").and_then(Value::as_str).unwrap_or(".");
            (title, format!("query={q} · path={p}").chars().take(400).collect(), None)
        }
        "workspace_list" | "workspace_survey" | "workspace_verify" => {
            let p = args.get("path").and_then(Value::as_str).unwrap_or(".");
            (title, p.chars().take(300).collect(), None)
        }
        "workspace_patch" | "workspace_write" => {
            let p = args.get("path").and_then(Value::as_str).unwrap_or("");
            let preview = format!("修改/写入文件：{p}");
            (title, preview, None)
        }
        "apply_patch" => {
            let patch = args.get("patch").and_then(Value::as_str).unwrap_or("");
            let files: Vec<&str> = patch
                .lines()
                .filter_map(|l| {
                    l.strip_prefix("*** Add File: ")
                        .or_else(|| l.strip_prefix("*** Update File: "))
                        .or_else(|| l.strip_prefix("*** Delete File: "))
                        .or_else(|| l.strip_prefix("*** Move to: "))
                        .or_else(|| l.strip_prefix("+++ b/"))
                        .or_else(|| l.strip_prefix("+++ "))
                })
                .filter(|p| *p != "/dev/null")
                .take(5)
                .collect();
            let preview = if files.is_empty() {
                "应用工作区补丁".to_string()
            } else {
                format!("多文件补丁：{}", files.join(", "))
            };
            (title, preview, None)
        }
        "workspace_undo" => {
            let tid = args
                .get("turn_id")
                .and_then(Value::as_str)
                .unwrap_or("最近一轮检查点");
            let dry = args.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
            let list = args
                .get("list_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let preview = if list {
                "列出可撤回检查点".to_string()
            } else if dry {
                format!("预览撤回检查点：{tid}")
            } else {
                format!("撤回检查点：{tid}")
            };
            (title, preview, None)
        }
        "code_intel" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("status");
            let p = args.get("path").and_then(Value::as_str).unwrap_or("");
            let preview = if p.is_empty() {
                format!("action={action}")
            } else {
                format!("action={action} · {p}")
            };
            (title, preview.chars().take(300).collect(), None)
        }
        "config_manage" => {
            let p = args.get("path").and_then(Value::as_str).unwrap_or("");
            let kp = args.get("key_path").and_then(Value::as_str).unwrap_or("");
            let op = args
                .get("action")
                .or_else(|| args.get("operation"))
                .and_then(Value::as_str)
                .unwrap_or("read");
            let t = if matches!(
                op.trim().to_ascii_lowercase().as_str(),
                "update" | "set" | "delete" | "patch" | "merge" | "write"
            ) {
                "修改配置文件".to_string()
            } else {
                "读取配置文件".to_string()
            };
            (t, format!("{p} [{op} {kp}]").trim().to_string(), None)
        }
        "web_fetch" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            (title, url.chars().take(400).collect(), None)
        }
        "web_search" => {
            let preview = if let Some(arr) = args.get("queries").and_then(Value::as_array) {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" / ")
            } else {
                args.get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string()
            };
            (title, preview.chars().take(400).collect(), None)
        }
        "memory_search" => {
            let q = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
            (title, q.chars().take(300).collect(), None)
        }
        "weather" => {
            let city = args
                .get("city")
                .or_else(|| args.get("location"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            (title, city.chars().take(120).collect(), None)
        }
        "draw_image" => {
            let pr = args.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
            (title, pr.chars().take(300).collect(), None)
        }
        "system_info" => {
            let scope = args.get("scope").and_then(Value::as_str).unwrap_or("overview");
            (title, format!("scope={scope}"), None)
        }
        "system_events_query" => {
            let cat = args.get("category").and_then(Value::as_str).unwrap_or("all");
            let mins = args.get("since_minutes").and_then(Value::as_i64).unwrap_or(1440);
            (title, format!("category={cat}, since_minutes={mins}"), None)
        }
        "user_profile_update" => {
            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("auto");
            (title, format!("mode={mode}"), None)
        }
        "schedule_create" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let kind = args.get("rule_kind").and_then(Value::as_str).unwrap_or("");
            let expr = args.get("rule_expr").and_then(Value::as_str).unwrap_or("");
            let ro = args.get("read_only").and_then(Value::as_bool).unwrap_or(true);
            (
                title,
                format!("「{name}」 [{kind}: {expr}] (read_only={ro})")
                    .chars()
                    .take(400)
                    .collect(),
                None,
            )
        }
        "schedule_edit" | "schedule_delete" => {
            let id = args.get("schedule_id").and_then(Value::as_str).unwrap_or("");
            let en = args
                .get("enabled")
                .and_then(Value::as_bool)
                .map(|b| format!(" enabled={b}"))
                .unwrap_or_default();
            (title, format!("schedule_id={id}{en}"), None)
        }
        "goal_create" => {
            let obj = args.get("objective").and_then(Value::as_str).unwrap_or("");
            (title, obj.chars().take(400).collect(), None)
        }
        "goal_resume" | "goal_cancel" => {
            let id = args.get("task_id").and_then(Value::as_str).unwrap_or("");
            (title, format!("task_id={id}"), None)
        }
        "lesson_review" => {
            let id = args.get("id").and_then(Value::as_i64).unwrap_or(0);
            let dec = args.get("decision").and_then(Value::as_str).unwrap_or("");
            (title, format!("lesson #{id} -> {dec}"), None)
        }
        "subagent_explore" => {
            let obj = args.get("objective").and_then(Value::as_str).unwrap_or("");
            (title, obj.chars().take(400).collect(), None)
        }
        _ => {
            let raw = serde_json::to_string(args).unwrap_or_default();
            (title, raw.chars().take(400).collect(), None)
        }
    }
}

/// Layer 5: Evaluate approval policy (ask / auto / full_access) + Redline #4 private-origin web_fetch check.
pub fn evaluate_tool_approval(
    tool_name: &str,
    args: &Value,
    mode: ApprovalMode,
    user_message: &str,
    configured_private_origins: &[String],
    turn_approved_private_origins: &HashSet<String>,
    paths: &RuntimePaths,
) -> ApprovalEvaluation {
    evaluate_tool_approval_with_risk_override(
        tool_name,
        args,
        None,
        mode,
        user_message,
        configured_private_origins,
        turn_approved_private_origins,
        paths,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_tool_approval_with_risk_override(
    tool_name: &str,
    args: &Value,
    risk_override: Option<ToolRisk>,
    mode: ApprovalMode,
    user_message: &str,
    configured_private_origins: &[String],
    turn_approved_private_origins: &HashSet<String>,
    paths: &RuntimePaths,
) -> ApprovalEvaluation {
    let risk = risk_override.unwrap_or_else(|| classify_tool_call_risk(tool_name, args));
    let (title, preview, cwd) = build_approval_preview(tool_name, args, user_message, paths);

    // Redline #3 & #4: Private-origin `web_fetch` interactive approval & cloud metadata hard-exclusion
    if tool_name == "web_fetch" {
        let url = args.get("url").and_then(Value::as_str).unwrap_or("");
        let target = classify_web_fetch_target(url, configured_private_origins);
        // Invalid, credential-bearing, cloud metadata, or already-configured private origin:
        // NEVER pop an approvable dialog — metadata/creds proceed directly to an0-net SSRF hard-block!
        if !target.valid
            || target.has_credentials
            || target.is_cloud_metadata
            || target.is_configured_allowed
        {
            return ApprovalEvaluation {
                needs_approval: false,
                risk,
                reason: String::new(),
                approved_private_origin: None,
                title,
                preview,
                cwd,
            };
        }
        if target.is_private {
            if turn_approved_private_origins.contains(&target.origin) {
                return ApprovalEvaluation {
                    needs_approval: false,
                    risk: ToolRisk::High,
                    reason: String::new(),
                    approved_private_origin: Some(target.origin),
                    title,
                    preview,
                    cwd,
                };
            }
            // Only private URLs explicitly present in admin's original message may trigger approval;
            // prompt-injected private URLs from web pages fall through to an0-net SSRF rejection.
            if !is_explicit_web_fetch_url(url, user_message)
                && !is_explicit_web_fetch_origin(url, user_message)
            {
                return ApprovalEvaluation {
                    needs_approval: false,
                    risk: ToolRisk::High,
                    reason: String::new(),
                    approved_private_origin: None,
                    title,
                    preview,
                    cwd,
                };
            }
            return ApprovalEvaluation {
                needs_approval: mode != ApprovalMode::FullAccess,
                risk: ToolRisk::High,
                reason: format!(
                    "即将访问未在白名单中的本机/内网地址（{}），需要管理员确认放行",
                    target.origin
                ),
                approved_private_origin: Some(target.origin),
                title,
                preview,
                cwd,
            };
        }
    }

    if mode == ApprovalMode::FullAccess {
        return ApprovalEvaluation {
            needs_approval: false,
            risk,
            reason: String::new(),
            approved_private_origin: None,
            title,
            preview,
            cwd,
        };
    }

    let is_config_write = tool_name == "config_manage"
        && matches!(
            args.get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "update" | "set" | "delete" | "patch" | "merge" | "write"
        );

    let is_readonly_dry_call = (tool_name == "workspace_undo"
        && (args.get("list_only").and_then(Value::as_bool) == Some(true)
            || args.get("dry_run").and_then(Value::as_bool) == Some(true)))
        || (tool_name == "apply_patch"
            && args.get("dry_run").and_then(Value::as_bool) == Some(true));

    if mode == ApprovalMode::Ask {
        if (!is_readonly_dry_call && ASK_APPROVAL_TOOLS.contains(&tool_name))
            || is_config_write
            || risk != ToolRisk::Low
        {
            let reason = if risk == ToolRisk::High {
                "检测到高风险操作，当前为「请求批准」模式"
            } else if matches!(tool_name, "web_search" | "web_fetch" | "weather") {
                "当前为「请求批准」模式，使用互联网前需确认"
            } else {
                "当前为「请求批准」模式，执行命令或修改文件前需确认"
            };
            return ApprovalEvaluation {
                needs_approval: true,
                risk,
                reason: reason.into(),
                approved_private_origin: None,
                title,
                preview,
                cwd,
            };
        }
        return ApprovalEvaluation {
            needs_approval: false,
            risk,
            reason: String::new(),
            approved_private_origin: None,
            title,
            preview,
            cwd,
        };
    }

    // Default `auto`: request approval only for high risk or mutating server operations
    if risk == ToolRisk::High {
        return ApprovalEvaluation {
            needs_approval: true,
            risk: ToolRisk::High,
            reason: "检测到高风险操作（含命令替换、管道脚本或系统变更），需要管理员批准".into(),
            approved_private_origin: None,
            title,
            preview,
            cwd,
        };
    }
    if !is_readonly_dry_call
        && matches!(
            tool_name,
            "workspace_patch" | "workspace_write" | "apply_patch" | "workspace_undo"
        )
    {
        return ApprovalEvaluation {
            needs_approval: true,
            risk: ToolRisk::Medium,
            reason: if tool_name == "workspace_undo" {
                "即将回滚服务器工作区文件改动，需要管理员批准".into()
            } else {
                "即将修改服务器工作区文件，需要管理员批准".into()
            },
            approved_private_origin: None,
            title,
            preview,
            cwd,
        };
    }
    if is_config_write {
        return ApprovalEvaluation {
            needs_approval: true,
            risk: ToolRisk::Medium,
            reason: "即将修改服务器配置文件，需要管理员批准".into(),
            approved_private_origin: None,
            title,
            preview,
            cwd,
        };
    }
    if tool_name == "job_kill" {
        return ApprovalEvaluation {
            needs_approval: true,
            risk: ToolRisk::Medium,
            reason: "即将终止后台运行中的受管进程，需要管理员批准".into(),
            approved_private_origin: None,
            title,
            preview,
            cwd,
        };
    }
    if tool_name.starts_with("mcp__") && risk != ToolRisk::Low {
        return ApprovalEvaluation {
            needs_approval: true,
            risk,
            reason: format!("即将调用非只读外部 MCP 工具 `{tool_name}`，需要管理员批准"),
            approved_private_origin: None,
            title,
            preview,
            cwd,
        };
    }

    ApprovalEvaluation {
        needs_approval: false,
        risk,
        reason: String::new(),
        approved_private_origin: None,
        title,
        preview,
        cwd,
    }
}
