use std::fs;
use std::io;

use serde::{Deserialize, Serialize};

use crate::i18n::{Lang, set_lang};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default)]
    pub theme: ThemePreference,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub auto_resume: bool,
    #[serde(default)]
    pub window_size: Option<[f32; 2]>,
    #[serde(skip)]
    pub autostart_error: Option<String>,
}

pub(crate) const DEFAULT_WINDOW_SIZE: [f32; 2] = [620.0, 760.0];
pub(crate) const MIN_WINDOW_SIZE: [f32; 2] = [540.0, 560.0];
const MAX_WINDOW_SIZE: [f32; 2] = [8192.0, 8192.0];

fn default_language() -> String {
    // Chinese is the first shipped interface; users can switch in Settings.
    "zh".to_owned()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: default_language(),
            theme: ThemePreference::System,
            autostart: false,
            auto_resume: false,
            window_size: None,
            autostart_error: None,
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

    pub(crate) fn window_size_points(&self) -> [f32; 2] {
        let Some(size) = self.window_size else {
            return DEFAULT_WINDOW_SIZE;
        };
        if !size.iter().all(|value| value.is_finite()) || size.iter().any(|value| *value <= 0.0) {
            return DEFAULT_WINDOW_SIZE;
        }
        [
            size[0].clamp(MIN_WINDOW_SIZE[0], MAX_WINDOW_SIZE[0]),
            size[1].clamp(MIN_WINDOW_SIZE[1], MAX_WINDOW_SIZE[1]),
        ]
    }

    pub(crate) fn remember_window_size(&mut self, size: [f32; 2]) {
        if !size.iter().all(|value| value.is_finite()) || size.iter().any(|value| *value <= 0.0) {
            self.window_size = None;
            return;
        }
        self.window_size = Some([
            size[0].clamp(MIN_WINDOW_SIZE[0], MAX_WINDOW_SIZE[0]),
            size[1].clamp(MIN_WINDOW_SIZE[1], MAX_WINDOW_SIZE[1]),
        ]);
    }

    pub fn set_autostart(&mut self, enabled: bool) -> io::Result<()> {
        self.set_autostart_with(enabled, crate::platform::autostart::set, |settings| {
            settings.save()
        })
    }

    fn set_autostart_with<F, G>(
        &mut self,
        enabled: bool,
        set_platform: F,
        mut save: G,
    ) -> io::Result<()>
    where
        F: Fn(bool) -> io::Result<()>,
        G: FnMut(&Settings) -> io::Result<()>,
    {
        let previous = self.autostart;
        if let Err(error) = set_platform(enabled) {
            self.autostart_error = Some(error.to_string());
            return Err(error);
        }
        self.autostart = enabled;
        if let Err(save_error) = save(self) {
            self.autostart = previous;
            let restored = set_platform(previous);
            let error = match restored {
                Ok(()) => save_error,
                Err(rollback_error) => io::Error::new(
                    save_error.kind(),
                    format!("{save_error}; could not restore autostart: {rollback_error}"),
                ),
            };
            self.autostart_error = Some(error.to_string());
            return Err(error);
        }
        self.autostart_error = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn autostart_platform_failure_restores_previous_value_without_saving() {
        let mut settings = Settings {
            autostart: true,
            ..Default::default()
        };
        let mut saves = 0;
        let error = settings
            .set_autostart_with(
                false,
                |_enabled| {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "registry denied",
                    ))
                },
                |_| {
                    saves += 1;
                    Ok(())
                },
            )
            .expect_err("platform failure");
        assert_eq!(error.to_string(), "registry denied");
        assert!(settings.autostart);
        assert_eq!(settings.autostart_error.as_deref(), Some("registry denied"));
        assert_eq!(saves, 0);
    }

    #[test]
    fn autostart_save_failure_rolls_back_setting_and_platform_state() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let saves = Rc::new(RefCell::new(Vec::new()));
        let mut settings = Settings::default();
        let error = settings
            .set_autostart_with(
                true,
                |enabled| {
                    calls.borrow_mut().push(enabled);
                    Ok(())
                },
                |current| {
                    saves.borrow_mut().push(current.autostart);
                    Err(io::Error::other("disk full"))
                },
            )
            .expect_err("save failure");
        assert_eq!(error.to_string(), "disk full");
        assert!(!settings.autostart);
        assert_eq!(settings.autostart_error.as_deref(), Some("disk full"));
        assert_eq!(*calls.borrow(), vec![true, false]);
        assert_eq!(*saves.borrow(), vec![true]);
    }

    #[test]
    fn autostart_success_persists_new_value() {
        let mut settings = Settings {
            autostart_error: Some("previous error".to_owned()),
            ..Default::default()
        };
        settings
            .set_autostart_with(
                true,
                |_| Ok(()),
                |current| {
                    assert!(current.autostart);
                    Ok(())
                },
            )
            .expect("success");
        assert!(settings.autostart);
        assert!(settings.autostart_error.is_none());
    }

    #[test]
    fn autostart_error_is_not_serialized() {
        let settings = Settings {
            autostart_error: Some("denied".to_owned()),
            ..Default::default()
        };
        let text = serde_json::to_string(&settings).expect("json");
        assert!(!text.contains("autostart_error"));
    }

    #[test]
    fn theme_preference_defaults_and_round_trips() {
        let settings = Settings::default();
        assert_eq!(settings.theme, ThemePreference::System);
        let encoded = serde_json::to_string(&settings).expect("encode settings");
        let decoded: Settings = serde_json::from_str(&encoded).expect("decode settings");
        assert_eq!(decoded.theme, ThemePreference::System);
        for theme in [ThemePreference::Light, ThemePreference::Dark] {
            let encoded = serde_json::to_string(&Settings {
                theme,
                ..Default::default()
            })
            .expect("encode theme");
            let decoded: Settings = serde_json::from_str(&encoded).expect("decode theme");
            assert_eq!(decoded.theme, theme);
        }
        let legacy: Settings = serde_json::from_str(r#"{"language":"zh"}"#).expect("legacy");
        assert_eq!(legacy.theme, ThemePreference::System);
    }

    #[test]
    fn window_size_defaults_clamps_and_round_trips() {
        let mut settings = Settings::default();
        assert_eq!(settings.window_size_points(), [620.0, 760.0]);
        settings.remember_window_size([1200.0, 840.0]);
        assert_eq!(settings.window_size_points(), [1200.0, 840.0]);
        let encoded = serde_json::to_string(&settings).expect("encode window size");
        let decoded: Settings = serde_json::from_str(&encoded).expect("decode window size");
        assert_eq!(decoded.window_size_points(), [1200.0, 840.0]);
        let legacy: Settings =
            serde_json::from_str(r#"{"language":"en","autostart":false,"auto_resume":false}"#)
                .expect("decode legacy settings");
        assert_eq!(legacy.window_size_points(), [620.0, 760.0]);
        settings.remember_window_size([1.0, f32::NAN]);
        assert_eq!(settings.window_size_points(), [620.0, 760.0]);
        settings.remember_window_size([10.0, 20.0]);
        assert_eq!(settings.window_size_points(), [540.0, 560.0]);
        assert_eq!(settings.window_size, Some([540.0, 560.0]));
    }
}
