use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

fn default_napcat_mode() -> String {
    "reverse_ws".to_string()
}

fn default_napcat_bind() -> String {
    "127.0.0.1:8705".to_string()
}

fn default_napcat_ws_path() -> String {
    "/onebot/v11/ws".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NapCatInstanceConfig {
    #[serde(default = "default_true")]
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NapCatPluginFileConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub instances: Vec<NapCatInstanceConfig>,
}

impl NapCatPluginFileConfig {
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
