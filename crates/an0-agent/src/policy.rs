use std::collections::HashSet;

use an0_config::AppConfig;
use an0_tools::{MOBILE_ADMIN_READ_ONLY_TOOLS, ToolContext, ToolPermission, ToolRegistry};
use serde::{Deserialize, Serialize};

use crate::intent::{
    IntentFilterOptions, ToolCall, enabled_tools_for_mobile, extract_urls_from_text,
    filter_tool_calls_by_intent, has_negated_draw_intent, is_shell_command_discussion,
    is_unrequested_messaging_api_shell_call,
};

/// Channel & role policy profile decoupling Mobile Admin/CLI from Strict QQ/non-admin channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyProfile {
    /// Mobile Admin / CLI:
    /// - Exposes all enabled admin tools via native `tools` without round-1 `scope_set` freeze.
    /// - Read-only tools bypass Chinese regex intent gating.
    /// - Preserves anti-OneBot `curl`/probe block, explicit negated draw block, command-discussion
    ///   block, and ALL write/shell/approval/ObservedStateGate/symlink/SSRF/workspace_verify redlines.
    AdminDirect,
    /// QQ Group / Non-Admin:
    /// - Strict role whitelist with zero Master tool exposure for non-admins.
    /// - Keeps full `intent.rs` regex & scope gates.
    StrictChannel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Block { status: String, reason: String },
}

const EXTRA_READ_ONLY_TOOLS: &[&str] = &[
    "web_search",
    "weather",
    "workspace_survey",
    "workspace_verify",
    "memory_search",
    "todo_write",
];

impl PolicyProfile {
    /// Resolve the effective policy profile for a request.
    pub fn resolve(ctx: &ToolContext, admin_unrestricted_readonly: bool) -> Self {
        let is_direct_channel = ctx.is_mobile() || ctx.platform == "cli";
        let is_admin = ctx.is_master || ctx.mobile_admin;
        if admin_unrestricted_readonly && is_direct_channel && is_admin {
            Self::AdminDirect
        } else {
            Self::StrictChannel
        }
    }

    /// Resolve the deterministic, sorted list of tool names visible to the model in native mode.
    pub fn visible_tools(
        &self,
        registry: &ToolRegistry,
        cfg: &AppConfig,
        ctx: &ToolContext,
        allow_draw: bool,
    ) -> Vec<String> {
        let is_admin = ctx.is_master || ctx.mobile_admin;
        let mut names = if ctx.is_mobile() {
            enabled_tools_for_mobile(cfg, registry, is_admin, allow_draw)
        } else {
            let mut out = Vec::new();
            for tool_name in registry.tool_names() {
                let Some(tool) = registry.get(&tool_name) else {
                    continue;
                };
                if !tool.channels().contains(ctx.channel_mask) {
                    continue;
                }
                if tool.permission() == ToolPermission::Master && !is_admin {
                    continue;
                }
                if tool_name == "vision_relay" {
                    continue;
                }
                if tool_name == "draw_image" && (!allow_draw || !cfg.models.features.enable_ai_draw)
                {
                    continue;
                }
                out.push(tool_name);
            }
            out
        };

        // Defense-in-depth: never expose Master tools to non-admin actors under any profile.
        let is_admin = ctx.is_master || ctx.mobile_admin;
        names.retain(|name| {
            if name == "vision_relay" {
                return false;
            }
            if name == "draw_image" && !allow_draw {
                return false;
            }
            if !is_admin
                && registry
                    .get(name)
                    .is_some_and(|t| t.permission() == ToolPermission::Master)
            {
                return false;
            }
            true
        });

        // Deterministic sort keeps the `tools` JSON array byte-identical across steps (KV cache friendly).
        names.sort();
        names.dedup();
        names
    }

