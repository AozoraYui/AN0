use serde::{Deserialize, Serialize};

fn default_gateway_ws_bind() -> String {
    "127.0.0.1:8702".to_string()
}

fn default_gateway_ws_path() -> String {
    "/an0/channel-plugin".to_string()
}

fn default_napcat_mode() -> String {
    "reverse_ws".to_string()
}

fn default_napcat_bind() -> String {
    "127.0.0.1:8705".to_string()
}

fn default_napcat_ws_path() -> String {
    "/onebot/v11/ws".to_string()
}

fn default_qq_official_mode() -> String {
    "ws".to_string()
}

fn default_qq_official_webhook_bind() -> String {
    "127.0.0.1:8706".to_string()
}

fn default_qq_official_webhook_path() -> String {
    "/qq-official/webhook".to_string()
}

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NapCatInstanceConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub plugin_id: String,
    #[serde(default)]
    pub bot_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default = "default_napcat_mode")]
    pub mode: String,
    #[serde(default = "default_napcat_bind")]
    pub bind: String,
    #[serde(default = "default_napcat_ws_path")]
    pub ws_path: String,
    #[serde(default)]
    pub forward_url: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub master_qq_ids: Vec<String>,
}

impl Default for NapCatInstanceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            plugin_id: "napcat".to_string(),
            bot_id: String::new(),
            display_name: "NapCat OneBot 11".to_string(),
            mode: default_napcat_mode(),
            bind: default_napcat_bind(),
            ws_path: default_napcat_ws_path(),
            forward_url: String::new(),
            access_token: String::new(),
            master_qq_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QqOfficialInstanceConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub plugin_id: String,
    #[serde(default)]
    pub bot_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub sandbox: bool,
    #[serde(default = "default_qq_official_mode")]
    pub mode: String,
    #[serde(default = "default_qq_official_webhook_bind")]
    pub webhook_bind: String,
    #[serde(default = "default_qq_official_webhook_path")]
    pub webhook_path: String,
    #[serde(default)]
    pub master_open_ids: Vec<String>,
}

impl Default for QqOfficialInstanceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            plugin_id: "qq-official".to_string(),
            bot_id: String::new(),
            display_name: "QQ Official Bot".to_string(),
            app_id: String::new(),
            client_secret: String::new(),
            sandbox: false,
            mode: default_qq_official_mode(),
            webhook_bind: default_qq_official_webhook_bind(),
            webhook_path: default_qq_official_webhook_path(),
            master_open_ids: Vec::new(),
        }
    }
}

impl QqOfficialInstanceConfig {
    pub fn effective_client_secret(&self) -> String {
        if let Ok(env_sec) = std::env::var("AN0_QQ_OFFICIAL_SECRET") {
            let trimmed = env_sec.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        self.client_secret.trim().to_string()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub gateway: ChannelGatewayConfig,
    #[serde(default)]
    pub napcat: Vec<NapCatInstanceConfig>,
    #[serde(default)]
    pub qq_official: Vec<QqOfficialInstanceConfig>,
}
