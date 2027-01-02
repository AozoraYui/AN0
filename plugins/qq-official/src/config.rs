use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

fn default_qq_official_mode() -> String {
    "ws".to_string()
}

fn default_qq_official_webhook_bind() -> String {
    "127.0.0.1:8706".to_string()
}

fn default_qq_official_webhook_path() -> String {
    "/qq-official/webhook".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QqOfficialInstanceConfig {
    #[serde(default = "default_true")]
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
pub struct QqOfficialPluginFileConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub instances: Vec<QqOfficialInstanceConfig>,
}

impl QqOfficialPluginFileConfig {
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_yaml_ng::from_str(&raw).map_err(|e| e.to_string())
    }
}
