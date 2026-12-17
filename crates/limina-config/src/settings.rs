use super::*;
use crate::identity::write_private;

/// Trigger mode for the local emergency-focus gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmergencyTriggerMode {
    Press,
    Hold,
    MultiTap,
}

impl EmergencyTriggerMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Press => "press",
            Self::Hold => "hold",
            Self::MultiTap => "multi_tap",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "press" => Some(Self::Press),
            "hold" => Some(Self::Hold),
            "multi_tap" | "multitap" => Some(Self::MultiTap),
            _ => None,
        }
    }
}

/// How local physical input resolves against an inbound remote lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ConflictMode {
    #[default]
    #[serde(
        rename = "exclusive",
        alias = "local_exclusive",
        alias = "local-exclusive"
    )]
    LocalExclusive,
    #[serde(
        rename = "blend",
        alias = "blend_concurrent",
        alias = "blend-concurrent"
    )]
    BlendConcurrent,
}

impl ConflictMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalExclusive => "exclusive",
            Self::BlendConcurrent => "blend",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "exclusive" | "local_exclusive" => Some(Self::LocalExclusive),
            "blend" | "blend_concurrent" => Some(Self::BlendConcurrent),
            _ => None,
        }
    }
}

/// Receiver-local preferences. This file is never synchronized to peers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalSettings {
    pub blocked_shortcuts: Vec<String>,
    pub corner_deadzone_px: u16,
    pub edge_dwell_ms: u64,
    pub pointer_scale: f64,
    /// Transient edge-switching pause shortcut. The pause state itself is
    /// memory-only and is never persisted in this file.
    #[serde(default = "default_edge_suppress_shortcut")]
    pub edge_suppress_shortcut: String,
    /// User-owned device display name. `None` derives from the host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    /// Allow the current focus owner to inject input while this target user's
    /// session is locked. Local-only and off by default.
    pub remote_unlock: bool,
    /// Bounded continuation for the current remote-unlock source after the
    /// session becomes unlocked. Zero requires local recovery immediately.
    #[serde(default = "default_remote_unlock_grace_ms")]
    pub remote_unlock_grace_ms: u64,
    /// Keep the authenticated remote-unlock source's continuity after unlock
    /// instead of using the bounded grace window. Off by default.
    #[serde(default)]
    pub remote_unlock_keep_after_unlock: bool,
    /// Allow the installed LocalSystem service to launch its privileged helper
    /// for Windows lock/UAC desktops. Local-only and off by default.
    #[serde(default)]
    pub allow_admin_windows: bool,
    /// Enable passive visual edge/entry cues. Off by default; overlay backends
    /// must not allocate windows or surfaces while this is false.
    #[serde(default)]
    pub visual_cues: bool,
    /// Let a remote Ctrl+Alt+Del chord invoke the Windows service's SendSAS.
    /// Local-only, enterprise policy gated, and off by default.
    #[serde(default)]
    pub remote_sas: bool,
    #[serde(default)]
    pub emergency_shortcut: String,
    #[serde(default)]
    pub emergency_single_key: bool,
    #[serde(default = "default_emergency_hold_ms")]
    pub emergency_hold_ms: u64,
    #[serde(default = "default_emergency_double_tap_ms")]
    pub emergency_double_tap_ms: u64,
    #[serde(default)]
    pub emergency_allow_inactive: bool,
    /// Explicit emergency gesture trigger mode. Missing in legacy files,
    /// where chord settings remain immediate and single-key settings keep
    /// their existing hold/double-tap behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_trigger_mode: Option<EmergencyTriggerMode>,
    #[serde(default = "default_emergency_tap_count")]
    pub emergency_tap_count: u32,
    /// Watchdog configuration.
    #[serde(default = "default_watchdog_enabled")]
    pub watchdog_enabled: bool,
    #[serde(default = "default_watchdog_timeout_ms")]
    pub watchdog_timeout_ms: u64,
    #[serde(default = "default_watchdog_threshold")]
    pub watchdog_threshold: u32,
    pub conflict_cooldown_ms: u64,
    pub conflict_pointer_preempts: bool,
    /// Local/remote coexistence policy for an inbound remote lease.
    #[serde(default)]
    pub conflict_mode: ConflictMode,
}