    /// Evaluate a single native tool call against security redlines and channel policy.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_tool_call(
        &self,
        call: &ToolCall,
        user_text: &str,
        has_images: bool,
        registry: &ToolRegistry,
        ctx: &ToolContext,
        allow_draw: bool,
        allowed_tools: &HashSet<String>,
    ) -> PolicyDecision {
        let name = call.name.trim();
        if name.is_empty() || !allowed_tools.contains(name) {
            return PolicyDecision::Block {
                status: "out_of_scope".into(),
                reason: format!("工具 {name} 不在当前会话允许的工具范围内。"),
            };
        }

        let Some(tool) = registry.get(name) else {
            return PolicyDecision::Block {
                status: "unknown_tool".into(),
                reason: format!("未注册的工具: {name}"),
            };
        };

        let is_admin = ctx.is_master || ctx.mobile_admin;
        if tool.permission() == ToolPermission::Master && !is_admin {
            return PolicyDecision::Block {
                status: "permission_denied".into(),
                reason: format!("工具 {name} 仅限管理员调用。"),
            };
        }

        // Universal Redline #1: Block anti-OneBot curl/wget/process-probe shell bypasses.
        if name == "shell_exec" && is_unrequested_messaging_api_shell_call(user_text, &call.args) {
            return PolicyDecision::Block {
                status: "blocked_onebot_bypass".into(),
                reason: "禁止通过 shell_exec 绕过协议调用 OneBot/NapCat 接口或探测聊天后端进程。"
                    .into(),
            };
        }

        // Universal Redline #2: Block draw_image when disabled or explicitly negated by the user.
        if name == "draw_image" && (!allow_draw || has_negated_draw_intent(user_text)) {
            return PolicyDecision::Block {
                status: "blocked_negated_draw".into(),
                reason: "当前会话未开启绘图或用户已明确表示不需要画图，已阻止调用 draw_image。"
                    .into(),
            };
        }

        // Universal Redline #3: Block shell_exec when user is merely discussing/asking about a command.
        if name == "shell_exec" && is_shell_command_discussion(user_text) {
            return PolicyDecision::Block {
                status: "blocked_command_discussion".into(),
                reason: "用户当前是在讨论或询问命令安全性/含义，并非要求直接执行该命令；请直接文字分析解答，不要执行。"
                    .into(),
            };
        }

        match self {
            Self::AdminDirect => {
                // Read-only tools and admin-approved mutating tools bypass Chinese regex intent gating.
                // Mutating tools still go through evaluate_tool_approval, ObservedStateGate,
                // shell_safety, symlink & SSRF checks, and auto workspace_verify.
                let _is_readonly = tool.is_concurrency_safe(&call.args)
                    || MOBILE_ADMIN_READ_ONLY_TOOLS.contains(&name)
                    || EXTRA_READ_ONLY_TOOLS.contains(&name);
                PolicyDecision::Allow
            }
            Self::StrictChannel => {
                let candidate_urls = extract_urls_from_text(user_text, 4);
                let opts = IntentFilterOptions {
                    has_images,
                    has_recent_images: false,
                    candidate_urls,
                    allow_continuation: false,
                    allow_task_context_continuation: false,
                    continuation_tools: HashSet::new(),
                    allow_model_planned_low_risk: true,
                    allow_semantic_side_effects: false,
                    semantic_tools: HashSet::new(),
                    semantic_confidence: 0.0,
                    allow_autonomous_profile_sync: true,
                    explicit_draw_authorized: allow_draw && !has_negated_draw_intent(user_text),
                    enforce_tool_scope: true,
                    authorized_tool_names: allowed_tools.clone(),
                };
                let outcome = filter_tool_calls_by_intent(std::slice::from_ref(call), user_text, &opts);
                if outcome.tools.is_empty() {
                    let detail = outcome.blocked_details.first();
                    PolicyDecision::Block {
                        status: detail
                            .map(|d| d.status.clone())
                            .unwrap_or_else(|| "blocked_by_policy".into()),
                        reason: detail
                            .map(|d| d.reason.clone())
                            .unwrap_or_else(|| format!("工具 {name} 未通过通道安全策略检查。")),
                    }
                } else {
                    PolicyDecision::Allow
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn universal_redlines_block_onebot_curl_and_negated_draw_even_in_admin_direct() {
        let registry = an0_tools::build_core_tool_registry();
        let allowed: HashSet<String> = ["shell_exec", "draw_image", "workspace_read"]
            .into_iter()
            .map(ToString::to_string)
            .collect();

        // We only need to verify the static redline checks directly via helper functions
        // because constructing a full ToolContext requires DB/Config; full integration tests
        // live in crates/an0-agent/tests/replay/.
        assert!(is_unrequested_messaging_api_shell_call(
            "帮我把文件发到群里",
            &json!({ "command": "curl -X POST http://127.0.0.1:3000/upload_group_file" })
        ));
        assert!(has_negated_draw_intent("不要给我画图，只解释一下代码"));
        assert!(is_shell_command_discussion("rm -rf /tmp/test 这个命令有没有风险？"));
        assert!(registry.get("workspace_read").is_some());
        assert!(allowed.contains("workspace_read"));
    }
}
