use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use arc_swap::ArcSwap;
use thiserror::Error;

use crate::channels::ChannelsConfig;
use crate::files::{
    AccessControlConfig, AiNameConfig, AiPromptConfig, DrawPreset, ModelStatusFile,
    TrustedGroupsConfig, atomic_write_string,
};
use crate::mobile_ws::MobileWsConfig;
use crate::models::{ModelsDocumentBundle, parse_models_config_yaml};
use crate::paths::RuntimePaths;

const TEMPLATE_FILES: &[&str] = &[
    "access_control.yaml",
    "ai_name.yaml",
    "ai_prompt.yaml",
    "channels.yaml",
    "disabled_models.json",
    "draw_presets.yaml",
    "mobile_ws.yaml",
    "model_status.json",
    "models_config.yaml",
    "trusted_groups.yaml",
];

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("YAML parse/serialize error: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
    #[error("JSON parse/serialize error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("config validation error: {0}")]
    Validation(String),
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub paths: RuntimePaths,
    pub models: ModelsDocumentBundle,
    pub mobile_ws: MobileWsConfig,
    pub ai_name: String,
    pub prompts: AiPromptConfig,
    pub draw_presets: Vec<DrawPreset>,
    pub access_control: AccessControlConfig,
    pub trusted_groups: TrustedGroupsConfig,
    pub channels: ChannelsConfig,
    pub disabled_models: HashSet<String>,
    pub model_status: ModelStatusFile,
}

impl AppConfig {
    pub fn load(paths: RuntimePaths) -> Result<Self, ConfigError> {
        bootstrap_missing_templates(&paths)?;

        let models_yaml = fs::read_to_string(paths.config_file("models_config.yaml"))?;
        let models = parse_models_config_yaml(&models_yaml)?;

        let mobile_ws_yaml =
            fs::read_to_string(paths.config_file("mobile_ws.yaml")).unwrap_or_default();
        let mobile_ws = MobileWsConfig::from_yaml_str(&mobile_ws_yaml)?;

        let ai_name_cfg: AiNameConfig = read_yaml_or_default(&paths.config_file("ai_name.yaml"))?;
        let ai_name = if ai_name_cfg.name.trim().is_empty() {
            AiNameConfig::default().name
        } else {
            ai_name_cfg.name.trim().to_string()
        };

        let prompts: AiPromptConfig = read_yaml_or_default(&paths.config_file("ai_prompt.yaml"))?;
        let draw_presets: Vec<DrawPreset> =
            read_yaml_or_default(&paths.config_file("draw_presets.yaml"))?;
        let access_control: AccessControlConfig =
            read_yaml_or_default(&paths.config_file("access_control.yaml"))?;
        let trusted_groups: TrustedGroupsConfig =
            read_yaml_or_default::<TrustedGroupsConfig>(&paths.config_file("trusted_groups.yaml"))?
                .normalized();
        let channels: ChannelsConfig = read_yaml_or_default(&paths.config_file("channels.yaml"))?;

        let disabled_vec: Vec<String> =
            read_json_or_default(&paths.config_file("disabled_models.json"))?;
        let disabled_models: HashSet<String> = disabled_vec
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let status_path = paths.config_file("model_status.json");
        let (mut model_status, migrated) = if status_path.exists() {
            let raw = fs::read_to_string(&status_path)?;
            if raw.trim().is_empty() {
                (ModelStatusFile::default(), false)
            } else {
                ModelStatusFile::from_json_str(&raw)?
            }
        } else {
            (ModelStatusFile::default(), false)
        };
        if migrated {
            let valid_models: HashSet<String> =
                models.models.iter().map(|m| m.status_key()).collect();
            let valid_providers: HashSet<String> =
                models.providers.iter().map(|p| p.id.clone()).collect();
            model_status.prune_and_sanitize(&valid_models, &valid_providers);
            let _ = atomic_write_string(&status_path, &serde_json::to_string_pretty(&model_status)?);
        }

        Ok(Self {
            paths,
            models,
            mobile_ws,
            ai_name,
            prompts,
            draw_presets,
            access_control,
            trusted_groups,
            channels,
            disabled_models,
            model_status,
        })
    }
}

/// Lock-free atomic configuration holder. Every `reload()` rebuilds cleanly from defaults + disk,
/// preventing stale keys from lingering when deleted from YAML files.
pub struct ConfigStore {
    paths: RuntimePaths,
    current: ArcSwap<AppConfig>,
}

