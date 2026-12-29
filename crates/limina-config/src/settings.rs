use super::*;
use crate::identity::write_private;
use limina_proto::{
    ActionHotkeyBinding, CLIPBOARD_AUTO_FILE_MIB_DEFAULT, CLIPBOARD_AUTO_FILE_MIB_MAX,
    CLIPBOARD_MAX_FILE_MIB_DEFAULT, CLIPBOARD_MAX_FILE_MIB_LIMIT, CLIPBOARD_MAX_FILE_MIB_MIN,
    ClipboardMode, HotkeyAction, MAX_ACTION_HOTKEYS,
};
use std::collections::BTreeMap;

/// Trigger mode for the local emergency-focus gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmergencyTriggerMode {
    #[default]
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
    #[serde(rename = "exclusive")]
    LocalExclusive,
    #[serde(rename = "blend")]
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
        match text.trim().to_ascii_lowercase().as_str() {
            "exclusive" => Some(Self::LocalExclusive),
            "blend" => Some(Self::BlendConcurrent),
            _ => None,
        }
    }
}

/// Receiver-local preferences. This file is never synchronized to peers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalSettings {
    pub blocked_shortcuts: Vec<String>,
    /// Corner deadzone that protects window close buttons and taskbar
    /// corners. Missing fields migrate to [`DEFAULT_CORNER_DEADZONE_PX`];
    /// an explicit user value (including zero) always wins.
    #[serde(default = "default_corner_deadzone_px")]
    pub corner_deadzone_px: u16,
    pub edge_dwell_ms: u64,
    /// Outward raw displacement required before a pinned pointer may cross an
    /// outer edge. Only [`EDGE_PUSH_LEVELS`] are valid.
    #[serde(default = "default_edge_push_px")]
    pub edge_push_px: u16,
    pub pointer_scale: f64,
    /// Per-source pointer speed overrides in thousandths, keyed by the
    /// remote peer's hex id. Empty entries inherit `pointer_scale`.
    #[serde(default)]
    pub peer_pointer_scales: BTreeMap<String, u16>,
    /// Per-device scroll speed overrides in thousandths, keyed by the
    /// controlled peer's hex id. Missing entries use 1000 (1.0x).
    #[serde(default)]
    pub peer_scroll_scales: BTreeMap<String, u16>,
    /// Per-device natural-scroll inversion keyed by the controlled peer's hex
    /// id. Missing entries use false.
    #[serde(default)]
    pub peer_natural_scroll: BTreeMap<String, bool>,
    /// Transient edge-switching pause shortcut. The pause state itself is
    /// memory-only and is never persisted in this file.
    #[serde(default = "default_edge_suppress_shortcut")]
    pub edge_suppress_shortcut: String,
    /// Local physical shortcuts that trigger actions on this node.
    #[serde(default)]
    pub action_hotkeys: Vec<ActionHotkeyBinding>,
    /// User-owned device display name. `None` derives from the host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    /// Allow the current focus owner to inject input while this target user's
    /// session is locked. Local-only and off by default.
    pub remote_unlock: bool,
    /// Allow the installed LocalSystem service to launch its privileged helper
    /// for Windows lock/UAC desktops. Local-only and off by default.
    #[serde(default)]
    pub allow_admin_windows: bool,
    /// Enable passive visual edge/entry cues. Off by default; overlay backends
    /// must not allocate windows or surfaces while this is false.
    #[serde(default)]
    pub visual_cues: bool,
    /// Shake the local pointer to locate it on the active screen. Enabled by
    /// default; on-screen cue rendering still requires `visual_cues`.
    #[serde(default = "default_shake_to_locate")]
    pub shake_to_locate: bool,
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
    #[serde(default)]
    pub emergency_trigger_mode: EmergencyTriggerMode,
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
    /// Automatically inhibit idle/display sleep while a remote input lease is
    /// active and real input activity was seen within the last two minutes.
    #[serde(default = "default_prevent_sleep_while_active")]
    pub prevent_sleep_while_active: bool,
    /// Do not cross an edge while a local or inbound modifier key is held.
    #[serde(default)]
    pub pause_edge_while_modifier_held: bool,
    /// Explicit opt-in to ignore third-party injected Windows input while
    /// capturing. Off by default so remapping tools remain usable.
    #[serde(default)]
    pub ignore_third_party_injected_input: bool,
    /// Capture and translate non-DIRECT Linux laptop touchpads. Advanced
    /// fallback switch; enabled by default.
    #[serde(default = "default_capture_linux_touchpad")]
    pub capture_linux_touchpad: bool,
    /// Clipboard synchronization mode.
    #[serde(default)]
    pub clipboard_mode: ClipboardMode,
    /// Automatic file/holder pull threshold in MiB; zero sends all files to
    /// the explicit confirmation tier.
    #[serde(default = "default_clipboard_auto_file_mib")]
    pub clipboard_auto_file_mib: u32,
    /// Maximum single-transfer file or folder size in MiB.
    #[serde(default = "default_clipboard_max_file_mib")]
    pub clipboard_max_file_mib: u32,
}

