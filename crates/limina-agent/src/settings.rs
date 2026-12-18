use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseBehavior {
    #[default]
    Hide,
    Ask,
    Quit,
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
    pub close_behavior: CloseBehavior,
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
            close_behavior: CloseBehavior::Hide,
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
        write_atomic(&path, &text)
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
        self.set_autostart_with(
            enabled,
            crate::platform::autostart::set,
            crate::platform::service::set_startup,
            |settings| settings.save(),
        )
    }

    fn set_autostart_with<F, G, H>(
        &mut self,
        enabled: bool,
        set_login: F,
        set_service: G,
        mut save: H,
    ) -> io::Result<()>
    where
        F: Fn(bool) -> io::Result<()>,
        G: Fn(bool) -> io::Result<()>,
        H: FnMut(&Settings) -> io::Result<()>,
    {
        let previous = self.autostart;
        // A service start-type change may require controlled elevation. Do it
        // before touching the per-user login entry so a cancelled prompt leaves
        // the login entry untouched.
        if let Err(error) = set_service(enabled) {
            self.autostart_error = Some(error.to_string());
            return Err(error);
        }
        if let Err(error) = set_login(enabled) {
            let restored = set_service(previous);
            let error = match restored {
                Ok(()) => error,
                Err(rollback_error) => io::Error::new(
                    error.kind(),
                    format!("{error}; could not restore service startup: {rollback_error}"),
                ),
            };
            self.autostart_error = Some(error.to_string());
            return Err(error);
        }
        self.autostart = enabled;
        if let Err(save_error) = save(self) {
            self.autostart = previous;
            let login_restored = set_login(previous);
            let service_restored = set_service(previous);
            let error = match (login_restored, service_restored) {
                (Ok(()), Ok(())) => save_error,
                (login, service) => io::Error::new(
                    save_error.kind(),
                    format!(
                        "{save_error}; rollback login: {}; rollback service: {}",
                        login
                            .err()
                            .map_or_else(|| "ok".to_owned(), |err| err.to_string()),
                        service
                            .err()
                            .map_or_else(|| "ok".to_owned(), |err| err.to_string())
                    ),
                ),
            };
            self.autostart_error = Some(error.to_string());
            return Err(error);
        }
        self.autostart_error = None;
        Ok(())
    }
}

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("settings.json");
    let temp = parent.join(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = (|| -> io::Result<()> {
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        rename_with_retry(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    const ATTEMPTS: u32 = 10;
    #[cfg(not(windows))]
    const ATTEMPTS: u32 = 1;
    let mut attempt = 1;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < ATTEMPTS && is_retryable_rename_error(&err) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn is_retryable_rename_error(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(
            err.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock
        )
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn atomic_write_replaces_content_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent.json");
        write_atomic(&path, br#"{"language":"en"}"#).expect("first write");
        write_atomic(&path, br#"{"language":"zh"}"#).expect("second write");
        assert_eq!(
            fs::read(&path).expect("read target"),
            br#"{"language":"zh"}"#
        );
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temporaries: {leftovers:?}");
        assert_eq!(
            fs::read_dir(dir.path())
                .expect("read dir")
                .filter_map(Result::ok)
                .count(),
            1
        );
    }

    #[test]
    fn autostart_service_failure_leaves_login_untouched_without_saving() {
        let mut settings = Settings {
            autostart: true,
            ..Default::default()
        };
        let mut saves = 0;
        let login_calls = Rc::new(RefCell::new(Vec::new()));
        let error = settings
            .set_autostart_with(
                false,
                |enabled| {
                    login_calls.borrow_mut().push(enabled);
                    Ok(())
                },
                |_enabled| {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "service denied",
                    ))
                },
                |_| {
                    saves += 1;
                    Ok(())
                },
            )
            .expect_err("service failure");
        assert_eq!(error.to_string(), "service denied");
        assert!(settings.autostart);
        assert_eq!(settings.autostart_error.as_deref(), Some("service denied"));
        assert!(login_calls.borrow().is_empty());
        assert_eq!(saves, 0);
    }

    #[test]
    fn autostart_login_failure_rolls_back_service_startup() {
        let service_calls = Rc::new(RefCell::new(Vec::new()));
        let mut settings = Settings {
            autostart: true,
            ..Default::default()
        };
        let error = settings
            .set_autostart_with(
                false,
                |_enabled| Err(io::Error::other("login denied")),
                |enabled| {
                    service_calls.borrow_mut().push(enabled);
                    Ok(())
                },
                |_| Ok(()),
            )
            .expect_err("login failure");
        assert_eq!(error.to_string(), "login denied");
        assert!(settings.autostart);
        assert_eq!(*service_calls.borrow(), vec![false, true]);
    }

    #[test]
    fn autostart_save_failure_rolls_back_login_and_service_state() {
        let service_calls = Rc::new(RefCell::new(Vec::new()));
        let login_calls = Rc::new(RefCell::new(Vec::new()));
        let saves = Rc::new(RefCell::new(Vec::new()));
        let mut settings = Settings::default();
        let error = settings
            .set_autostart_with(
                true,
                |enabled| {
                    login_calls.borrow_mut().push(enabled);
                    Ok(())
                },
                |enabled| {
                    service_calls.borrow_mut().push(enabled);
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
        assert_eq!(*login_calls.borrow(), vec![true, false]);
        assert_eq!(*service_calls.borrow(), vec![true, false]);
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
    fn close_behavior_defaults_and_round_trips() {
        let settings = Settings::default();
        assert_eq!(settings.close_behavior, CloseBehavior::Hide);
        for behavior in [CloseBehavior::Hide, CloseBehavior::Ask, CloseBehavior::Quit] {
            let encoded = serde_json::to_string(&Settings {
                close_behavior: behavior,
                ..Default::default()
            })
            .expect("encode close behavior");
            let decoded: Settings = serde_json::from_str(&encoded).expect("decode close behavior");
            assert_eq!(decoded.close_behavior, behavior);
        }
        let legacy: Settings = serde_json::from_str(r#"{"language":"zh"}"#).expect("legacy");
        assert_eq!(legacy.close_behavior, CloseBehavior::Hide);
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
