use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tempfile::NamedTempFile;

use crate::store::ConfigError;

pub const MODEL_STATUS_FORMAT_VERSION: u32 = 3;
pub const MAX_DRAW_PRESETS: usize = 100;
pub const MAX_DRAW_PRESET_ALIASES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessControlMode {
    #[default]
    Whitelist,
    Blacklist,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AccessControlConfig {
    #[serde(default)]
    pub mode: AccessControlMode,
    #[serde(default)]
    pub whitelist_groups: Vec<String>,
    #[serde(default)]
    pub whitelist_users: Vec<String>,
    #[serde(default)]
    pub blacklist_groups: Vec<String>,
    #[serde(default)]
    pub blacklist_users: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiNameConfig {
    pub name: String,
}

impl Default for AiNameConfig {
    fn default() -> Self {
        Self { name: "诺亚".to_string() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrustedGroupsConfig {
    #[serde(default)]
    pub groups: Vec<String>,
}

impl TrustedGroupsConfig {
    pub fn normalized(mut self) -> Self {
        self.groups = self
            .groups
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawPreset {
    pub command: String,
    pub name: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

pub fn validate_draw_preset_list(
    presets: &[DrawPreset],
    reserved_tokens: &[&str],
) -> Result<(), ConfigError> {
    if presets.len() > MAX_DRAW_PRESETS {
        return Err(ConfigError::Validation("preset_limit_reached".into()));
    }
    let reserved: HashSet<String> = reserved_tokens
        .iter()
        .map(|t| t.trim().trim_start_matches('#').to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut used = HashSet::new();
    for preset in presets {
        let cmd = preset.command.trim().trim_start_matches('#');
        if cmd.is_empty()
            || cmd.chars().count() > 32
            || cmd.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(ConfigError::Validation("invalid_preset_command".into()));
        }
        if preset.name.trim().is_empty()
            || preset.name.chars().count() > 80
            || preset.name.chars().any(char::is_control)
        {
            return Err(ConfigError::Validation("invalid_preset_name".into()));
        }
        if preset.prompt.trim().is_empty()
            || preset.prompt.chars().count() > 16_000
            || preset
                .prompt
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err(ConfigError::Validation("invalid_preset_prompt".into()));
        }
        if preset.aliases.len() > MAX_DRAW_PRESET_ALIASES {
            return Err(ConfigError::Validation("invalid_preset_alias".into()));
        }
        let lower_cmd = cmd.to_ascii_lowercase();
        if reserved.contains(&lower_cmd) || !used.insert(lower_cmd) {
            return Err(ConfigError::Validation("preset_conflict".into()));
        }
        for alias in &preset.aliases {
            let a = alias.trim().trim_start_matches('#');
            if a.is_empty()
                || a.chars().count() > 32
                || a.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(ConfigError::Validation("invalid_preset_alias".into()));
            }
            let lower_a = a.to_ascii_lowercase();
            if reserved.contains(&lower_a) || !used.insert(lower_a) {
                return Err(ConfigError::Validation("preset_conflict".into()));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaSection {
    #[serde(default)]
    pub user_instruction: String,
    #[serde(default)]
    pub model_confirmation: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentSection {
    #[serde(default)]
    pub trusted_group: String,
    #[serde(default)]
    pub public_group: String,
    #[serde(default)]
    pub private_chat: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullCheckpointPrompts {
    #[serde(default)]
    pub single_chunk: String,
    #[serde(default)]
    pub per_chunk: String,
    #[serde(default)]
    pub merge: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncrementalCheckpointPrompts {
    #[serde(default)]
    pub with_context: String,
    #[serde(default)]
    pub no_context: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchIncrementalPrompts {
    #[serde(default)]
    pub with_base: String,
    #[serde(default)]
    pub no_base: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiPromptConfig {
    #[serde(default)]
    pub persona: PersonaSection,
    #[serde(default)]
    pub environment: EnvironmentSection,
    #[serde(default)]
    pub full_checkpoint: FullCheckpointPrompts,
    #[serde(default)]
    pub incremental_checkpoint: IncrementalCheckpointPrompts,
    #[serde(default)]
    pub batch_incremental: BatchIncrementalPrompts,
    #[serde(default)]
    pub daily_summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonaTurn {
    pub role: String,
    pub text: String,
}

pub fn expand_prompt(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        let placeholder = format!("{{{k}}}");
        out = out.replace(&placeholder, v);
    }
    out
}

impl AiPromptConfig {
    pub fn persona_primer(&self, ai_name: &str) -> Vec<PersonaTurn> {
        let instruction = expand_prompt(self.persona.user_instruction.trim(), &[("AI_NAME", ai_name)]);
        if instruction.is_empty() {
            return Vec::new();
        }
        let confirmation =
            expand_prompt(self.persona.model_confirmation.trim(), &[("AI_NAME", ai_name)]);
        let mut out = vec![PersonaTurn { role: "system".to_string(), text: instruction }];
        if !confirmation.is_empty() {
            out.push(PersonaTurn { role: "model".to_string(), text: confirmation });
        }
        out
    }

    /// Channel-isolated mobile persona primer (patches legacy QQ plain-text strings without mutating QQ primer).
    pub fn mobile_persona_primer(&self, ai_name: &str) -> Vec<PersonaTurn> {
        self.persona_primer(ai_name)
            .into_iter()
            .map(|mut turn| {
                turn.text = turn
                    .text
                    .replace("【重要格式要求 - 最高优先级】", "【QQ 渠道格式要求 - 仅 QQ 生效】")
                    .replace(
                        "我会一直用纯文本回答哦，绝对不会使用任何Markdown格式！",
                        "我会按当前渠道的格式要求回复。",
                    );
                turn
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelStatusMeta {
    pub format: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelStatusEntry {
    #[serde(default)]
    pub success_count: u64,
    #[serde(default)]
    pub fail_count: u64,
    #[serde(default)]
    pub avg_latency_ms: f64,
    #[serde(default)]
    pub last_used: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatusEntry {
    #[serde(default)]
    pub success_count: u64,
    #[serde(default)]
    pub fail_count: u64,
    #[serde(default)]
    pub last_used: i64,
    #[serde(default)]
    pub last_error: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelStatusFile {
    pub _meta: ModelStatusMeta,
    #[serde(default)]
    pub models: BTreeMap<String, ModelStatusEntry>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderStatusEntry>,
}

impl Default for ModelStatusFile {
    fn default() -> Self {
        Self {
            _meta: ModelStatusMeta {
                format: MODEL_STATUS_FORMAT_VERSION,
                updated_at: Utc::now().to_rfc3339(),
                description: None,
            },
            models: BTreeMap::new(),
            providers: BTreeMap::new(),
        }
    }
}

impl ModelStatusFile {
    /// Parses both v3 structured format and legacy flat JSON format, migrating cleanly to v3.
    pub fn from_json_str(content: &str) -> Result<(Self, bool), ConfigError> {
        let raw: JsonValue = serde_json::from_str(content)?;
        if raw.get("_meta").and_then(|m| m.get("format")).and_then(JsonValue::as_u64)
            == Some(MODEL_STATUS_FORMAT_VERSION as u64)
        {
            let parsed: Self = serde_json::from_value(raw)?;
            return Ok((parsed, false));
        }

        // Legacy flat format migration
        let mut migrated = Self::default();
        if let Some(obj) = raw.as_object() {
            for (k, v) in obj {
                if k == "_meta" {
                    continue;
                }
                if k == "_provider_status" {
                    if let Some(pmap) = v.as_object() {
                        for (pid, pv) in pmap {
                            if let Ok(entry) = serde_json::from_value::<ProviderStatusEntry>(pv.clone()) {
                                migrated.providers.insert(pid.clone(), entry);
                            }
                        }
                    }
                    continue;
                }
                if let Ok(entry) = serde_json::from_value::<ModelStatusEntry>(v.clone()) {
                    migrated.models.insert(k.clone(), entry);
                }
            }
        }
        Ok((migrated, true))
    }

    pub fn prune_and_sanitize(
        &mut self,
        valid_model_keys: &HashSet<String>,
        valid_provider_ids: &HashSet<String>,
    ) {
        self.models.retain(|k, _| valid_model_keys.contains(k));
        self.providers.retain(|k, _| valid_provider_ids.contains(k));
        for entry in self.models.values_mut() {
            if !entry.avg_latency_ms.is_finite() || entry.avg_latency_ms < 0.0 {
                entry.avg_latency_ms = 0.0;
            }
            if entry.last_used < 0 {
                entry.last_used = 0;
            }
        }
        for entry in self.providers.values_mut() {
            if entry.last_used < 0 {
                entry.last_used = 0;
            }
            if entry.last_error.chars().count() > 500 {
                entry.last_error = entry.last_error.chars().take(500).collect();
            }
        }
        self._meta.format = MODEL_STATUS_FORMAT_VERSION;
        self._meta.updated_at = Utc::now().to_rfc3339();
    }
}

pub fn atomic_write_string(path: &Path, content: &str) -> Result<(), ConfigError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(content.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| ConfigError::Io(e.error))?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_model_status_and_prunes_stale_entries() {
        let legacy = r#"{
            "p1-m1": { "success_count": 5, "fail_count": 1, "avg_latency_ms": 420.5, "last_used": 1000 },
            "old-dead": { "success_count": 1 },
            "_provider_status": { "p1": { "success_count": 5, "last_error": "" } }
        }"#;
        let (mut status, migrated) = ModelStatusFile::from_json_str(legacy).unwrap();
        assert!(migrated);
        let valid_models = HashSet::from(["p1-m1".to_string()]);
        let valid_providers = HashSet::from(["p1".to_string()]);
        status.prune_and_sanitize(&valid_models, &valid_providers);
        assert!(status.models.contains_key("p1-m1"));
        assert!(!status.models.contains_key("old-dead"));
        assert_eq!(status._meta.format, 3);
    }

    #[test]
    fn mobile_persona_primer_does_not_mutate_qq_primer() {
        let mut p = AiPromptConfig::default();
        p.persona.user_instruction = "我是{AI_NAME}。【重要格式要求 - 最高优先级】纯文本".into();
        p.persona.model_confirmation = "我会一直用纯文本回答哦，绝对不会使用任何Markdown格式！".into();
        let qq = p.persona_primer("诺亚");
        let mob = p.mobile_persona_primer("诺亚");
        assert!(qq[0].text.contains("【重要格式要求 - 最高优先级】"));
        assert!(mob[0].text.contains("【QQ 渠道格式要求 - 仅 QQ 生效】"));
        assert!(mob[1].text.contains("我会按当前渠道的格式要求回复。"));
    }
}
