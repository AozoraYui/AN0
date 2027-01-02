use std::sync::Arc;

use an0_protocol::{
    ChannelCapabilities, ChannelRegistration, ForwardNode, OutboundMessage, PlatformSource,
    PluginToolCallContext,
};
use an0_tools::ToolRegistry;
use async_trait::async_trait;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ChannelError {
    #[error("channel plugin disconnected or unavailable: {0}")]
    Disconnected(String),
    #[error("channel action unsupported: {0}")]
    Unsupported(String),
    #[error("channel transport error: {0}")]
    Transport(String),
    #[error("channel invalid request: {0}")]
    InvalidRequest(String),
    #[error("channel error: {0}")]
    Other(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChannelSendResult {
    pub message_id: Option<String>,
    pub raw: Value,
}

impl ChannelSendResult {
    pub fn ok_with_id(message_id: impl Into<String>) -> Self {
        let mid = message_id.into();
        Self {
            raw: json!({ "status": "ok", "retcode": 0, "message_id": mid }),
            message_id: Some(mid),
        }
    }

    pub fn from_raw(raw: Value) -> Self {
        let message_id = raw
            .get("message_id")
            .or_else(|| raw.get("messageId"))
            .or_else(|| raw.get("data").and_then(|d| d.get("message_id").or_else(|| d.get("id"))))
            .or_else(|| raw.get("id"))
            .and_then(|v| match v {
                Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
        Self { message_id, raw }
    }
}

/// Core plug-and-play ChannelPlugin SPI (shared identically by in-process adapters & out-of-process RPC plugins).
#[async_trait]
pub trait ChannelPlugin: Send + Sync {
    fn registration(&self) -> ChannelRegistration;

    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities::from_bits_truncate(self.registration().capabilities)
    }

    fn platform(&self) -> PlatformSource {
        self.registration().platform
    }

    fn bot_id(&self) -> String {
        self.registration().bot_id
    }

    fn plugin_id(&self) -> String {
        self.registration().plugin_id
    }

    async fn send_message(&self, msg: OutboundMessage) -> Result<ChannelSendResult, ChannelError>;

    async fn send_forward(
        &self,
        group_id: Option<&str>,
        user_id: Option<&str>,
        nodes: Vec<ForwardNode>,
    ) -> Result<ChannelSendResult, ChannelError> {
        let _ = (group_id, user_id, nodes);
        Err(ChannelError::Unsupported(
            "this channel does not support merged forward messages".into(),
        ))
    }

    async fn set_emoji_reaction(
        &self,
        message_id: &str,
        emoji_id: &str,
    ) -> Result<(), ChannelError> {
        let _ = (message_id, emoji_id);
        Ok(())
    }

    async fn call_action(&self, action: &str, params: Value) -> Result<Value, ChannelError>;

    /// Executes a plugin-declared dynamic tool (`channel.call_tool` RPC for external plugins).
    async fn call_tool(
        &self,
        name: &str,
        args: Value,
        ctx: PluginToolCallContext,
    ) -> Result<Value, ChannelError> {
        let _ = (args, ctx);
        Err(ChannelError::Unsupported(format!(
            "channel plugin `{}` does not implement tool `{name}`",
            self.plugin_id()
        )))
    }

    /// Optional hook allowing in-process adapters (mainly tests) to register channel-scoped tools.
    fn register_tools(&self, _registry: &mut ToolRegistry) {}

    async fn shutdown(&self) {}
}

/// Multi-bot isolated plugin registry keyed strictly by `(plugin_id, bot_id)`.
#[derive(Default)]
pub struct ChannelPluginRegistry {
    plugins: DashMap<(String, String), Arc<dyn ChannelPlugin>>,
}

impl ChannelPluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, plugin: Arc<dyn ChannelPlugin>) -> ChannelRegistration {
        let reg = plugin.registration();
        self.plugins
            .insert((reg.plugin_id.clone(), reg.bot_id.clone()), plugin);
        reg
    }

    pub fn unregister(&self, plugin_id: &str, bot_id: &str) -> Option<Arc<dyn ChannelPlugin>> {
        self.plugins
            .remove(&(plugin_id.to_string(), bot_id.to_string()))
            .map(|(_, p)| p)
    }

    pub fn get(&self, plugin_id: &str, bot_id: &str) -> Option<Arc<dyn ChannelPlugin>> {
        self.plugins
            .get(&(plugin_id.to_string(), bot_id.to_string()))
            .map(|e| Arc::clone(e.value()))
    }

    pub fn find_by_bot_id(&self, bot_id: &str) -> Option<Arc<dyn ChannelPlugin>> {
        self.plugins
            .iter()
            .find(|e| e.key().1 == bot_id)
            .map(|e| Arc::clone(e.value()))
    }

    pub fn list(&self) -> Vec<ChannelRegistration> {
        self.plugins
            .iter()
            .map(|e| e.value().registration())
            .collect()
    }

    pub async fn shutdown_all(&self) {
        let items: Vec<Arc<dyn ChannelPlugin>> =
            self.plugins.iter().map(|e| Arc::clone(e.value())).collect();
        self.plugins.clear();
        for p in items {
            p.shutdown().await;
        }
    }
}
