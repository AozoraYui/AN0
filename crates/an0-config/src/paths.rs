use std::env;
use std::path::{Path, PathBuf};

/// Explicit runtime filesystem layout. Never assumes `process.cwd()` or `plugins/AI-Plugin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePaths {
    pub root_dir: PathBuf,
    pub config_dir: PathBuf,
    pub config_template_dir: PathBuf,
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub workspace_dir: PathBuf,
    pub skills_dir: PathBuf,
    pub plugins_dir: PathBuf,
}

impl RuntimePaths {
    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root_dir = root.as_ref().to_path_buf();
        Self {
            config_dir: root_dir.join("config"),
            config_template_dir: root_dir.join("config_template"),
            data_dir: root_dir.join("data"),
            log_dir: root_dir.join("logs"),
            workspace_dir: root_dir.clone(),
            skills_dir: root_dir.join("skills"),
            plugins_dir: root_dir.join("plugins"),
            root_dir,
        }
    }

    pub fn resolve_from_env(default_root: impl AsRef<Path>) -> Self {
        let env_path = |key: &str| {
            env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let root_dir = env_path("AN0_ROOT").unwrap_or_else(|| default_root.as_ref().to_path_buf());
        let config_dir = env_path("AN0_CONFIG_DIR").unwrap_or_else(|| root_dir.join("config"));
        let config_template_dir =
            env_path("AN0_CONFIG_TEMPLATE_DIR").unwrap_or_else(|| root_dir.join("config_template"));
        let data_dir = env_path("AN0_DATA_DIR").unwrap_or_else(|| root_dir.join("data"));
        let log_dir = env_path("AN0_LOG_DIR").unwrap_or_else(|| root_dir.join("logs"));
        let workspace_dir = env_path("AN0_WORKSPACE_DIR").unwrap_or_else(|| root_dir.clone());
        let skills_dir = env_path("AI_PLUGIN_SKILLS_DIR")
            .or_else(|| env_path("AN0_SKILLS_DIR"))
            .unwrap_or_else(|| root_dir.join("skills"));
        let plugins_dir = env_path("AN0_PLUGINS_DIR").unwrap_or_else(|| root_dir.join("plugins"));

        Self {
            root_dir,
            config_dir,
            config_template_dir,
            data_dir,
            log_dir,
            workspace_dir,
            skills_dir,
            plugins_dir,
        }
    }

    pub fn database_dir(&self) -> PathBuf {
        self.data_dir.join("database")
    }

    pub fn an0_db_file(&self) -> PathBuf {
        self.database_dir().join("an0.db")
    }

    pub fn vectors_db_file(&self) -> PathBuf {
        self.database_dir().join("vectors.db")
    }

    pub fn events_db_file(&self) -> PathBuf {
        self.database_dir().join("events.db")
    }

    pub fn mobile_client_dir(&self) -> PathBuf {
        self.data_dir.join("mobile_client")
    }

    pub fn pictures_dir(&self) -> PathBuf {
        self.mobile_client_dir().join("pictures")
    }

    pub fn ai_pictures_dir(&self) -> PathBuf {
        self.mobile_client_dir().join("ai_pictures")
    }

    pub fn account_db_dir(&self) -> PathBuf {
        self.data_dir.join("mobile_client_db")
    }

    pub fn account_db_file(&self) -> PathBuf {
        self.account_db_dir().join("account.db")
    }

    pub fn characters_dir(&self) -> PathBuf {
        self.data_dir.join("characters")
    }

    pub fn exports_dir(&self) -> PathBuf {
        self.data_dir.join("exports")
    }

    pub fn config_file(&self, name: &str) -> PathBuf {
        self.config_dir.join(name)
    }

    pub fn template_file(&self, name: &str) -> PathBuf {
        self.config_template_dir.join(name)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn derives_expected_subpaths_without_hardcoded_plugin_dir() {
        let paths = RuntimePaths::from_root("/opt/an0");
        assert_eq!(paths.an0_db_file(), PathBuf::from("/opt/an0/data/database/an0.db"));
        assert_eq!(paths.vectors_db_file(), PathBuf::from("/opt/an0/data/database/vectors.db"));
        assert_eq!(
            paths.account_db_file(),
            PathBuf::from("/opt/an0/data/mobile_client_db/account.db")
        );
        assert_eq!(paths.pictures_dir(), PathBuf::from("/opt/an0/data/mobile_client/pictures"));
        assert_eq!(
            paths.ai_pictures_dir(),
            PathBuf::from("/opt/an0/data/mobile_client/ai_pictures")
        );
        assert!(!paths.an0_db_file().to_string_lossy().contains("AI-Plugin"));
    }
}
