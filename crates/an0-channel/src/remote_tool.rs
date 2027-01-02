use std::sync::Arc;

use an0_protocol::{PluginToolCallContext, PluginToolDefinition};
use an0_storage::PendingActionRow;
use an0_tools::{
    ChannelMask, Tool, ToolContext, ToolError, ToolPermission, ToolRawResult, ToolRisk,
};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::plugin::ChannelPlugin;

const PENDING_ACTION_TTL_MS: i64 = 180_000;

/// Dynamic `an0_tools::Tool` proxy backed by a plug-and-play `ChannelPlugin`'s `channel.call_tool` RPC.
/// Zero `Box::leak`, fail-closed defaults, and core-enforced high-risk `pending_actions` confirmation.
pub struct RemotePluginToolAdapter {
    plugin: Arc<dyn ChannelPlugin>,
    def: PluginToolDefinition,
    permission: ToolPermission,
    channels: ChannelMask,
    risk: ToolRisk,
}

impl RemotePluginToolAdapter {
    pub fn new(plugin: Arc<dyn ChannelPlugin>, def: PluginToolDefinition) -> Self {
        let permission = match def.permission.trim().to_ascii_lowercase().as_str() {
            "everyone" => ToolPermission::Everyone,
            "all" => ToolPermission::All,
            _ => ToolPermission::Master,
        };
        let mut channels = ChannelMask::empty();
        for ch in &def.channels {
            match ch.trim().to_ascii_lowercase().as_str() {
                "group" | "qq_group" => channels |= ChannelMask::QQ_GROUP,
                "private" | "qq_private" => channels |= ChannelMask::QQ_PRIVATE,
                "mobile" => channels |= ChannelMask::MOBILE,
                "cli" => channels |= ChannelMask::CLI,
                "all" => channels |= ChannelMask::ALL,
                _ => {}
            }
        }
        if channels.is_empty() {
            channels = ChannelMask::QQ_GROUP | ChannelMask::QQ_PRIVATE;
        }
        let risk = match def
            .risk_level
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("high") => ToolRisk::High,
            Some("medium") => ToolRisk::Medium,
            Some("low") => ToolRisk::Low,
            _ if def.requires_confirmation => ToolRisk::High,
            _ if def.read_only => ToolRisk::Low,
            _ => ToolRisk::Medium,
        };
        Self {
            plugin,
            def,
            permission,
            channels,
            risk,
        }
    }
}

#[async_trait]
impl Tool for RemotePluginToolAdapter {
    fn name(&self) -> &str {
        &self.def.name
    }

    fn permission(&self) -> ToolPermission {
        self.permission
    }

    fn channels(&self) -> ChannelMask {
        self.channels
    }

    fn description(&self) -> &str {
        &self.def.description
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.def.name,
                "description": self.def.description,
                "parameters": self.def.parameters.clone(),
            }
        })
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        self.def.read_only
    }

    fn default_risk(&self, _args: &Value) -> ToolRisk {
        self.risk
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        if self.def.requires_confirmation && !ctx.confirmed_pending_action {
            let now_ms = Utc::now().timestamp_millis();
            let pending_id = format!("act_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let payload_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
            ctx.db
                .save_pending_action(PendingActionRow {
                    pending_id: pending_id.clone(),
                    user_id: ctx.user_id.clone(),
                    group_id: ctx.group_id.clone(),
                    action_type: self.def.name.clone(),
                    risk_level: "high".to_string(),
                    payload_json,
                    created_at: now_ms,
                    expires_at: now_ms + PENDING_ACTION_TTL_MS,
                    claimed_until: None,
                })
                .await
                .map_err(|e| ToolError::Failed(e.to_string()))?;
            let summary = format!(
                "高风险操作 {} 需要明确确认（参数：{}）。请在 180 秒内回复「确认执行」或「取消」。",
                self.def.name,
                serde_json::to_string(&args).unwrap_or_else(|_| "{}".into())
            );
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "status": "waiting",
                "pending": true,
                "needs_confirmation": true,
                "requires_confirmation": true,
                "pending_id": pending_id,
                "summary": summary,
            })));
        }

        let reg = self.plugin.registration();
        let call_ctx = PluginToolCallContext {
            plugin_id: reg.plugin_id,
            bot_id: reg.bot_id,
            platform: reg.platform,
            user_id: ctx.user_id.clone(),
            group_id: ctx.group_id.clone(),
            is_master: ctx.is_master,
            confirmed_pending_action: ctx.confirmed_pending_action,
            user_message: ctx.user_message.clone(),
            request_id: ctx.request_id.clone(),
        };

        match self.plugin.call_tool(&self.def.name, args, call_ctx).await {
            Ok(val) => Ok(ToolRawResult::Json(val)),
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "tool": self.def.name,
                "error": err.to_string(),
            }))),
        }
    }
}
