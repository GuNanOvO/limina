use std::fs;
use std::io;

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
        let Some(path) = crate::platform::paths::config_path() else {
            return Self::default();
        };
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> io::Result<()> {
        let Some(path) = crate::platform::paths::config_path() else {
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
        crate::platform::autostart::set(enabled)?;
        self.save()
    }
}
