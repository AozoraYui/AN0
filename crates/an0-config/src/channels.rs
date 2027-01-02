use serde::{Deserialize, Serialize};

fn default_gateway_ws_bind() -> String {
    "127.0.0.1:8702".to_string()
}

fn default_gateway_ws_path() -> String {
    "/an0/channel-plugin".to_string()
}

fn default_true() -> bool {
    true
}

/// Platform-agnostic JSON-RPC 2.0 Channel Plugin Gateway configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelGatewayConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_gateway_ws_bind")]
    pub ws_bind: String,
    #[serde(default = "default_gateway_ws_path")]
    pub ws_path: String,
    #[serde(default)]
    pub unix_socket: String,
    #[serde(default)]
    pub auth_token: String,
}

impl Default for ChannelGatewayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ws_bind: default_gateway_ws_bind(),
            ws_path: default_gateway_ws_path(),
            unix_socket: String::new(),
            auth_token: String::new(),
        }
    }
}

impl ChannelGatewayConfig {
    pub fn effective_auth_token(&self) -> String {
        if let Ok(env_tok) = std::env::var("AN0_CHANNEL_PLUGIN_TOKEN") {
            let trimmed = env_tok.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        self.auth_token.trim().to_string()
    }
}

/// Supervision settings for external plugins under `<AN0_ROOT>/plugins/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelPluginsConfig {
    /// When `true` (default), `an0-server` scans `<AN0_ROOT>/plugins/` and automatically launches
    /// any plugin whose own `config.yaml` has `enabled: true`.
    #[serde(default = "default_true")]
    pub auto_start_enabled: bool,
}

impl Default for ChannelPluginsConfig {
    fn default() -> Self {
        Self {
            auto_start_enabled: true,
        }
    }
}

/// Top-level `config/channels.yaml` schema.
/// Note: unknown legacy fields (such as old `napcat` / `qq_official` arrays) are intentionally
/// ignored during deserialization so existing deployments upgrade smoothly without parse errors.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub gateway: ChannelGatewayConfig,
    #[serde(default)]
    pub plugins: ChannelPluginsConfig,
}