pub(crate) const SETTINGS_FILE: &str = "settings.toml";
const MAX_BLOCKED_SHORTCUTS: usize = 64;
const MAX_SHORTCUT_LEN: usize = 64;

pub use limina_proto::{NEW_NETWORK_NAME, UNNAMED_DEVICE_NAME};

/// Names written by older pairing code. They are migration markers, not
/// meaningful device names.
pub fn is_legacy_placeholder_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("paired")
        || name.eq_ignore_ascii_case("node")
        || name.eq_ignore_ascii_case("limina")
}

fn default_pointer_scale() -> f64 {
    1.0
}

pub const DEFAULT_EDGE_SUPPRESS_SHORTCUT: &str = "Ctrl+Alt+Shift+Pause";

fn default_edge_suppress_shortcut() -> String {
    DEFAULT_EDGE_SUPPRESS_SHORTCUT.to_owned()
}

fn default_remote_unlock_grace_ms() -> u64 {
    60_000
}

fn emergency_shortcut_is_single_modifier(shortcut: &str) -> bool {
    matches!(
        shortcut.trim().to_ascii_lowercase().as_str(),
        "ctrl"
            | "control"
            | "leftctrl"
            | "leftcontrol"
            | "rctrl"
            | "rightctrl"
            | "rightcontrol"
            | "shift"
            | "leftshift"
            | "rshift"
            | "rightshift"
            | "alt"
            | "option"
            | "leftalt"
            | "ralt"
            | "rightalt"
            | "super"
            | "meta"
            | "win"
            | "command"
            | "cmd"
            | "leftmeta"
            | "leftsuper"
            | "rsuper"
            | "rightmeta"
            | "rightsuper"
    )
}

fn default_emergency_hold_ms() -> u64 {
    1200
}

fn default_emergency_double_tap_ms() -> u64 {
    350
}

fn default_emergency_tap_count() -> u32 {
    2
}

fn default_watchdog_enabled() -> bool {
    true
}

fn default_watchdog_timeout_ms() -> u64 {
    2000
}

fn default_watchdog_threshold() -> u32 {
    6
}

impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            blocked_shortcuts: Vec::new(),
            corner_deadzone_px: 0,
            edge_dwell_ms: 0,
            pointer_scale: default_pointer_scale(),
            edge_suppress_shortcut: default_edge_suppress_shortcut(),
            device_name: None,
            remote_unlock: false,
            remote_unlock_grace_ms: default_remote_unlock_grace_ms(),
            remote_unlock_keep_after_unlock: false,
            allow_admin_windows: false,
            visual_cues: false,
            remote_sas: false,
            emergency_shortcut: String::new(),
            emergency_single_key: false,
            emergency_hold_ms: default_emergency_hold_ms(),
            emergency_double_tap_ms: default_emergency_double_tap_ms(),
            emergency_allow_inactive: false,
            emergency_trigger_mode: None,
            emergency_tap_count: default_emergency_tap_count(),
            watchdog_enabled: default_watchdog_enabled(),
            watchdog_timeout_ms: default_watchdog_timeout_ms(),
            watchdog_threshold: default_watchdog_threshold(),
            conflict_cooldown_ms: 1500,
            conflict_pointer_preempts: false,
            conflict_mode: ConflictMode::LocalExclusive,
        }
    }
}

impl LocalSettings {
    pub fn effective_edge_suppress_shortcut(&self) -> String {
        let shortcut = self.edge_suppress_shortcut.trim();
        if shortcut.is_empty() {
            DEFAULT_EDGE_SUPPRESS_SHORTCUT.to_owned()
        } else {
            shortcut.to_owned()
        }
    }

