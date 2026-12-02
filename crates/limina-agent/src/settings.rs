use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::i18n::{Lang, set_lang};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub auto_resume: bool,
}

fn default_language() -> String {
    // Chinese is the first shipped interface; users can switch in Settings.
    "zh".to_owned()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: default_language(),
            autostart: false,
            auto_resume: false,
        }
    }
}

impl Settings {
    pub fn lang(&self) -> Lang {
        Lang::from_code(&self.language)
    }

    pub fn apply_language(&self) {
        set_lang(self.lang());
    }

    pub fn load() -> Self {
        let Some(path) = config_path() else {
            return Self::default();
        };
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> io::Result<()> {
        let Some(path) = config_path() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        fs::write(path, text)
    }

    pub fn set_autostart(&mut self, enabled: bool) -> io::Result<()> {
        self.autostart = enabled;
        let path = autostart_path().ok_or_else(|| io::Error::other("no home directory"))?;
        if enabled {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, AUTOSTART_ENTRY)?;
        } else if path.exists() {
            fs::remove_file(path)?;
        }
        self.save()
    }
}

fn config_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|base| base.join("limina/agent.json"))
}

fn autostart_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|base| base.join("autostart/limina.desktop"))
}

const AUTOSTART_ENTRY: &str = "[Desktop Entry]\nType=Application\nName=Limina\nComment=Start the Limina tray, edge bridge, and session\nExec=/usr/bin/systemctl --user start limina-agent.service limina-bridge.service\nTerminal=false\nNoDisplay=true\nOnlyShowIn=KDE;\nX-KDE-autostart-after=panel\n";