pub(crate) const SETTINGS_FILE: &str = "settings.toml";
const MAX_BLOCKED_SHORTCUTS: usize = 64;
const MAX_SHORTCUT_LEN: usize = 64;

pub use limina_proto::{NEW_NETWORK_NAME, UNNAMED_DEVICE_NAME};

fn default_pointer_scale() -> f64 {
    1.0
}

pub const DEFAULT_EDGE_SUPPRESS_SHORTCUT: &str = "LCtrl+LAlt+LShift+Pause";

/// One-time config migration for the pre-side-specific modifier names.
pub fn normalize_legacy_shortcut(input: &str) -> String {
    input
        .split('+')
        .map(|part| {
            let trimmed = part.trim();
            match trimmed.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "leftctrl" | "leftcontrol" => "LCtrl",
                "alt" | "option" | "leftalt" => "LAlt",
                "shift" | "leftshift" => "LShift",
                "super" | "meta" | "win" | "command" | "cmd" | "leftmeta" | "leftsuper" => "LSuper",
                "rctrl" | "rightctrl" | "rightcontrol" => "RCtrl",
                "rshift" | "rightshift" => "RShift",
                "ralt" | "rightalt" => "RAlt",
                "rsuper" | "rightmeta" | "rightsuper" => "RSuper",
                _ => trimmed,
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn action_hotkey_key_codes(input: &str) -> Option<Vec<u16>> {
    let mut keys = Vec::new();
    for part in input.split('+') {
        keys.push(limina_proto::keymap::evdev_from_name(part.trim())?);
    }
    Some(keys)
}

fn action_hotkey_identity(input: &str) -> Option<Vec<u16>> {
    let mut keys = action_hotkey_key_codes(input)?;
    keys.sort_unstable();
    Some(keys)
}

/// Default corner deadzone. Covers the usual 24–32 px window controls and
/// taskbar corner target without making edges feel sticky.
pub const DEFAULT_CORNER_DEADZONE_PX: u16 = 28;

/// User-facing push-through barrier levels. The UI exposes names only; these
/// are the internal distances the daemon measures.
pub const EDGE_PUSH_OFF_PX: u16 = 0;
pub const EDGE_PUSH_MEDIUM_PX: u16 = 60;
pub const EDGE_PUSH_STRONG_PX: u16 = 120;
pub const DEFAULT_EDGE_PUSH_PX: u16 = EDGE_PUSH_MEDIUM_PX;
pub const EDGE_PUSH_LEVELS: [u16; 3] = [EDGE_PUSH_OFF_PX, EDGE_PUSH_MEDIUM_PX, EDGE_PUSH_STRONG_PX];

/// Named combinations of the three edge-feel controls. These are computed
/// from the existing fields so old settings files need no schema change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeFeelPreset {
    Responsive,
    Standard,
    AntiMisclick,
    Custom,
}

pub const EDGE_FEEL_RESPONSIVE: (u16, u64, u16) = (0, 0, 16);
pub const EDGE_FEEL_STANDARD: (u16, u64, u16) = (60, 0, 28);
pub const EDGE_FEEL_ANTI_MISCLICK: (u16, u64, u16) = (120, 120, 48);

pub fn edge_feel_preset(
    edge_push_px: u16,
    edge_dwell_ms: u64,
    corner_deadzone_px: u16,
) -> EdgeFeelPreset {
    match (edge_push_px, edge_dwell_ms, corner_deadzone_px) {
        EDGE_FEEL_RESPONSIVE => EdgeFeelPreset::Responsive,
        EDGE_FEEL_STANDARD => EdgeFeelPreset::Standard,
        EDGE_FEEL_ANTI_MISCLICK => EdgeFeelPreset::AntiMisclick,
        _ => EdgeFeelPreset::Custom,
    }
}

pub const fn edge_feel_preset_values(preset: EdgeFeelPreset) -> Option<(u16, u64, u16)> {
    match preset {
        EdgeFeelPreset::Responsive => Some(EDGE_FEEL_RESPONSIVE),
        EdgeFeelPreset::Standard => Some(EDGE_FEEL_STANDARD),
        EdgeFeelPreset::AntiMisclick => Some(EDGE_FEEL_ANTI_MISCLICK),
        EdgeFeelPreset::Custom => None,
    }
}

pub const fn edge_feel_preset_name(preset: EdgeFeelPreset) -> &'static str {
    match preset {
        EdgeFeelPreset::Responsive => "responsive",
        EdgeFeelPreset::Standard => "standard",
        EdgeFeelPreset::AntiMisclick => "anti_misclick",
        EdgeFeelPreset::Custom => "custom",
    }
}

pub fn parse_edge_feel_preset(name: &str) -> Option<EdgeFeelPreset> {
    match name.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "responsive" => Some(EdgeFeelPreset::Responsive),
        "standard" => Some(EdgeFeelPreset::Standard),
        "anti_misclick" => Some(EdgeFeelPreset::AntiMisclick),
        _ => None,
    }
}