    pub fn effective_emergency_trigger_mode(&self) -> EmergencyTriggerMode {
        if let Some(mode) = self.emergency_trigger_mode {
            return mode;
        }
        if self.emergency_single_key
            || emergency_shortcut_is_single_modifier(&self.emergency_shortcut)
        {
            EmergencyTriggerMode::Hold
        } else {
            EmergencyTriggerMode::Press
        }
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        #[derive(Deserialize, Default)]
        struct SchemaProbe {
            #[serde(default)]
            schema_version: Option<u32>,
        }
        let path = path.as_ref();
        let parent_exists = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .is_none_or(Path::exists);
        if !parent_exists {
            return Ok(Self::default());
        }
        let _lock = lock_config_state(path)?;
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(ConfigError::Io(err)),
        };
        let probe: SchemaProbe = toml::from_str(&text)?;
        if probe.schema_version != Some(CONFIG_SCHEMA_VERSION) {
            return Err(ConfigError::UnsupportedSchemaVersion {
                path: path.to_path_buf(),
                found: probe.schema_version,
                expected: CONFIG_SCHEMA_VERSION,
            });
        }
        let legacy_focus_lock = text.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed
                .strip_prefix("focus_lock")
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        });
        let mut settings: Self = toml::from_str(&text)?;
        // Older releases accepted a wider pointer-speed range (0.1..=4.0),
        // corner deadzones up to 512 px, zero/250..=5000 hold times and zero
        // double-tap windows. Keep unrelated settings and clamp only those
        // legacy values instead of discarding the whole file on upgrade.
        settings.repair_legacy_ranges();
        settings.validate()?;
        if legacy_focus_lock {
            // `focus_lock` was an old persisted focus-lock switch. It must not
            // survive as an edge-suppression state: rewrite the file without
            // the legacy key instead of leaving a misleading dormant toggle.
            let clean = format!(
                "schema_version = {CONFIG_SCHEMA_VERSION}\n{}",
                toml::to_string_pretty(&settings)?
            );
            write_private(path, clean.as_bytes())?;
        }
        Ok(settings)
    }

    fn repair_legacy_ranges(&mut self) {
        if !self.pointer_scale.is_finite() {
            self.pointer_scale = 1.0;
        } else {
            self.pointer_scale = self.pointer_scale.clamp(0.2, 5.0);
        }
        self.corner_deadzone_px = self.corner_deadzone_px.min(128);
        self.emergency_hold_ms = if self.emergency_hold_ms == 0 {
            default_emergency_hold_ms()
        } else {
            self.emergency_hold_ms.clamp(300, 3000)
        };
        self.emergency_double_tap_ms = if self.emergency_double_tap_ms == 0 {
            default_emergency_double_tap_ms()
        } else {
            self.emergency_double_tap_ms.clamp(100, 1000)
        };
        self.emergency_tap_count = self.emergency_tap_count.clamp(2, 5);
        self.watchdog_timeout_ms = self.watchdog_timeout_ms.clamp(500, 60_000);
        self.watchdog_threshold = self.watchdog_threshold.clamp(1, 100);
        self.conflict_cooldown_ms = self.conflict_cooldown_ms.min(10_000);
        if self.edge_suppress_shortcut.trim().is_empty() {
            self.edge_suppress_shortcut = default_edge_suppress_shortcut();
        }
        if !self.allow_admin_windows {
            self.remote_sas = false;
        }
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), ConfigError> {
        let path = path.as_ref();
        self.validate()?;
        let mut text = toml::to_string_pretty(self)?;
        text = format!("schema_version = {CONFIG_SCHEMA_VERSION}\n{text}");
        let _lock = lock_config_state(path)?;
        write_private(path, text.as_bytes())?;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.pointer_scale.is_finite() || !(0.2..=5.0).contains(&self.pointer_scale) {
            return Err(ConfigError::InvalidSettings(
                "pointer_scale must be between 0.2 and 5.0".to_owned(),
            ));
        }
        // 128 px is a reasonable fraction of any supported display's short
        // edge; the edge router additionally clamps it to half the extent.
        if self.corner_deadzone_px > 128 {
            return Err(ConfigError::InvalidSettings(
                "corner_deadzone_px must be <= 128".to_owned(),
            ));
        }
        if self.edge_dwell_ms > 5000 {
            return Err(ConfigError::InvalidSettings(
                "edge_dwell_ms must be <= 5000".to_owned(),
            ));
        }
        if let Some(name) = self.device_name.as_ref() {
            let name = name.trim();
            if name.is_empty() || name.len() > MAX_PEER_NAME || name.chars().any(char::is_control) {
                return Err(ConfigError::InvalidSettings(
                    "device_name must be 1..=128 visible bytes".to_owned(),
                ));
            }
        }
        if self.remote_unlock_grace_ms > 300_000 {
            return Err(ConfigError::InvalidSettings(
                "remote_unlock_grace_ms must be <= 300000".to_owned(),
            ));
        }
        if self.remote_unlock_keep_after_unlock && !self.remote_unlock {
            return Err(ConfigError::InvalidSettings(
                "remote_unlock_keep_after_unlock requires remote_unlock".to_owned(),
            ));
        }
        if self.remote_sas && !self.allow_admin_windows {
            return Err(ConfigError::InvalidSettings(
                "remote_sas requires allow_admin_windows".to_owned(),
            ));
        }
        let shortcut = self.emergency_shortcut.trim();
        if shortcut.len() > 128 || shortcut.chars().any(char::is_control) {
            return Err(ConfigError::InvalidSettings(
                "emergency_shortcut must be <= 128 visible characters".to_owned(),
            ));
        }
        let suppress_shortcut = self.effective_edge_suppress_shortcut();
        if suppress_shortcut.len() > 128 || suppress_shortcut.chars().any(char::is_control) {
            return Err(ConfigError::InvalidSettings(
                "edge_suppress_shortcut must be <= 128 visible characters".to_owned(),
            ));
        }
        if !(300..=3000).contains(&self.emergency_hold_ms) {
            return Err(ConfigError::InvalidSettings(
                "emergency_hold_ms must be 300..=3000".to_owned(),
            ));
        }
        if !(100..=1000).contains(&self.emergency_double_tap_ms) {
            return Err(ConfigError::InvalidSettings(
                "emergency_double_tap_ms must be 100..=1000".to_owned(),
            ));
        }
        if !(2..=5).contains(&self.emergency_tap_count) {
            return Err(ConfigError::InvalidSettings(
                "emergency_tap_count must be 2..=5".to_owned(),
            ));
        }
        if !(500..=60_000).contains(&self.watchdog_timeout_ms) {
            return Err(ConfigError::InvalidSettings(
                "watchdog_timeout_ms must be 500..=60000".to_owned(),
            ));
        }
        if !(1..=100).contains(&self.watchdog_threshold) {
            return Err(ConfigError::InvalidSettings(
                "watchdog_threshold must be 1..=100".to_owned(),
            ));
        }
        if self.conflict_cooldown_ms > 10_000 {
            return Err(ConfigError::InvalidSettings(
                "conflict_cooldown_ms must be <= 10000".to_owned(),
            ));
        }
        if self.blocked_shortcuts.len() > MAX_BLOCKED_SHORTCUTS {
            return Err(ConfigError::InvalidSettings(format!(
                "at most {MAX_BLOCKED_SHORTCUTS} blocked shortcuts are allowed"
            )));
        }
        for shortcut in &self.blocked_shortcuts {
            if shortcut.is_empty() || shortcut.len() > MAX_SHORTCUT_LEN {
                return Err(ConfigError::InvalidSettings(
                    "blocked shortcut must be 1..=64 bytes".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_focus_lock_is_removed_and_never_becomes_transient_suppress() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        std::fs::write(
            &path,
            "schema_version = 2\nfocus_lock = true\nedge_dwell_ms = 120\n",
        )
        .expect("write legacy settings");
        let settings = LocalSettings::load(&path).expect("load legacy settings");
        assert_eq!(settings.edge_dwell_ms, 120);
        assert_eq!(
            settings.effective_edge_suppress_shortcut(),
            DEFAULT_EDGE_SUPPRESS_SHORTCUT
        );
        let cleaned = std::fs::read_to_string(&path).expect("read cleaned settings");
        assert!(!cleaned.contains("focus_lock"), "{cleaned}");
        assert!(!cleaned.contains("edge_suppressed"), "{cleaned}");

        let settings = LocalSettings {
            edge_suppress_shortcut: "Ctrl+Alt+Shift+F10".to_owned(),
            ..LocalSettings::default()
        };
        settings.save(dir.path().join("saved.toml")).expect("save");
        let saved = std::fs::read_to_string(dir.path().join("saved.toml")).expect("saved text");
        assert!(saved.contains("edge_suppress_shortcut"));
        assert!(!saved.contains("edge_suppressed"));
        assert!(!saved.contains("focus_lock"));
    }
}
