//! Cached helper launch mode for the Windows service supervisor.
//!
//! Reading local settings must not run on every 500 ms supervisor scan: the
//! config loader takes the shared state lock and validates ACLs. Poll metadata
//! instead, reload only when the settings file changes, and keep the last good
//! mode if a transient read fails so privileged helpers are never killed by an
//! I/O race.

use std::path::Path;
use std::time::SystemTime;

use limina_config::LocalSettings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HelperMode {
    pub privileged: bool,
    pub allow_secure_desktop: bool,
}

impl HelperMode {
    pub fn from_settings(settings: &LocalSettings) -> Self {
        Self {
            privileged: settings.allow_admin_windows,
            allow_secure_desktop: settings.allow_admin_windows && settings.remote_unlock,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SettingsSignature {
    len: u64,
    modified: Option<SystemTime>,
}

fn settings_signature(path: &Path) -> Option<SettingsSignature> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(SettingsSignature {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

pub struct HelperModeTracker {
    mode: HelperMode,
    initialized: bool,
    last_signature: Option<Option<SettingsSignature>>,
    #[cfg(test)]
    fail_next_load: bool,
}

impl Default for HelperModeTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HelperModeTracker {
    pub fn new() -> Self {
        Self {
            mode: HelperMode::default(),
            initialized: false,
            last_signature: None,
            #[cfg(test)]
            fail_next_load: false,
        }
    }

    pub fn mode(&self) -> HelperMode {
        self.mode
    }

    /// Poll the settings metadata and reload the mode only if it changed.
    /// Returns true when the effective mode changed.
    pub fn poll(&mut self, settings_path: &Path) -> bool {
        let signature = settings_signature(settings_path);
        if self.last_signature.as_ref() == Some(&signature) {
            return false;
        }
        let previous = self.mode;
        match signature {
            Some(sig) => {
                // A stat-then-read race may make the file disappear, in
                // which case LocalSettings::load returns defaults. Re-stat
                // before and after the read and retry on any mismatch.
                if settings_signature(settings_path) != Some(sig.clone()) {
                    tracing::warn!(
                        path = %settings_path.display(),
                        "local settings changed while reading helper mode; keeping the previous mode"
                    );
                    return false;
                }
                #[cfg(test)]
                if self.fail_next_load {
                    self.fail_next_load = false;
                    tracing::warn!(
                        path = %settings_path.display(),
                        "injected transient local settings read failure; keeping the previous mode"
                    );
                    return false;
                }
                match LocalSettings::load(settings_path) {
                    Ok(settings) if settings_signature(settings_path) == Some(sig.clone()) => {
                        self.last_signature = Some(Some(sig));
                        self.mode = HelperMode::from_settings(&settings);
                        self.initialized = true;
                    }
                    Ok(_) => {
                        tracing::warn!(
                            path = %settings_path.display(),
                            "local settings changed while reading helper mode; keeping the previous mode"
                        );
                    }
                    Err(err) => tracing::warn!(
                        %err,
                        path = %settings_path.display(),
                        "cannot read local settings for helper mode; keeping the previous mode"
                    ),
                }
            }
            None if self.initialized => {
                self.last_signature = Some(None);
                tracing::warn!(
                    path = %settings_path.display(),
                    "local settings temporarily missing; keeping the previous helper mode"
                );
            }
            None => {
                self.mode = HelperMode::default();
                self.initialized = true;
                self.last_signature = Some(None);
            }
        }
        self.mode != previous
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_unreadable_settings_keep_the_last_good_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let settings = LocalSettings {
            allow_admin_windows: true,
            remote_unlock: true,
            ..LocalSettings::default()
        };
        settings.save(&path).expect("save settings");
        let mut tracker = HelperModeTracker::new();
        assert!(tracker.poll(&path), "first poll changes from default");
        assert_eq!(
            tracker.mode(),
            HelperMode {
                privileged: true,
                allow_secure_desktop: true,
            }
        );
        assert!(!tracker.poll(&path), "unchanged metadata does not reload");

        // Atomic writers may briefly make the file disappear; never downgrade.
        std::fs::remove_file(&path).expect("remove settings");
        assert!(!tracker.poll(&path));
        assert!(tracker.mode().privileged);
        assert!(tracker.mode().allow_secure_desktop);

        // A read error keeps the previous mode as well.
        std::fs::create_dir(&path).expect("directory blocks read");
        assert!(!tracker.poll(&path));
        assert!(tracker.mode().privileged);
        std::fs::remove_dir(&path).expect("remove blocking dir");

        let disabled = LocalSettings {
            allow_admin_windows: false,
            remote_unlock: true,
            ..LocalSettings::default()
        };
        disabled.save(&path).expect("save disabled");
        assert!(tracker.poll(&path));
        assert_eq!(tracker.mode(), HelperMode::default());
    }

    #[test]
    fn transient_load_failure_retries_without_a_new_metadata_signature() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let enabled = LocalSettings {
            allow_admin_windows: true,
            remote_unlock: true,
            ..LocalSettings::default()
        };
        enabled.save(&path).expect("save enabled");
        let mut tracker = HelperModeTracker::new();
        assert!(tracker.poll(&path));
        assert!(tracker.mode().privileged);

        let disabled = LocalSettings {
            allow_admin_windows: false,
            ..LocalSettings::default()
        };
        disabled.save(&path).expect("save disabled");
        tracker.fail_next_load = true;
        assert!(!tracker.poll(&path), "failed load keeps previous mode");
        assert!(tracker.mode().privileged);

        // Same file and metadata as the failed attempt: the next poll must
        // retry and apply the disabled policy.
        assert!(tracker.poll(&path));
        assert_eq!(tracker.mode(), HelperMode::default());
    }
}