/// Stable machine name for one barrier level.
pub const fn edge_push_level_name(px: u16) -> Option<&'static str> {
    match px {
        EDGE_PUSH_OFF_PX => Some("off"),
        EDGE_PUSH_MEDIUM_PX => Some("medium"),
        EDGE_PUSH_STRONG_PX => Some("strong"),
        _ => None,
    }
}

/// Parse the three user-facing barrier level names.
pub fn edge_push_level_px(level: &str) -> Option<u16> {
    match level.trim().to_ascii_lowercase().as_str() {
        "off" => Some(EDGE_PUSH_OFF_PX),
        "medium" => Some(EDGE_PUSH_MEDIUM_PX),
        "strong" => Some(EDGE_PUSH_STRONG_PX),
        _ => None,
    }
}

fn default_corner_deadzone_px() -> u16 {
    DEFAULT_CORNER_DEADZONE_PX
}

fn default_edge_push_px() -> u16 {
    DEFAULT_EDGE_PUSH_PX
}

fn default_edge_suppress_shortcut() -> String {
    DEFAULT_EDGE_SUPPRESS_SHORTCUT.to_owned()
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

fn default_clipboard_auto_file_mib() -> u32 {
    CLIPBOARD_AUTO_FILE_MIB_DEFAULT
}

fn default_prevent_sleep_while_active() -> bool {
    true
}

fn default_capture_linux_touchpad() -> bool {
    true
}

fn default_shake_to_locate() -> bool {
    true
}

fn default_clipboard_max_file_mib() -> u32 {
    CLIPBOARD_MAX_FILE_MIB_DEFAULT
}

impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            blocked_shortcuts: Vec::new(),
            corner_deadzone_px: DEFAULT_CORNER_DEADZONE_PX,
            edge_dwell_ms: 0,
            edge_push_px: DEFAULT_EDGE_PUSH_PX,
            pointer_scale: default_pointer_scale(),
            peer_pointer_scales: BTreeMap::new(),
            peer_scroll_scales: BTreeMap::new(),
            peer_natural_scroll: BTreeMap::new(),
            edge_suppress_shortcut: default_edge_suppress_shortcut(),
            action_hotkeys: Vec::new(),
            device_name: None,
            remote_unlock: false,
            allow_admin_windows: false,
            visual_cues: false,
            shake_to_locate: true,
            remote_sas: false,
            emergency_shortcut: String::new(),
            emergency_single_key: false,
            emergency_hold_ms: default_emergency_hold_ms(),
            emergency_double_tap_ms: default_emergency_double_tap_ms(),
            emergency_allow_inactive: false,
            emergency_trigger_mode: EmergencyTriggerMode::Press,
            emergency_tap_count: default_emergency_tap_count(),
            watchdog_enabled: default_watchdog_enabled(),
            watchdog_timeout_ms: default_watchdog_timeout_ms(),
            watchdog_threshold: default_watchdog_threshold(),
            conflict_cooldown_ms: 1500,
            conflict_pointer_preempts: false,
            prevent_sleep_while_active: true,
            pause_edge_while_modifier_held: false,
            ignore_third_party_injected_input: false,
            capture_linux_touchpad: true,
            conflict_mode: ConflictMode::LocalExclusive,
            clipboard_mode: ClipboardMode::All,
            clipboard_auto_file_mib: default_clipboard_auto_file_mib(),
            clipboard_max_file_mib: default_clipboard_max_file_mib(),
        }
    }
}

