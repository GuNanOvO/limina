use super::*;
use crate::settings::SETTINGS_FILE;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self, ConfigError> {
        #[cfg(unix)]
        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .ok_or(ConfigError::MissingHome)?;
        #[cfg(not(unix))]
        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
            .ok_or(ConfigError::MissingHome)?;
        #[cfg(unix)]
        let runtime_base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .ok_or(ConfigError::MissingRuntime)?;
        #[cfg(not(unix))]
        let runtime_base = std::env::var_os("XDG_RUNTIME_DIR")
            .or_else(|| std::env::var_os("TEMP"))
            .or_else(|| std::env::var_os("TMP"))
            .map(PathBuf::from)
            .ok_or(ConfigError::MissingRuntime)?;
        Ok(Self::from_dirs(
            config_base.join("limina"),
            runtime_base.join("limina"),
        ))
    }

    pub fn from_dirs(config_dir: impl Into<PathBuf>, runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            runtime_dir: runtime_dir.into(),
        }
    }

    pub fn identity_path(&self) -> PathBuf {
        self.config_dir.join(IDENTITY_FILE)
    }

    pub fn peers_path(&self) -> PathBuf {
        self.config_dir.join(PEERS_FILE)
    }

    pub fn permit_path(&self) -> PathBuf {
        self.runtime_dir.join(ENABLED_FILE)
    }

    pub fn layout_path(&self) -> PathBuf {
        self.config_dir.join("layout.json")
    }

    pub fn networks_path(&self) -> PathBuf {
        self.config_dir.join(NETWORKS_FILE)
    }

    pub fn settings_path(&self) -> PathBuf {
        self.config_dir.join(SETTINGS_FILE)
    }
}