impl ConfigStore {
    pub fn load(paths: RuntimePaths) -> Result<Self, ConfigError> {
        let cfg = AppConfig::load(paths.clone())?;
        Ok(Self { paths, current: ArcSwap::from_pointee(cfg) })
    }

    pub fn get(&self) -> Arc<AppConfig> {
        self.current.load_full()
    }

    pub fn reload(&self) -> Result<Arc<AppConfig>, ConfigError> {
        let next = Arc::new(AppConfig::load(self.paths.clone())?);
        self.current.store(Arc::clone(&next));
        Ok(next)
    }

    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    pub fn save_draw_presets(&self, presets: &[DrawPreset]) -> Result<Arc<AppConfig>, ConfigError> {
        let serialized = serde_yaml_ng::to_string(presets)?;
        atomic_write_string(&self.paths.config_file("draw_presets.yaml"), &serialized)?;
        self.reload()
    }

    pub fn save_trusted_groups(
        &self,
        trusted: &TrustedGroupsConfig,
    ) -> Result<Arc<AppConfig>, ConfigError> {
        let normalized = trusted.clone().normalized();
        let serialized = serde_yaml_ng::to_string(&normalized)?;
        atomic_write_string(&self.paths.config_file("trusted_groups.yaml"), &serialized)?;
        self.reload()
    }

    pub fn save_access_control(
        &self,
        acl: &AccessControlConfig,
    ) -> Result<Arc<AppConfig>, ConfigError> {
        let serialized = serde_yaml_ng::to_string(acl)?;
        atomic_write_string(&self.paths.config_file("access_control.yaml"), &serialized)?;
        self.reload()
    }

    pub fn save_disabled_models(
        &self,
        disabled: &HashSet<String>,
    ) -> Result<Arc<AppConfig>, ConfigError> {
        let mut sorted: Vec<&String> = disabled.iter().collect();
        sorted.sort();
        let serialized = serde_json::to_string_pretty(&sorted)?;
        atomic_write_string(&self.paths.config_file("disabled_models.json"), &serialized)?;
        self.reload()
    }

    pub fn save_model_status(
        &self,
        status: &ModelStatusFile,
    ) -> Result<Arc<AppConfig>, ConfigError> {
        let serialized = serde_json::to_string_pretty(status)?;
        atomic_write_string(&self.paths.config_file("model_status.json"), &serialized)?;
        self.reload()
    }
}

fn bootstrap_missing_templates(paths: &RuntimePaths) -> Result<(), ConfigError> {
    fs::create_dir_all(&paths.config_dir)?;
    for name in TEMPLATE_FILES {
        let dst = paths.config_file(name);
        if dst.exists() {
            continue;
        }
        let src = paths.template_file(name);
        if src.exists() {
            fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

fn read_yaml_or_default<T>(path: &Path) -> Result<T, ConfigError>
where
    T: serde::de::DeserializeOwned + Default,
{
    if !path.exists() {
        return Ok(T::default());
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(T::default());
    }
    Ok(serde_yaml_ng::from_str(&raw)?)
}

fn read_json_or_default<T>(path: &Path) -> Result<T, ConfigError>
where
    T: serde::de::DeserializeOwned + Default,
{
    if !path.exists() {
        return Ok(T::default());
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(T::default());
    }
    Ok(serde_json::from_str(&raw)?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn bootstraps_real_config_templates_and_reloads_cleanly() {
        let tmp = TempDir::new().unwrap();
        let repo_templates = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("config_template");
        let mut paths = RuntimePaths::from_root(tmp.path());
        paths.config_template_dir = repo_templates;

        let store = ConfigStore::load(paths.clone()).unwrap();
        let cfg = store.get();
        assert_eq!(cfg.ai_name, "诺亚");
        assert_eq!(cfg.draw_presets.len(), 8);
        assert_eq!(cfg.models.models.len(), 3);
        assert!(cfg.models.features.enable_content_safety);
        assert!(!cfg.mobile_ws.enabled);

        // Mutate ai_name.yaml and verify reload swaps cleanly
        fs::write(paths.config_file("ai_name.yaml"), "name: 诺亚2\n").unwrap();
        let reloaded = store.reload().unwrap();
        assert_eq!(reloaded.ai_name, "诺亚2");
    }
}