fn valid_peer_key(peer: &str) -> bool {
    peer.len() == 32
        && peer
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl LocalSettings {
    fn migrate_legacy_shortcuts(&mut self) -> bool {
        let mut changed = false;
        let mut migrate = |value: &mut String| {
            let normalized = normalize_legacy_shortcut(value);
            if normalized != *value {
                *value = normalized;
                changed = true;
            }
        };
        migrate(&mut self.edge_suppress_shortcut);
        migrate(&mut self.emergency_shortcut);
        for shortcut in &mut self.blocked_shortcuts {
            migrate(shortcut);
        }
        for binding in &mut self.action_hotkeys {
            migrate(&mut binding.shortcut);
        }
        if self.normalize_peer_keys() {
            changed = true;
        }
        changed
    }

    fn normalize_peer_keys(&mut self) -> bool {
        let mut changed = false;
        let peer_pointer_scales = self
            .peer_pointer_scales
            .iter()
            .map(|(peer, milli)| (peer.to_ascii_lowercase(), *milli))
            .collect();
        if peer_pointer_scales != self.peer_pointer_scales {
            self.peer_pointer_scales = peer_pointer_scales;
            changed = true;
        }
        let peer_scroll_scales = self
            .peer_scroll_scales
            .iter()
            .map(|(peer, milli)| (peer.to_ascii_lowercase(), *milli))
            .collect();
        if peer_scroll_scales != self.peer_scroll_scales {
            self.peer_scroll_scales = peer_scroll_scales;
            changed = true;
        }
        let peer_natural_scroll = self
            .peer_natural_scroll
            .iter()
            .map(|(peer, invert)| (peer.to_ascii_lowercase(), *invert))
            .collect();
        if peer_natural_scroll != self.peer_natural_scroll {
            self.peer_natural_scroll = peer_natural_scroll;
            changed = true;
        }
        changed
    }

    pub fn effective_edge_suppress_shortcut(&self) -> String {
        let shortcut = self.edge_suppress_shortcut.trim();
        if shortcut.is_empty() {
            DEFAULT_EDGE_SUPPRESS_SHORTCUT.to_owned()
        } else {
            shortcut.to_owned()
        }
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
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
        let mut settings: Self = parse_config_toml(path, &text)?;
        let migrated = settings.migrate_legacy_shortcuts();
        settings.validate()?;
        if migrated {
            let mut encoded = encode_config_toml(path, &settings)?;
            encoded = format!("schema_version = {CONFIG_SCHEMA_VERSION}\n{encoded}");
            write_private(path, encoded.as_bytes())?;
        }
        Ok(settings)
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), ConfigError> {
        let path = path.as_ref();
        let mut normalized = self.clone();
        normalized.normalize_peer_keys();
        normalized.validate()?;
        let mut text = encode_config_toml(path, &normalized)?;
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
        for (peer, milli) in &self.peer_pointer_scales {
            if !valid_peer_key(peer) {
                return Err(ConfigError::InvalidSettings(
                    "peer_pointer_scales keys must be 32 lowercase hex characters".to_owned(),
                ));
            }
            if !(200..=5000).contains(milli) {
                return Err(ConfigError::InvalidSettings(
                    "peer_pointer_scales values must be 200..=5000".to_owned(),
                ));
            }
        }
        for (peer, milli) in &self.peer_scroll_scales {
            if !valid_peer_key(peer) {
                return Err(ConfigError::InvalidSettings(
                    "peer_scroll_scales keys must be 32 lowercase hex characters".to_owned(),
                ));
            }
            if !(200..=5000).contains(milli) {
                return Err(ConfigError::InvalidSettings(
                    "peer_scroll_scales values must be 200..=5000".to_owned(),
                ));
            }
        }
        for peer in self.peer_natural_scroll.keys() {
            if !valid_peer_key(peer) {
                return Err(ConfigError::InvalidSettings(
                    "peer_natural_scroll keys must be 32 lowercase hex characters".to_owned(),
                ));
            }
        }
        if self.edge_dwell_ms > 5000 {
            return Err(ConfigError::InvalidSettings(
                "edge_dwell_ms must be <= 5000".to_owned(),
            ));
        }
        if !EDGE_PUSH_LEVELS.contains(&self.edge_push_px) {
            return Err(ConfigError::InvalidSettings(
                "edge_push_px must be one of 0 (off), 60 (medium), or 120 (strong)".to_owned(),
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
        if self.action_hotkeys.len() > MAX_ACTION_HOTKEYS {
            return Err(ConfigError::InvalidSettings(format!(
                "at most {MAX_ACTION_HOTKEYS} action hotkeys are allowed"
            )));
        }
        let mut seen_chords: Vec<String> = Vec::with_capacity(self.action_hotkeys.len());
        let mut seen_actions: Vec<&HotkeyAction> = Vec::with_capacity(self.action_hotkeys.len());
        for binding in &self.action_hotkeys {
            let shortcut = binding.shortcut.trim();
            if shortcut.is_empty() || shortcut.len() > 128 || shortcut.chars().any(char::is_control)
            {
                return Err(ConfigError::InvalidSettings(
                    "action hotkey shortcut must be 1..=128 visible characters".to_owned(),
                ));
            }
            if let HotkeyAction::JumpPeer { peer_id } = &binding.action
                && (peer_id.len() != 32 || !peer_id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            {
                return Err(ConfigError::InvalidSettings(
                    "action hotkey jump_peer peer_id must be 32 hex characters".to_owned(),
                ));
            }
            if let Some(keys) = action_hotkey_key_codes(shortcut)
                && keys
                    .iter()
                    .all(|code| matches!(*code, 29 | 42 | 54 | 56 | 97 | 100 | 125 | 126))
            {
                return Err(ConfigError::InvalidSettings(
                    "action hotkey must include a non-modifier key".to_owned(),
                ));
            }
            let normalized = action_hotkey_identity(shortcut)
                .map(|keys| format!("keys:{keys:?}"))
                .unwrap_or_else(|| format!("text:{}", shortcut.to_ascii_lowercase()));
            if seen_chords.contains(&normalized) {
                return Err(ConfigError::InvalidSettings(
                    "action hotkey shortcuts must be unique".to_owned(),
                ));
            }
            if seen_actions
                .iter()
                .any(|existing| existing.same_action(&binding.action))
            {
                return Err(ConfigError::InvalidSettings(
                    "action hotkey actions must be unique".to_owned(),
                ));
            }
            seen_chords.push(normalized);
            seen_actions.push(&binding.action);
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
        if self.clipboard_auto_file_mib > CLIPBOARD_AUTO_FILE_MIB_MAX {
            return Err(ConfigError::InvalidSettings(
                "clipboard_auto_file_mib must be <= 512".to_owned(),
            ));
        }
        if !(CLIPBOARD_MAX_FILE_MIB_MIN..=CLIPBOARD_MAX_FILE_MIB_LIMIT)
            .contains(&self.clipboard_max_file_mib)
        {
            return Err(ConfigError::InvalidSettings(
                "clipboard_max_file_mib must be 16..=16384".to_owned(),
            ));
        }
        if self.clipboard_auto_file_mib > self.clipboard_max_file_mib {
            return Err(ConfigError::InvalidSettings(
                "clipboard_auto_file_mib must be <= clipboard_max_file_mib".to_owned(),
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
    fn missing_edge_fields_migrate_and_explicit_values_survive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");

        std::fs::write(&path, "schema_version = 2\n").expect("write blank settings");
        let migrated = LocalSettings::load(&path).expect("load migrated");
        assert_eq!(migrated.corner_deadzone_px, DEFAULT_CORNER_DEADZONE_PX);
        assert_eq!(migrated.corner_deadzone_px, 28);
        assert_eq!(migrated.edge_push_px, 60);

        std::fs::write(
            &path,
            "schema_version = 2\ncorner_deadzone_px = 0\nedge_push_px = 120\n",
        )
        .expect("write explicit settings");
        let explicit = LocalSettings::load(&path).expect("load explicit");
        assert_eq!(explicit.corner_deadzone_px, 0);
        assert_eq!(explicit.edge_push_px, EDGE_PUSH_STRONG_PX);

        std::fs::write(&path, "schema_version = 2\nedge_push_px = 61\n")
            .expect("write invalid push level");
        assert!(LocalSettings::load(&path).is_err());
    }

    #[test]
    fn edge_feel_presets_map_and_recognize_custom_values() {
        assert_eq!(
            edge_feel_preset_values(EdgeFeelPreset::Responsive),
            Some(EDGE_FEEL_RESPONSIVE)
        );
        assert_eq!(
            edge_feel_preset_values(EdgeFeelPreset::Standard),
            Some(EDGE_FEEL_STANDARD)
        );
        assert_eq!(
            edge_feel_preset_values(EdgeFeelPreset::AntiMisclick),
            Some(EDGE_FEEL_ANTI_MISCLICK)
        );
        assert_eq!(edge_feel_preset_values(EdgeFeelPreset::Custom), None);
        assert_eq!(edge_feel_preset(60, 0, 28), EdgeFeelPreset::Standard);
        assert_eq!(edge_feel_preset(61, 0, 28), EdgeFeelPreset::Custom);
        for preset in [
            EdgeFeelPreset::Responsive,
            EdgeFeelPreset::Standard,
            EdgeFeelPreset::AntiMisclick,
        ] {
            let name = edge_feel_preset_name(preset);
            assert_eq!(parse_edge_feel_preset(name), Some(preset));
        }
        assert_eq!(parse_edge_feel_preset("custom"), None);
        let defaults = LocalSettings::default();
        assert!(defaults.prevent_sleep_while_active);
        assert!(!defaults.pause_edge_while_modifier_held);
    }

    #[test]
    fn edge_push_levels_round_trip_names() {
        for (px, name) in [
            (EDGE_PUSH_OFF_PX, "off"),
            (EDGE_PUSH_MEDIUM_PX, "medium"),
            (EDGE_PUSH_STRONG_PX, "strong"),
        ] {
            assert_eq!(edge_push_level_name(px), Some(name));
            assert_eq!(edge_push_level_px(name), Some(px));
        }
        assert_eq!(edge_push_level_name(EDGE_PUSH_MEDIUM_PX + 1), None);
        assert_eq!(edge_push_level_px("Medium"), Some(60));
        assert_eq!(edge_push_level_px("MAX"), None);
    }

    #[test]
    fn action_hotkeys_default_empty_and_validate_structure() {
        let defaults = LocalSettings::default();
        assert!(defaults.action_hotkeys.is_empty());
        let mut settings = LocalSettings::default();
        settings.action_hotkeys.push(ActionHotkeyBinding {
            shortcut: "MouseBack".to_owned(),
            action: HotkeyAction::ToggleGameMode,
        });
        settings.validate().expect("valid binding");

        let mut duplicate = settings.clone();
        duplicate.action_hotkeys.push(ActionHotkeyBinding {
            shortcut: "mouseback".to_owned(),
            action: HotkeyAction::NextPeer,
        });
        assert!(duplicate.validate().is_err());

        let mut same_action = settings.clone();
        same_action.action_hotkeys.push(ActionHotkeyBinding {
            shortcut: "MouseForward".to_owned(),
            action: HotkeyAction::ToggleGameMode,
        });
        assert!(same_action.validate().is_err());

        let mut bad_peer = LocalSettings::default();
        bad_peer.action_hotkeys.push(ActionHotkeyBinding {
            shortcut: "F8".to_owned(),
            action: HotkeyAction::JumpPeer {
                peer_id: "not-a-peer".to_owned(),
            },
        });
        assert!(bad_peer.validate().is_err());

        let too_many = LocalSettings {
            action_hotkeys: (0..=MAX_ACTION_HOTKEYS)
                .map(|index| ActionHotkeyBinding {
                    shortcut: format!("F{}", index + 1),
                    action: HotkeyAction::JumpPeer {
                        peer_id: format!("{index:032x}"),
                    },
                })
                .collect(),
            ..LocalSettings::default()
        };
        assert!(too_many.validate().is_err());

        let mut persisted = LocalSettings::default();
        persisted.action_hotkeys.push(ActionHotkeyBinding {
            shortcut: "MouseBack".to_owned(),
            action: HotkeyAction::ToggleGameMode,
        });
        persisted.action_hotkeys.push(ActionHotkeyBinding {
            shortcut: "F8".to_owned(),
            action: HotkeyAction::JumpPeer {
                peer_id: "0a".repeat(16),
            },
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        persisted.save(&path).expect("save action hotkeys");
        assert_eq!(
            LocalSettings::load(&path).expect("load action hotkeys"),
            persisted
        );
    }

    #[test]
    fn legacy_action_hotkeys_migrate_and_reject_canonical_aliases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let settings = LocalSettings {
            action_hotkeys: vec![ActionHotkeyBinding {
                shortcut: "Ctrl+MouseBack".to_owned(),
                action: HotkeyAction::ToggleGameMode,
            }],
            ..LocalSettings::default()
        };
        settings.save(&path).expect("save legacy action hotkey");
        let migrated = LocalSettings::load(&path).expect("migrate legacy action hotkey");
        assert_eq!(migrated.action_hotkeys[0].shortcut, "LCtrl+MouseBack");
        let rewritten = std::fs::read_to_string(&path).expect("rewritten settings");
        assert!(rewritten.contains("LCtrl+MouseBack"), "{rewritten}");

        let aliases = LocalSettings {
            action_hotkeys: vec![
                ActionHotkeyBinding {
                    shortcut: "Ctrl+MouseBack".to_owned(),
                    action: HotkeyAction::ToggleGameMode,
                },
                ActionHotkeyBinding {
                    shortcut: "MouseBack+LCtrl".to_owned(),
                    action: HotkeyAction::NextPeer,
                },
            ],
            ..LocalSettings::default()
        };
        assert!(aliases.validate().is_err());
    }

    #[test]
    fn shake_to_locate_defaults_true_migrates_and_persists_false() {
        assert!(LocalSettings::default().shake_to_locate);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 2\n").expect("write old settings");
        let migrated = LocalSettings::load(&path).expect("load old settings");
        assert!(migrated.shake_to_locate);
        let disabled = LocalSettings {
            shake_to_locate: false,
            ..LocalSettings::default()
        };
        disabled.save(&path).expect("save disabled");
        let loaded = LocalSettings::load(&path).expect("load disabled");
        assert!(!loaded.shake_to_locate);
        let saved = std::fs::read_to_string(&path).expect("saved text");
        assert!(saved.contains("shake_to_locate = false"));
    }

    #[test]
    fn capture_linux_touchpad_defaults_true_and_false_persists() {
        assert!(LocalSettings::default().capture_linux_touchpad);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "schema_version = 2\n").expect("write old settings");
        let migrated = LocalSettings::load(&path).expect("load old settings");
        assert!(
            migrated.capture_linux_touchpad,
            "missing field migrates to enabled and enabled is the default"
        );
        let disabled = LocalSettings {
            capture_linux_touchpad: false,
            ..LocalSettings::default()
        };
        disabled.save(&path).expect("save disabled");
        let loaded = LocalSettings::load(&path).expect("load disabled");
        assert!(!loaded.capture_linux_touchpad);
        let saved = std::fs::read_to_string(&path).expect("saved text");
        assert!(saved.contains("capture_linux_touchpad = false"));
    }

    #[test]
    fn saved_settings_omit_focus_lock_and_transient_suppress_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("saved.toml");
        let settings = LocalSettings {
            edge_suppress_shortcut: "Ctrl+Alt+Shift+F10".to_owned(),
            ..LocalSettings::default()
        };
        settings.save(&path).expect("save");
        let saved = std::fs::read_to_string(&path).expect("saved text");
        assert!(saved.contains("edge_suppress_shortcut"));
        assert!(!saved.contains("edge_suppressed"));
        assert!(!saved.contains("focus_lock"));
    }
}
