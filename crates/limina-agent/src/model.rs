use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_ipc::{Command, PairingInfo, Reply, ReplyCode, SettingsPatch, Status};
use limina_proto::{ActionHotkeyBinding, ClipboardMode, HotkeyAction, MAX_ACTION_HOTKEYS, PeerId};
use tokio::sync::mpsc::UnboundedReceiver;

use limina_input::shortcuts::{
    Shortcut, is_modifier_key, is_safe_single_key, parse_shortcut, shortcuts_conflict,
};

use crate::i18n::{self, Key, t};
use crate::platform::setup::SetupError;

mod control;
mod worker;

pub(crate) use control::RepaintHandle;
use control::*;
pub use worker::worker;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlBackend {
    Service,
    Portable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosePromptCopy {
    pub detail: Key,
    pub secondary: Option<Key>,
}

/// Copy for the close button's "ask" prompt. The close button is the only
/// caller; full quit has its own confirmation.
pub fn close_prompt_copy(can_hide: bool, tray_available: bool) -> ClosePromptCopy {
    let detail = match (can_hide, tray_available) {
        (true, _) => Key::DialogQuitDetail,
        (false, true) => Key::DialogQuitDetailWayland,
        (false, false) => Key::DialogQuitDetailNoTray,
    };
    let secondary = if can_hide {
        Some(Key::DialogTrayDetail)
    } else if tray_available {
        Some(Key::DialogWaylandDetail)
    } else {
        None
    };
    ClosePromptCopy { detail, secondary }
}

/// Apply the local close-button preference, falling back to the prompt when
/// the window cannot actually be hidden.
pub fn close_action(
    behavior: crate::settings::CloseBehavior,
    tray_available: bool,
    native_wayland: bool,
) -> Action {
    use crate::settings::CloseBehavior;
    match behavior {
        CloseBehavior::Hide if tray_available && !native_wayland => Action::Hide,
        CloseBehavior::Hide | CloseBehavior::Ask => Action::RequestQuit,
        CloseBehavior::Quit => Action::RequestExit,
    }
}

/// A lease in either direction means a live cross-screen path. A paired but
/// idle network does not need the full-exit warning.
pub fn has_active_cross_screen_session(status: &Status) -> bool {
    status.outbound.is_some() || !status.inbounds.is_empty()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Status,
    Pairing,
    Layout,
    Networks,
    Settings,
    About,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PairingMode {
    #[default]
    Choose,
    ShowCode,
    JoinDevice,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PairingStage {
    #[default]
    None,
    Connecting,
    Verifying,
    Syncing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingAction {
    Away,
    ResumeNetwork,
    Reconnect,
    Operate(String),
    ReleaseTarget,
    TakeFocus,
}

/// Read-only authoritative daemon snapshot. It is replaced only from an IPC
/// reply or a pushed `StatusSubscribe` update; UI code never edits it.
#[derive(Debug, Clone, Default)]
pub struct ServerState {
    pub status: Status,
}

/// User-managed interaction state and unsaved form drafts. Server updates sync
/// only fields the user has not edited, so in-progress input is never clobbered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiDraftState {
    pub receiver: ReceiverSettings,
    pub device_name_draft: Option<String>,
    pub network_name_draft: Option<String>,
    pub network_name_target: Option<String>,
    pub peer_pinned_address_drafts: BTreeMap<String, String>,
    pub receiver_version: u64,
    pub device_name_version: u64,
    pub network_name_version: u64,
}

impl UiDraftState {
    pub(crate) fn touch_receiver(&mut self) {
        self.receiver_version = self.receiver_version.wrapping_add(1);
    }

    pub(crate) fn touch_device_name(&mut self) {
        self.device_name_version = self.device_name_version.wrapping_add(1);
    }

    pub(crate) fn touch_network_name(&mut self) {
        self.network_name_version = self.network_name_version.wrapping_add(1);
    }

    pub(crate) fn sync_peer_pinned_addresses(&mut self, previous: &Status, fresh: &Status) {
        let mut remove = Vec::new();
        for (peer_id, draft) in &mut self.peer_pinned_address_drafts {
            match status_peer_pinned_address(fresh, peer_id) {
                None => remove.push(peer_id.clone()),
                Some(new_pin) => {
                    let old = status_peer_pinned_address(previous, peer_id)
                        .flatten()
                        .unwrap_or_default();
                    if *draft == old {
                        *draft = new_pin.unwrap_or_default();
                    }
                }
            }
        }
        for peer_id in remove {
            self.peer_pinned_address_drafts.remove(&peer_id);
        }
    }
}

fn status_peer_pinned_address(status: &Status, peer_id: &str) -> Option<Option<String>> {
    let matches = |candidate: &str| candidate.trim().eq_ignore_ascii_case(peer_id.trim());
    if let Some(peer) = status.peers.iter().find(|peer| matches(&peer.peer_id)) {
        return Some(peer.pinned_address.clone());
    }
    status
        .networks
        .iter()
        .flat_map(|network| network.members.iter())
        .find(|peer| matches(&peer.peer_id))
        .map(|peer| peer.pinned_address.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CalibrationDrag {
    Start,
    End,
    Band,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OverlayRestore {
    pub(crate) size: Option<[f32; 2]>,
    pub(crate) position: Option<[f32; 2]>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CalibrationSeamDraft {
    /// Local endpoint range in normalized 0..=1 units along the local edge.
    pub(crate) start: f32,
    pub(crate) end: f32,
    pub(crate) initialized_key: Option<limina_proto::GeometryFingerprint>,
    pub(crate) drag: Option<CalibrationDrag>,
    pub(crate) drag_last: Option<f32>,
    pub(crate) grabbed: Option<CalibrationDrag>,
    pub(crate) grab_origin: Option<[f32; 2]>,
    pub(crate) grab_press_along: Option<f32>,
    pub(crate) just_grabbed: bool,
    /// Next local-side revision to submit.
    pub(crate) local_edit_seq: u64,
    /// Revision the UI is waiting to see reflected in the daemon table.
    pub(crate) pending_local_edit_seq: u64,
    pub(crate) pending_since: Option<Instant>,
    pub(crate) pending_preview: bool,
    pub(crate) last_send: Instant,
    pub(crate) last_sent_range: Option<(u16, u16)>,
}

impl Default for CalibrationSeamDraft {
    fn default() -> Self {
        Self {
            start: 0.0,
            end: 1.0,
            initialized_key: None,
            drag: None,
            drag_last: None,
            grabbed: None,
            grab_origin: None,
            grab_press_along: None,
            just_grabbed: false,
            local_edit_seq: 0,
            pending_local_edit_seq: 0,
            pending_since: None,
            pending_preview: false,
            last_send: Instant::now() - Duration::from_secs(1),
            last_sent_range: None,
        }
    }
}

impl CalibrationSeamDraft {
    pub(crate) fn has_pending_local_edit(&self, now: Instant) -> bool {
        self.pending_local_edit_seq != 0
            && self
                .pending_since
                .is_none_or(|since| now.duration_since(since) < Duration::from_secs(2))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CalibrationUi {
    /// Local editing state keyed by seam, initialized from the authoritative
    /// session table and saved topology calibrations.
    pub(crate) drafts: std::collections::HashMap<limina_layout::SeamKey, CalibrationSeamDraft>,
    pub(crate) session: u64,
    pub(crate) opened_locally: bool,
    pub(crate) gesture_sent: bool,
    pub(crate) cancel_sent_for: u64,
    pub(crate) cancel_sent_at: Option<Instant>,
    pub(crate) open_requested_at: Option<Instant>,
    /// Wayland cannot position independent top-level surfaces, so it keeps
    /// one fullscreen main-window overlay. These fields hold that fallback's
    /// viewport restoration state; Windows/X11 use dedicated per-output
    /// windows and never touch them.
    pub(crate) fallback_applied: bool,
    pub(crate) fallback_target: Option<(u16, i32, i32, u16, u16)>,
    pub(crate) fallback_restore: Option<OverlayRestore>,
    pub(crate) fallback_restore_attempts: u8,
    next_session: u64,
}

impl Default for CalibrationUi {
    fn default() -> Self {
        Self {
            drafts: std::collections::HashMap::new(),
            session: 0,
            opened_locally: false,
            gesture_sent: false,
            cancel_sent_for: 0,
            cancel_sent_at: None,
            open_requested_at: None,
            fallback_applied: false,
            fallback_target: None,
            fallback_restore: None,
            fallback_restore_attempts: 0,
            next_session: session_nonce(),
        }
    }
}

fn session_nonce() -> u64 {
    use std::hash::{BuildHasher, Hash, Hasher};
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(1);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    time.hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    hasher.finish() | 1
}

impl CalibrationUi {
    pub(crate) fn cancel_in_flight(&self, session_id: u64) -> bool {
        self.cancel_sent_for == session_id
            && self
                .cancel_sent_at
                .is_some_and(|sent| sent.elapsed() < Duration::from_secs(2))
    }
}

impl Model {
    pub fn ensure_firewall_status(&mut self) -> bool {
        if self.firewall_status.is_some() {
            return false;
        }
        if self.firewall_probe.is_some() {
            let ready = self
                .firewall_probe
                .as_ref()
                .and_then(|probe| probe.lock().ok().and_then(|mut slot| slot.take()));
            if let Some(status) = ready {
                self.firewall_status = Some(status);
                self.firewall_probe = None;
                return false;
            }
            return true;
        }
        let slot = Arc::new(Mutex::new(None));
        let result = Arc::clone(&slot);
        let listen_port = self.server.status.listen_port;
        std::thread::spawn(move || {
            let status = limina_discovery::firewall::probe(listen_port);
            if let Ok(mut slot) = result.lock() {
                *slot = Some(status);
            }
        });
        self.firewall_probe = Some(slot);
        true
    }

    pub fn firewall_hint_command(&self) -> Option<String> {
        self.firewall_status
            .as_ref()
            .and_then(limina_discovery::firewall::hint_command_for_status)
    }

    pub(crate) fn calibration_active(&self) -> bool {
        self.server
            .status
            .calibration_session
            .as_ref()
            .is_some_and(|session| !self.calibration.cancel_in_flight(session.session_id))
    }
}

impl CalibrationUi {
    /// Reserve a new session id for a locally opened calibration session.
    pub(crate) fn begin(&mut self) -> u64 {
        if self.next_session == 0 {
            self.next_session = 1;
        }
        let session = self.next_session;
        self.next_session = self.next_session.wrapping_add(1);
        self.session = session;
        self.opened_locally = true;
        self.gesture_sent = false;
        self.cancel_sent_for = 0;
        self.cancel_sent_at = None;
        self.open_requested_at = Some(Instant::now());
        self.fallback_applied = false;
        self.fallback_target = None;
        self.fallback_restore = None;
        self.fallback_restore_attempts = 0;
        self.drafts.clear();
        session
    }

    pub(crate) fn draft_mut(&mut self, key: &limina_layout::SeamKey) -> &mut CalibrationSeamDraft {
        self.drafts.entry(key.clone()).or_default()
    }

    pub(crate) fn draft(&self, key: &limina_layout::SeamKey) -> Option<&CalibrationSeamDraft> {
        self.drafts.get(key)
    }

    /// True while any local handle is held or dragged.
    pub(crate) fn any_gesture(&self) -> bool {
        self.drafts
            .values()
            .any(|draft| draft.drag.is_some() || draft.grabbed.is_some())
    }

    pub(crate) fn reset_for_closed_session(&mut self) {
        self.session = 0;
        self.opened_locally = false;
        self.drafts.clear();
        self.gesture_sent = false;
        self.cancel_sent_for = 0;
        self.cancel_sent_at = None;
        self.open_requested_at = None;
    }

    /// Adopt a session opened by any peer, clearing stale interaction state
    /// when the session identity changes.
    pub(crate) fn adopt_session(&mut self, session: u64) {
        self.open_requested_at = None;
        if self.session == session {
            return;
        }
        self.drafts.clear();
        self.session = session;
        self.opened_locally = false;
        self.gesture_sent = false;
        self.cancel_sent_for = 0;
        self.cancel_sent_at = None;
        self.fallback_applied = false;
        self.fallback_target = None;
        self.fallback_restore = None;
        self.fallback_restore_attempts = 0;
    }
}

/// Stable identity of the connection-issue banner contents. A dismissal only
/// suppresses the exact errors it was shown for: changing the timestamp or any
/// diagnostic field makes the banner visible again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerErrorIdentity {
    pub(crate) timestamp_ms: u64,
    pub(crate) code: limina_proto::PeerErrorCode,
    pub(crate) peer_id: Option<String>,
    pub(crate) peer_version: Option<String>,
    pub(crate) local_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncErrorIdentity {
    pub(crate) timestamp_ms: u64,
    pub(crate) code: String,
    pub(crate) peer_id: Option<String>,
    pub(crate) epoch: Option<u64>,
    pub(crate) detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConnectionIssueFingerprint {
    pub(crate) last_peer: Option<PeerErrorIdentity>,
    pub(crate) network_sync: Option<SyncErrorIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DismissedConnectionIssue {
    pub(crate) fingerprint: ConnectionIssueFingerprint,
}

/// Selected role tab in the independent shortcut editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutSettingsTab {
    Emergency,
    Suppress,
    Actions,
    Blocked,
}

#[derive(Debug, Clone)]
pub struct Model {
    pub server: ServerState,
    pub draft: UiDraftState,
    pub visible: bool,
    pub view: View,
    pub pairing: Option<PairingInfo>,
    pub pairing_expired: bool,
    pub pairing_start_pending: bool,
    pub pairing_mode: PairingMode,
    pub pairing_stage: PairingStage,
    pub pairing_auto_address: Option<String>,
    pub pending_action: Option<PendingAction>,
    pub busy: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub address: String,
    pub code: String,
    pub tray_available: bool,
    pub last_pairing_result: Option<String>,
    pub discovered: Vec<limina_discovery::Discovered>,
    pub discovery_busy: bool,
    pub discovery_completed: bool,
    pub link_error: Option<String>,
    pub control_backend: Option<ControlBackend>,
    pub windows_service_installed: bool,
    pub public_network: bool,
    pub confirm: Option<ConfirmKind>,
    pub network_switcher_open: bool,
    pub update_check: crate::update::UpdateCheckState,
    pub auto_resume_pending: bool,
    pub pairing_return: View,
    /// Dismissed commute suggestion signature (active network -> candidate).
    pub commute_hint_dismissed: Option<String>,
    /// Discovery announcements from the latest commute scan.
    pub commute_discovered: Vec<limina_discovery::Discovered>,
    pub commute_scan_at: Option<std::time::Instant>,
    pub diagnostics_open: bool,
    pub firewall_status: Option<limina_discovery::firewall::FirewallStatus>,
    pub firewall_probe: Option<Arc<Mutex<Option<limina_discovery::firewall::FirewallStatus>>>>,
    pub node_log_tail: Option<String>,
    pub node_log_loading: bool,
    pub local_log_tail: Option<String>,
    pub local_log_loading: bool,
    pub local_log_loaded: bool,
    pub close_request: bool,
    pub quit_confirm: bool,
    pub shortcut_capture: Option<ShortcutCapture>,
    pub emergency_capture: Option<ShortcutCapture>,
    /// Explicit shortcut-recording switch. Only while true does the native
    /// winit keyboard path enqueue raw physical key events.
    pub shortcut_recording: bool,
    /// True while a text edit owns the keyboard; raw recording pauses so
    /// filter/copy/paste input is never swallowed.
    pub shortcut_text_focused: bool,
    /// Lossless raw physical key queue consumed by the virtual keyboard.
    pub raw_shortcut_events: Vec<(String, bool)>,
    /// True while the shell owns a separate fixed-size shortcut editor
    /// window; the main modal then avoids painting a duplicate editor.
    pub shortcut_child_active: bool,
    /// True while the independent shortcut editor session is open. The shell
    /// creates its dedicated window whenever the display is large enough,
    /// otherwise the main window renders the fallback editor.
    pub shortcuts_window_open: bool,
    /// Selected role tab of the shortcut editor.
    pub shortcuts_tab: ShortcutSettingsTab,
    /// Receiver shortcut draft snapshot restored when the editor is cancelled.
    pub shortcut_snapshot: Option<ReceiverSettings>,
    /// Selected ignored-shortcut row while the Blocked tab is active.
    pub shortcut_blocked_row: Option<usize>,
    /// Whether the shell can host the independent shortcut window on the
    /// current display. The UI falls back to a modal/compact editor when false.
    pub shortcut_window_available: bool,
    /// Shortcut draft captured when the virtual keyboard opens; Cancel or a
    /// tab switch restores it, Confirm discards it.
    pub(crate) shortcut_edit_backup: Option<ReceiverSettings>,
    pub topology_reset_generation: u64,
    pub topology_reset_network: Option<String>,
    pub topology_reset_revision: Option<u64>,
    /// Last normal (non-overlay) window size in logical points. The
    /// calibration overlay temporarily resizes the same native window.
    pub normal_window_size: [f32; 2],
    pub(crate) calibration: CalibrationUi,
    /// Dismissed connection-issue banner. The error snapshots stay in
    /// `server.status` for diagnostics; only the banner is suppressed.
    pub(crate) dismissed_connection_issue: Option<DismissedConnectionIssue>,
}

pub(crate) fn pretty_key(name: &str) -> String {
    let lower = name.trim().to_ascii_lowercase();
    let super_modifier = |left: bool| {
        let prefix = if left { "L" } else { "R" };
        if cfg!(windows) {
            format!("{prefix}Win")
        } else {
            format!("{prefix}Super")
        }
    };
    match lower.as_str() {
        "ctrl" | "control" | "lctrl" | "leftctrl" | "leftcontrol" => "LCtrl".to_owned(),
        "rctrl" | "rightctrl" | "rightcontrol" => "RCtrl".to_owned(),
        "shift" | "lshift" | "leftshift" => "LShift".to_owned(),
        "rshift" | "rightshift" => "RShift".to_owned(),
        "alt" | "option" | "lalt" | "leftalt" => "LAlt".to_owned(),
        "ralt" | "rightalt" => "RAlt".to_owned(),
        "super" | "meta" | "leftmeta" | "leftsuper" | "command" | "cmd" | "win" | "lsuper"
        | "lwin" => super_modifier(true),
        "rsuper" | "rightmeta" | "rightsuper" | "rwin" => super_modifier(false),
        "leftbrace" | "[" => "[".to_owned(),
        "rightbrace" | "]" => "]".to_owned(),
        "backslash" | "\\" => "\\".to_owned(),
        "semicolon" | ";" => ";".to_owned(),
        "apostrophe" | "'" => "'".to_owned(),
        "grave" | "backtick" | "`" => "`".to_owned(),
        "comma" | "," => ",".to_owned(),
        "period" | "dot" | "." => ".".to_owned(),
        "slash" | "/" => "/".to_owned(),
        "minus" => "-".to_owned(),
        "equal" => "=".to_owned(),
        "space" => "Space".to_owned(),
        "esc" | "escape" => "Esc".to_owned(),
        "enter" | "return" => "Enter".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "tab" => "Tab".to_owned(),
        "delete" | "del" => "Delete".to_owned(),
        "insert" | "ins" => "Insert".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" | "pgup" => "PageUp".to_owned(),
        "pagedown" | "pgdn" => "PageDown".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        "capslock" | "caps" => "Caps".to_owned(),
        "printscreen" | "print" | "sysrq" => "PrtSc".to_owned(),
        "scrolllock" => "ScrLk".to_owned(),
        "numlock" => "NumLk".to_owned(),
        "pause" => "Pause".to_owned(),
        "menu" => "Menu".to_owned(),
        "kp0" => "Num 0".to_owned(),
        "kp1" => "Num 1".to_owned(),
        "kp2" => "Num 2".to_owned(),
        "kp3" => "Num 3".to_owned(),
        "kp4" => "Num 4".to_owned(),
        "kp5" => "Num 5".to_owned(),
        "kp6" => "Num 6".to_owned(),
        "kp7" => "Num 7".to_owned(),
        "kp8" => "Num 8".to_owned(),
        "kp9" => "Num 9".to_owned(),
        "kpasterisk" => "Num *".to_owned(),
        "kpslash" => "Num /".to_owned(),
        "kpminus" => "Num -".to_owned(),
        "kpplus" => "Num +".to_owned(),
        "kpdot" => "Num .".to_owned(),
        "kpenter" => "Num Enter".to_owned(),
        "kpequal" => "Num =".to_owned(),
        "mute" => "Mute".to_owned(),
        "volumedown" => "Vol-".to_owned(),
        "volumeup" => "Vol+".to_owned(),
        "playpause" => "Play/Pause".to_owned(),
        "prevsong" | "previoustrack" => "Prev".to_owned(),
        "nextsong" | "nexttrack" => "Next".to_owned(),
        "stopcd" => "Stop".to_owned(),
        "mouseback" => "Mouse Back".to_owned(),
        "mouseforward" => "Mouse Forward".to_owned(),
        "102nd" | "iso102" => "<>".to_owned(),
        other if other.chars().count() == 1 => other.to_ascii_uppercase(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

/// Raw shortcut used by the daemon for the effective emergency gesture.
pub fn effective_emergency_shortcut_input(status: &Status) -> String {
    let configured = status.emergency_shortcut.trim();
    if !configured.is_empty() {
        configured.to_owned()
    } else if status.emergency_single_key {
        "F12".to_owned()
    } else {
        "LCtrl+LAlt+LShift+F12".to_owned()
    }
}

pub const DEFAULT_EDGE_SUPPRESS_SHORTCUT: &str = "LCtrl+LAlt+LShift+Pause";

pub fn effective_edge_suppress_shortcut(status: &Status) -> String {
    let configured = status.edge_suppress_shortcut.trim();
    if configured.is_empty() {
        DEFAULT_EDGE_SUPPRESS_SHORTCUT.to_owned()
    } else {
        configured.to_owned()
    }
}

pub fn edge_suppress_shortcut_label(status: &Status) -> String {
    effective_edge_suppress_shortcut(status)
        .split('+')
        .map(|part| pretty_key(part.trim()))
        .collect::<Vec<_>>()
        .join(" + ")
}

pub fn action_hotkey_label(action: &HotkeyAction, names: &DeviceDirectory) -> String {
    match action {
        HotkeyAction::JumpPeer { peer_id } => i18n::format(
            Key::SettingsActionJumpPeer,
            &[("device", &names.label(peer_id))],
        ),
        HotkeyAction::NextPeer => t(Key::SettingsActionNextPeer).to_owned(),
        HotkeyAction::ReturnHome => t(Key::SettingsActionReturnHome).to_owned(),
        HotkeyAction::ToggleEdgeSuppress => t(Key::SettingsActionToggleEdgeSuppress).to_owned(),
        HotkeyAction::ToggleCapture => t(Key::SettingsActionToggleCapture).to_owned(),
        HotkeyAction::ToggleGameMode => t(Key::SettingsActionToggleGameMode).to_owned(),
    }
}

pub fn emergency_shortcut_label(status: &Status) -> String {
    effective_emergency_shortcut_input(status)
        .split('+')
        .map(|part| pretty_key(part.trim()))
        .collect::<Vec<_>>()
        .join(" + ")
}

pub fn effective_emergency_trigger_mode(status: &Status) -> &'static str {
    match status.emergency_trigger_mode.as_str() {
        "hold" => "hold",
        "multi_tap" => "multi_tap",
        _ => "press",
    }
}

pub fn emergency_trigger_label(status: &Status) -> String {
    let mode = effective_emergency_trigger_mode(status);
    let label = match mode {
        "hold" => i18n::format(
            Key::StatusEmergencyTriggerHold,
            &[("ms", &status.emergency_hold_ms.to_string())],
        ),
        "multi_tap" => {
            let taps = if status.emergency_tap_count == 0 {
                2
            } else {
                status.emergency_tap_count
            };
            i18n::format(
                Key::StatusEmergencyTriggerMultiTap,
                &[
                    ("taps", &taps.to_string()),
                    ("ms", &status.emergency_double_tap_ms.to_string()),
                ],
            )
        }
        _ => t(Key::StatusEmergencyTriggerPress).to_owned(),
    };
    if status.emergency_allow_inactive {
        format!("{label} · {}", t(Key::StatusEmergencyInactiveAllowed))
    } else {
        label
    }
}

pub fn emergency_summary_label(status: &Status) -> String {
    format!(
        "{} · {}",
        emergency_shortcut_label(status),
        emergency_trigger_label(status)
    )
}

pub fn effective_conflict_mode(status: &Status) -> &'static str {
    if status.conflict_mode.trim().eq_ignore_ascii_case("blend") {
        "blend"
    } else {
        "exclusive"
    }
}

pub fn conflict_mode_label(status: &Status) -> &'static str {
    if effective_conflict_mode(status) == "blend" {
        t(Key::StatusConflictBlend)
    } else {
        t(Key::StatusConflictExclusive)
    }
}

fn watchdog_action_label(action: &str) -> String {
    let key = match action {
        "focus ping-pong" => Key::StatusWatchdogActionPingPong,
        "focus owner disconnected" => Key::StatusWatchdogActionDisconnected,
        "focus owner unreachable" => Key::StatusWatchdogActionUnreachable,
        "input ack timeout" => Key::StatusWatchdogActionAckTimeout,
        "input lease ack timeout" => Key::StatusWatchdogActionLeaseAckTimeout,
        "input handoff timeout" => Key::StatusWatchdogActionHandoffTimeout,
        "input lease expired" => Key::StatusWatchdogActionLeaseExpired,
        _ => Key::StatusWatchdogActionOther,
    };
    t(key).to_owned()
}

pub fn watchdog_summary_label(status: &Status) -> String {
    let state = if status.watchdog_enabled {
        t(Key::StatusWatchdogOn)
    } else {
        t(Key::StatusWatchdogOff)
    };
    let action = status.watchdog_last_action.trim();
    if action.is_empty() {
        state.to_owned()
    } else {
        format!(
            "{state} · {}",
            i18n::format(
                Key::StatusWatchdogLast,
                &[("action", &watchdog_action_label(action))]
            )
        )
    }
}

pub fn input_policy_summary_label(status: &Status) -> String {
    format!(
        "{} · {}",
        conflict_mode_label(status),
        watchdog_summary_label(status)
    )
}

pub fn shortcut_is_single_key(chord: &str) -> bool {
    parse_shortcut(chord.trim())
        .map(|shortcut| shortcut.keys.len() == 1)
        .unwrap_or(false)
}

/// One editable action shortcut row in the shortcut editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionHotkeyRow {
    pub shortcut: ShortcutRow,
    pub action: HotkeyAction,
}

/// Editable copy of the receiver-local preferences shown in Settings.
/// The daemon's status is authoritative, but the periodic refresh must not
/// overwrite a value while it is being edited, so the view works on this
/// buffer and the worker re-syncs it after updates settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverSettings {
    pub blocked_shortcuts: Vec<ShortcutRow>,
    pub action_hotkeys: Vec<ActionHotkeyRow>,
    pub emergency_shortcut: ShortcutRow,
    pub edge_suppress_shortcut: ShortcutRow,
    pub emergency_single_key: bool,
    pub emergency_trigger_mode: String,
    pub emergency_tap_count: u32,
    pub emergency_hold_ms: u64,
    pub emergency_double_tap_ms: u64,
    pub emergency_allow_inactive: bool,
    pub corner_deadzone_px: u16,
    pub edge_dwell_ms: u64,
    pub edge_push_px: u16,
    pub pause_edge_while_modifier_held: bool,
    pub ignore_third_party_injected_input: bool,
    pub capture_linux_touchpad: bool,
    pub pointer_scale_milli: u16,
    pub peer_pointer_scales: std::collections::BTreeMap<String, u16>,
    pub peer_scroll_scales: std::collections::BTreeMap<String, u16>,
    pub peer_natural_scroll: std::collections::BTreeMap<String, bool>,
    pub allow_admin_windows: bool,
    pub visual_cues: bool,
    pub shake_to_locate: bool,
    pub remote_unlock: bool,
    pub clipboard_mode: ClipboardMode,
    pub conflict_mode: String,
    pub conflict_cooldown_ms: u64,
    pub conflict_pointer_preempts: bool,
    pub watchdog_enabled: bool,
    pub watchdog_timeout_ms: u64,
    pub watchdog_threshold: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutRow {
    pub slots: Vec<String>,
}

impl Default for ShortcutRow {
    fn default() -> Self {
        Self {
            slots: vec![String::new()],
        }
    }
}

impl ShortcutRow {
    pub fn from_chord(text: &str) -> Self {
        let slots: Vec<String> = text.split('+').map(|part| part.trim().to_owned()).collect();
        if slots.is_empty() {
            Self::default()
        } else {
            Self { slots }
        }
    }

    fn effective_slots(&self) -> Vec<&str> {
        let end = self
            .slots
            .iter()
            .rposition(|slot| !slot.trim().is_empty())
            .map_or(0, |index| index + 1);
        self.slots[..end].iter().map(|slot| slot.trim()).collect()
    }

    pub fn chord(&self) -> String {
        self.effective_slots().join("+")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutCapture {
    pub row: usize,
    pub slot: usize,
    pub filter: String,
    pub captured: Vec<String>,
}

impl Default for ReceiverSettings {
    fn default() -> Self {
        Self {
            blocked_shortcuts: Vec::new(),
            action_hotkeys: Vec::new(),
            emergency_shortcut: ShortcutRow::from_chord("LCtrl+LAlt+LShift+F12"),
            edge_suppress_shortcut: ShortcutRow::from_chord(DEFAULT_EDGE_SUPPRESS_SHORTCUT),
            emergency_single_key: false,
            emergency_trigger_mode: "press".to_owned(),
            emergency_tap_count: 2,
            emergency_hold_ms: 1200,
            emergency_double_tap_ms: 350,
            emergency_allow_inactive: false,
            corner_deadzone_px: limina_config::DEFAULT_CORNER_DEADZONE_PX,
            edge_dwell_ms: 0,
            edge_push_px: limina_config::DEFAULT_EDGE_PUSH_PX,
            pause_edge_while_modifier_held: false,
            ignore_third_party_injected_input: false,
            capture_linux_touchpad: true,
            pointer_scale_milli: 1000,
            peer_pointer_scales: std::collections::BTreeMap::new(),
            peer_scroll_scales: std::collections::BTreeMap::new(),
            peer_natural_scroll: std::collections::BTreeMap::new(),
            allow_admin_windows: false,
            visual_cues: false,
            shake_to_locate: true,
            remote_unlock: false,
            clipboard_mode: ClipboardMode::All,
            conflict_mode: "exclusive".to_owned(),
            conflict_cooldown_ms: 1500,
            conflict_pointer_preempts: false,
            watchdog_enabled: true,
            watchdog_timeout_ms: 2000,
            watchdog_threshold: 6,
        }
    }
}

impl ReceiverSettings {
    pub(crate) fn from_status(status: &Status) -> Self {
        Self {
            blocked_shortcuts: status
                .blocked_shortcuts
                .iter()
                .map(|shortcut| ShortcutRow::from_chord(shortcut))
                .collect(),
            action_hotkeys: status
                .action_hotkeys
                .iter()
                .map(|binding| ActionHotkeyRow {
                    shortcut: ShortcutRow::from_chord(&binding.shortcut),
                    action: binding.action.clone(),
                })
                .collect(),
            emergency_shortcut: ShortcutRow::from_chord(&effective_emergency_shortcut_input(
                status,
            )),
            edge_suppress_shortcut: ShortcutRow::from_chord(&effective_edge_suppress_shortcut(
                status,
            )),
            emergency_single_key: status.emergency_single_key,
            emergency_trigger_mode: effective_emergency_trigger_mode(status).to_owned(),
            emergency_tap_count: status.emergency_tap_count,
            emergency_hold_ms: status.emergency_hold_ms,
            emergency_double_tap_ms: status.emergency_double_tap_ms,
            emergency_allow_inactive: status.emergency_allow_inactive,
            corner_deadzone_px: status.corner_deadzone_px,
            edge_dwell_ms: status.edge_dwell_ms,
            edge_push_px: status.edge_push_px,
            pause_edge_while_modifier_held: status.pause_edge_while_modifier_held,
            ignore_third_party_injected_input: status.ignore_third_party_injected_input,
            capture_linux_touchpad: status.capture_linux_touchpad,
            pointer_scale_milli: status.pointer_scale_milli,
            peer_pointer_scales: status.peer_pointer_scales.clone(),
            peer_scroll_scales: status.peer_scroll_scales.clone(),
            peer_natural_scroll: status.peer_natural_scroll.clone(),
            allow_admin_windows: status.allow_admin_windows,
            visual_cues: status.visual_cues,
            shake_to_locate: status.shake_to_locate,
            remote_unlock: status.remote_unlock,
            clipboard_mode: status.clipboard_mode,
            conflict_mode: effective_conflict_mode(status).to_owned(),
            conflict_cooldown_ms: status.conflict_cooldown_ms,
            conflict_pointer_preempts: status.conflict_pointer_preempts,
            watchdog_enabled: status.watchdog_enabled,
            watchdog_timeout_ms: if status.watchdog_timeout_ms == 0 {
                2000
            } else {
                status.watchdog_timeout_ms
            },
            watchdog_threshold: if status.watchdog_threshold == 0 {
                6
            } else {
                status.watchdog_threshold
            },
        }
    }

    pub fn emergency_settings_error(&self) -> Option<String> {
        let slots = self.emergency_shortcut.effective_slots();
        if slots.is_empty() || slots.iter().any(|slot| slot.is_empty()) {
            return Some(t(Key::SettingsShortcutIncomplete).to_owned());
        }
        let input = slots.join("+");
        let shortcut = match parse_shortcut(&input) {
            Ok(shortcut) => shortcut,
            Err(err) => {
                return Some(i18n::format(
                    Key::SettingsShortcutInvalid,
                    &[("error", &shortcut_reason_text(err.reason))],
                ));
            }
        };
        if self.emergency_single_key && !shortcut_is_single_key(&input) {
            return Some(t(Key::SettingsEmergencySingleKeyError).to_owned());
        }
        if shortcut.keys.len() == 1 && !is_safe_single_key(&shortcut) {
            return Some(t(Key::SettingsShortcutsSingleKeyForbidden).to_owned());
        }
        if !matches!(
            self.emergency_trigger_mode.as_str(),
            "press" | "hold" | "multi_tap"
        ) {
            return Some(t(Key::SettingsEmergencyInvalidMode).to_owned());
        }
        if !(2..=5).contains(&self.emergency_tap_count) {
            return Some(t(Key::SettingsEmergencyTapRange).to_owned());
        }
        if !(300..=3000).contains(&self.emergency_hold_ms) {
            return Some(t(Key::SettingsEmergencyHoldRange).to_owned());
        }
        if !(100..=1000).contains(&self.emergency_double_tap_ms) {
            return Some(t(Key::SettingsEmergencyDoubleTapRange).to_owned());
        }
        if let Ok(suppress) = parse_shortcut(&self.edge_suppress_shortcut.chord())
            && shortcuts_conflict(&shortcut, &suppress)
        {
            return Some(t(Key::SettingsShortcutsErrorSuppressConflict).to_owned());
        }
        None
    }

    pub fn edge_suppress_settings_error(&self) -> Option<String> {
        let slots = self.edge_suppress_shortcut.effective_slots();
        if slots.is_empty() || slots.iter().any(|slot| slot.is_empty()) {
            return Some(t(Key::SettingsShortcutIncomplete).to_owned());
        }
        let input = slots.join("+");
        let shortcut = match parse_shortcut(&input) {
            Ok(shortcut) => shortcut,
            Err(err) => {
                return Some(i18n::format(
                    Key::SettingsShortcutInvalid,
                    &[("error", &shortcut_reason_text(err.reason))],
                ));
            }
        };
        if shortcut.keys.len() == 1 && !is_safe_single_key(&shortcut) {
            return Some(t(Key::SettingsShortcutsSingleKeyForbidden).to_owned());
        }
        let emergency_input = self.emergency_shortcut.chord();
        if let Ok(emergency) = parse_shortcut(&emergency_input)
            && shortcuts_conflict(&shortcut, &emergency)
        {
            return Some(t(Key::SettingsShortcutsErrorSuppressConflict).to_owned());
        }
        if self.blocked_shortcuts.iter().any(|row| {
            let chord = row.chord();
            parse_shortcut(&chord)
                .map(|blocked| shortcuts_conflict(&shortcut, &blocked))
                .unwrap_or(false)
        }) {
            return Some(t(Key::SettingsShortcutsErrorSuppressBlockedConflict).to_owned());
        }
        None
    }

    pub fn action_hotkeys_bindings(&self) -> Vec<ActionHotkeyBinding> {
        self.action_hotkeys
            .iter()
            .map(|row| ActionHotkeyBinding {
                shortcut: row.shortcut.chord(),
                action: row.action.clone(),
            })
            .collect()
    }

    pub fn action_hotkey_row_errors(&self) -> Vec<Option<String>> {
        let emergency = parse_shortcut(&self.emergency_shortcut.chord()).ok();
        let suppress = parse_shortcut(&self.edge_suppress_shortcut.chord()).ok();
        let mut seen_chords: Vec<Shortcut> = Vec::new();
        let mut seen_actions: Vec<HotkeyAction> = Vec::new();
        let mut errors = Vec::with_capacity(self.action_hotkeys.len());
        for row in &self.action_hotkeys {
            let slots = row.shortcut.effective_slots();
            if slots.is_empty() || slots.iter().any(|slot| slot.is_empty()) {
                errors.push(Some(t(Key::SettingsShortcutIncomplete).to_owned()));
                continue;
            }
            let input = slots.join("+");
            let shortcut = match parse_shortcut(&input) {
                Ok(shortcut) => shortcut,
                Err(err) => {
                    errors.push(Some(i18n::format(
                        Key::SettingsShortcutInvalid,
                        &[("error", &shortcut_reason_text(err.reason))],
                    )));
                    continue;
                }
            };
            let error = if let Some(reason) = shortcut.reserved_reason() {
                Some(i18n::format(
                    Key::SettingsShortcutReserved,
                    &[("reason", &shortcut_reason_text(reason))],
                ))
            } else if shortcut.keys.iter().all(|code| is_modifier_key(*code)) {
                Some(t(Key::SettingsShortcutReasonNeedChord).to_owned())
            } else if shortcut.keys.len() == 1 && !is_safe_single_key(&shortcut) {
                Some(t(Key::SettingsShortcutsSingleKeyForbidden).to_owned())
            } else if emergency
                .as_ref()
                .is_some_and(|emergency| shortcuts_conflict(&shortcut, emergency))
            {
                Some(t(Key::SettingsActionHotkeyEmergencyConflict).to_owned())
            } else if suppress
                .as_ref()
                .is_some_and(|suppress| shortcuts_conflict(&shortcut, suppress))
            {
                Some(t(Key::SettingsActionHotkeySuppressConflict).to_owned())
            } else if seen_chords
                .iter()
                .any(|existing| existing.same_chord(&shortcut))
            {
                Some(t(Key::SettingsShortcutDuplicate).to_owned())
            } else if seen_actions
                .iter()
                .any(|existing| existing.same_action(&row.action))
            {
                Some(t(Key::SettingsActionHotkeyDuplicateAction).to_owned())
            } else {
                None
            };
            if error.is_none() {
                seen_chords.push(shortcut);
                seen_actions.push(row.action.clone());
            }
            errors.push(error);
        }
        errors
    }

    pub fn action_hotkeys_settings_error(&self) -> Option<String> {
        if self.action_hotkeys.len() > MAX_ACTION_HOTKEYS {
            return Some(t(Key::SettingsActionHotkeyLimit).to_owned());
        }
        self.action_hotkey_row_errors()
            .into_iter()
            .find_map(|error| error)
    }

    pub fn emergency_patch(&self) -> Result<SettingsPatch, String> {
        if let Some(error) = self.emergency_settings_error() {
            return Err(error);
        }
        if let Some(error) = self.edge_suppress_settings_error() {
            return Err(error);
        }
        if let Some(error) = self.action_hotkeys_settings_error() {
            return Err(error);
        }
        Ok(SettingsPatch {
            action_hotkeys: Some(self.action_hotkeys_bindings()),
            emergency_shortcut: Some(self.emergency_shortcut.chord()),
            edge_suppress_shortcut: Some(self.edge_suppress_shortcut.chord()),
            emergency_single_key: Some(self.emergency_single_key),
            emergency_trigger_mode: Some(self.emergency_trigger_mode.clone()),
            emergency_tap_count: Some(self.emergency_tap_count),
            emergency_hold_ms: Some(self.emergency_hold_ms),
            emergency_double_tap_ms: Some(self.emergency_double_tap_ms),
            emergency_allow_inactive: Some(self.emergency_allow_inactive),
            ..SettingsPatch::default()
        })
    }

    pub fn boundary_settings_error(&self) -> Option<String> {
        if self.corner_deadzone_px > 128 {
            return Some(t(Key::SettingsBoundaryDeadzoneRange).to_owned());
        }
        if !(200..=5000).contains(&self.pointer_scale_milli) {
            return Some(t(Key::SettingsBoundaryPointerRange).to_owned());
        }
        if self.peer_pointer_scales.iter().any(|(peer, milli)| {
            peer.len() != 32
                || !peer.bytes().all(|byte| byte.is_ascii_hexdigit())
                || !(200..=5000).contains(milli)
        }) {
            return Some(t(Key::SettingsBoundaryPointerRange).to_owned());
        }
        if self.peer_scroll_scales.iter().any(|(peer, milli)| {
            peer.len() != 32
                || !peer.bytes().all(|byte| byte.is_ascii_hexdigit())
                || !(200..=5000).contains(milli)
        }) {
            return Some(t(Key::SettingsBoundaryScrollRange).to_owned());
        }
        if self
            .peer_natural_scroll
            .keys()
            .any(|peer| peer.len() != 32 || !peer.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Some(t(Key::SettingsBoundaryScrollRange).to_owned());
        }
        if self.edge_dwell_ms > 5000 {
            return Some(t(Key::SettingsBoundaryDwellRange).to_owned());
        }
        if !limina_config::EDGE_PUSH_LEVELS.contains(&self.edge_push_px) {
            return Some(t(Key::SettingsBoundaryPushRange).to_owned());
        }
        None
    }

    pub fn conflict_watchdog_settings_error(&self) -> Option<String> {
        if !matches!(self.conflict_mode.as_str(), "exclusive" | "blend") {
            return Some(t(Key::SettingsConflictInvalidMode).to_owned());
        }
        if self.conflict_cooldown_ms > 10_000 {
            return Some(t(Key::SettingsConflictCooldownRange).to_owned());
        }
        if !(500..=60_000).contains(&self.watchdog_timeout_ms) {
            return Some(t(Key::SettingsWatchdogTimeoutRange).to_owned());
        }
        if !(1..=100).contains(&self.watchdog_threshold) {
            return Some(t(Key::SettingsWatchdogThresholdRange).to_owned());
        }
        None
    }

    pub fn conflict_watchdog_patch(&self) -> Result<SettingsPatch, String> {
        if let Some(error) = self.conflict_watchdog_settings_error() {
            return Err(error);
        }
        Ok(SettingsPatch {
            conflict_mode: Some(self.conflict_mode.clone()),
            conflict_cooldown_ms: Some(self.conflict_cooldown_ms),
            conflict_pointer_preempts: Some(self.conflict_pointer_preempts),
            watchdog_enabled: Some(self.watchdog_enabled),
            watchdog_timeout_ms: Some(self.watchdog_timeout_ms),
            watchdog_threshold: Some(self.watchdog_threshold),
            ..SettingsPatch::default()
        })
    }

    fn emergency_matches_patch(&self, patch: &SettingsPatch) -> bool {
        let mut any = false;
        if let Some(value) = patch.edge_suppress_shortcut.as_deref() {
            any = true;
            if self.edge_suppress_shortcut.chord() != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_shortcut.as_deref() {
            any = true;
            if self.emergency_shortcut.chord() != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_single_key {
            any = true;
            if self.emergency_single_key != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_trigger_mode.as_deref() {
            any = true;
            if self.emergency_trigger_mode != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_tap_count {
            any = true;
            if self.emergency_tap_count != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_hold_ms {
            any = true;
            if self.emergency_hold_ms != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_double_tap_ms {
            any = true;
            if self.emergency_double_tap_ms != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_allow_inactive {
            any = true;
            if self.emergency_allow_inactive != value {
                return false;
            }
        }
        any
    }

    /// Apply daemon-canonical values only for fields whose submitted patch
    /// still matches the local buffer; newer active edits are preserved.
    pub(crate) fn sync_after_patch(&mut self, status: &Status, patch: &SettingsPatch) {
        let fresh = Self::from_status(status);
        if let Some(shortcuts) = &patch.blocked_shortcuts {
            let current: Vec<String> = self
                .blocked_shortcuts
                .iter()
                .map(ShortcutRow::chord)
                .collect();
            if &current == shortcuts {
                self.blocked_shortcuts = fresh.blocked_shortcuts;
            }
        }
        if let Some(bindings) = &patch.action_hotkeys
            && &self.action_hotkeys_bindings() == bindings
        {
            self.action_hotkeys = fresh.action_hotkeys;
        }
        if patch
            .corner_deadzone_px
            .is_some_and(|value| self.corner_deadzone_px == value)
        {
            self.corner_deadzone_px = fresh.corner_deadzone_px;
        }
        if patch
            .edge_dwell_ms
            .is_some_and(|value| self.edge_dwell_ms == value)
        {
            self.edge_dwell_ms = fresh.edge_dwell_ms;
        }
        if patch
            .edge_push_px
            .is_some_and(|value| self.edge_push_px == value)
        {
            self.edge_push_px = fresh.edge_push_px;
        }
        if patch
            .pause_edge_while_modifier_held
            .is_some_and(|value| self.pause_edge_while_modifier_held == value)
        {
            self.pause_edge_while_modifier_held = fresh.pause_edge_while_modifier_held;
        }
        if patch
            .ignore_third_party_injected_input
            .is_some_and(|value| self.ignore_third_party_injected_input == value)
        {
            self.ignore_third_party_injected_input = fresh.ignore_third_party_injected_input;
        }
        if patch
            .capture_linux_touchpad
            .is_some_and(|value| self.capture_linux_touchpad == value)
        {
            self.capture_linux_touchpad = fresh.capture_linux_touchpad;
        }
        if patch
            .pointer_scale_milli
            .is_some_and(|value| self.pointer_scale_milli == value)
        {
            self.pointer_scale_milli = fresh.pointer_scale_milli;
        }
        if let Some(scales) = &patch.peer_scroll_scales
            && &self.peer_scroll_scales == scales
        {
            self.peer_scroll_scales = fresh.peer_scroll_scales;
        }
        if let Some(natural) = &patch.peer_natural_scroll
            && &self.peer_natural_scroll == natural
        {
            self.peer_natural_scroll = fresh.peer_natural_scroll;
        }
        if patch
            .edge_suppress_shortcut
            .as_deref()
            .is_some_and(|value| self.edge_suppress_shortcut.chord() == value)
        {
            self.edge_suppress_shortcut = fresh.edge_suppress_shortcut;
        }
        if patch
            .allow_admin_windows
            .is_some_and(|value| self.allow_admin_windows == value)
        {
            self.allow_admin_windows = fresh.allow_admin_windows;
        }
        if patch
            .visual_cues
            .is_some_and(|value| self.visual_cues == value)
        {
            self.visual_cues = fresh.visual_cues;
        }
        if patch
            .shake_to_locate
            .is_some_and(|value| self.shake_to_locate == value)
        {
            self.shake_to_locate = fresh.shake_to_locate;
        }
        if patch
            .remote_unlock
            .is_some_and(|value| self.remote_unlock == value)
        {
            self.remote_unlock = fresh.remote_unlock;
        }
        if patch
            .clipboard_mode
            .is_some_and(|value| self.clipboard_mode == value)
        {
            self.clipboard_mode = fresh.clipboard_mode;
        }
        if self.emergency_matches_patch(patch) {
            self.emergency_shortcut = fresh.emergency_shortcut;
            self.emergency_single_key = fresh.emergency_single_key;
            self.emergency_trigger_mode = fresh.emergency_trigger_mode;
            self.emergency_tap_count = fresh.emergency_tap_count;
            self.emergency_hold_ms = fresh.emergency_hold_ms;
            self.emergency_double_tap_ms = fresh.emergency_double_tap_ms;
            self.emergency_allow_inactive = fresh.emergency_allow_inactive;
        }
        if patch
            .conflict_mode
            .as_deref()
            .is_some_and(|value| self.conflict_mode == value)
        {
            self.conflict_mode = fresh.conflict_mode;
        }
        if patch
            .conflict_cooldown_ms
            .is_some_and(|value| self.conflict_cooldown_ms == value)
        {
            self.conflict_cooldown_ms = fresh.conflict_cooldown_ms;
        }
        if patch
            .conflict_pointer_preempts
            .is_some_and(|value| self.conflict_pointer_preempts == value)
        {
            self.conflict_pointer_preempts = fresh.conflict_pointer_preempts;
        }
        if patch
            .watchdog_enabled
            .is_some_and(|value| self.watchdog_enabled == value)
        {
            self.watchdog_enabled = fresh.watchdog_enabled;
        }
        if patch
            .watchdog_timeout_ms
            .is_some_and(|value| self.watchdog_timeout_ms == value)
        {
            self.watchdog_timeout_ms = fresh.watchdog_timeout_ms;
        }
        if patch
            .watchdog_threshold
            .is_some_and(|value| self.watchdog_threshold == value)
        {
            self.watchdog_threshold = fresh.watchdog_threshold;
        }
    }

    /// Merge a fresh authoritative status into the editable draft. Fields the
    /// user has not touched follow the server; fields with unsaved edits are
    /// preserved. Returns true when an edited field also changed externally.
    pub(crate) fn sync_from_server(&mut self, previous: &Self, fresh: &Self) -> bool {
        let mut conflict = false;
        macro_rules! sync {
            ($field:ident) => {
                if self.$field == previous.$field {
                    self.$field = fresh.$field.clone();
                } else if fresh.$field != previous.$field && self.$field != fresh.$field {
                    conflict = true;
                }
            };
        }
        sync!(blocked_shortcuts);
        sync!(action_hotkeys);
        sync!(emergency_shortcut);
        sync!(edge_suppress_shortcut);
        sync!(emergency_single_key);
        sync!(emergency_trigger_mode);
        sync!(emergency_tap_count);
        sync!(emergency_hold_ms);
        sync!(emergency_double_tap_ms);
        sync!(emergency_allow_inactive);
        sync!(corner_deadzone_px);
        sync!(edge_dwell_ms);
        sync!(edge_push_px);
        sync!(pause_edge_while_modifier_held);
        sync!(ignore_third_party_injected_input);
        sync!(capture_linux_touchpad);
        sync!(pointer_scale_milli);
        sync!(peer_pointer_scales);
        sync!(peer_scroll_scales);
        sync!(peer_natural_scroll);
        sync!(allow_admin_windows);
        sync!(visual_cues);
        sync!(shake_to_locate);
        sync!(remote_unlock);
        sync!(clipboard_mode);
        sync!(conflict_mode);
        sync!(conflict_cooldown_ms);
        sync!(conflict_pointer_preempts);
        sync!(watchdog_enabled);
        sync!(watchdog_timeout_ms);
        sync!(watchdog_threshold);
        conflict
    }
}

fn shortcut_reason_text(reason: &str) -> String {
    let key = match reason {
        "empty component" => Key::SettingsShortcutReasonEmpty,
        "unknown key" => Key::SettingsShortcutReasonUnknown,
        "duplicate key" => Key::SettingsShortcutReasonDuplicate,
        "chord has too many keys" => Key::SettingsShortcutReasonTooMany,
        "chord must include a non-modifier key" => Key::SettingsShortcutReasonNeedChord,
        "Power is reserved by the system" => Key::SettingsShortcutReasonReservedPower,
        "Sleep/WakeUp/Suspend is reserved by the system" => {
            Key::SettingsShortcutReasonReservedSleep
        }
        "SysRq/Print Screen is reserved by the system" => Key::SettingsShortcutReasonReservedSysrq,
        "Ctrl+Alt+Delete/Backspace is reserved by the system" => {
            Key::SettingsShortcutReasonReservedCtrlAltDel
        }
        "Ctrl+Alt+F1..F12 is reserved by the system" => Key::SettingsShortcutReasonReservedCtrlAltF,
        _ => Key::SettingsShortcutReasonInvalid,
    };
    t(key).to_owned()
}

/// Immediate validation for the structured editor. A trailing empty slot is
/// an editing affordance; an empty slot in the middle is incomplete.
#[cfg(test)]
pub fn shortcut_row_errors(rows: &[ShortcutRow]) -> Vec<Option<String>> {
    shortcut_row_errors_with_emergency(rows, None)
}

pub fn shortcut_row_errors_with_emergency(
    rows: &[ShortcutRow],
    emergency_chord: Option<&str>,
) -> Vec<Option<String>> {
    let emergency = emergency_chord.and_then(|chord| parse_shortcut(chord.trim()).ok());
    let mut errors = Vec::with_capacity(rows.len());
    let mut seen: Vec<Shortcut> = Vec::new();
    for row in rows {
        let slots = row.effective_slots();
        if slots.is_empty() || slots.iter().any(|slot| slot.is_empty()) {
            errors.push(Some(t(Key::SettingsShortcutIncomplete).to_owned()));
            continue;
        }
        let input = slots.join("+");
        match parse_shortcut(&input) {
            Err(err) => errors.push(Some(i18n::format(
                Key::SettingsShortcutInvalid,
                &[("error", &shortcut_reason_text(err.reason))],
            ))),
            Ok(shortcut) => {
                if let Some(reason) = shortcut.reserved_reason() {
                    errors.push(Some(i18n::format(
                        Key::SettingsShortcutReserved,
                        &[("reason", &shortcut_reason_text(reason))],
                    )));
                } else if shortcut.keys.len() == 1 && !is_safe_single_key(&shortcut) {
                    errors.push(Some(t(Key::SettingsShortcutsSingleKeyForbidden).to_owned()));
                } else if emergency
                    .as_ref()
                    .is_some_and(|emergency| shortcuts_conflict(&shortcut, emergency))
                {
                    errors.push(Some(
                        t(Key::SettingsShortcutsErrorEmergencyConflict).to_owned(),
                    ));
                } else if seen.iter().any(|existing| existing.same_chord(&shortcut)) {
                    errors.push(Some(t(Key::SettingsShortcutDuplicate).to_owned()));
                } else {
                    seen.push(shortcut);
                    errors.push(None);
                }
            }
        }
    }
    errors
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmKind {
    LeaveNetwork {
        id: String,
        name: String,
    },
    CloseNetwork {
        id: String,
        name: String,
    },
    RemoveMember {
        network_id: String,
        network_name: String,
        peer_id: String,
        device_name: String,
    },
    HeadlessAway {
        id: String,
        name: String,
    },
    HeadlessLeave {
        id: String,
        name: String,
    },
}

impl Default for Model {
    fn default() -> Self {
        Self {
            server: ServerState::default(),
            draft: UiDraftState::default(),
            visible: false,
            view: View::Status,
            pairing: None,
            pairing_expired: false,
            pairing_start_pending: false,
            pairing_mode: PairingMode::default(),
            pairing_stage: PairingStage::default(),
            pairing_auto_address: None,
            pending_action: None,
            busy: false,
            error: None,
            notice: None,
            address: String::new(),
            code: String::new(),
            tray_available: false,
            last_pairing_result: None,
            discovered: Vec::new(),
            discovery_busy: false,
            discovery_completed: false,
            link_error: None,
            control_backend: None,
            windows_service_installed: false,
            public_network: false,
            confirm: None,
            network_switcher_open: false,
            update_check: crate::update::UpdateCheckState::Idle,
            auto_resume_pending: false,
            pairing_return: View::Layout,
            commute_hint_dismissed: None,
            commute_discovered: Vec::new(),
            commute_scan_at: None,
            diagnostics_open: false,
            firewall_status: None,
            firewall_probe: None,
            node_log_tail: None,
            node_log_loading: false,
            local_log_tail: None,
            local_log_loading: false,
            local_log_loaded: false,
            close_request: false,
            quit_confirm: false,
            shortcut_capture: None,
            emergency_capture: None,
            shortcut_recording: false,
            shortcut_text_focused: false,
            raw_shortcut_events: Vec::new(),
            shortcut_child_active: false,
            shortcuts_window_open: false,
            shortcuts_tab: ShortcutSettingsTab::Emergency,
            shortcut_snapshot: None,
            shortcut_blocked_row: None,
            shortcut_window_available: false,
            shortcut_edit_backup: None,
            topology_reset_generation: 0,
            topology_reset_network: None,
            topology_reset_revision: None,
            normal_window_size: [620.0, 760.0],
            calibration: CalibrationUi::default(),
            dismissed_connection_issue: None,
        }
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum Action {
    Show,
    Minimize,
    Hide,
    Refresh,
    OpenNetworkSettings,
    Reconnect,
    ClipboardAcceptOffer([u8; 16]),
    ClipboardDeclineOffer([u8; 16]),
    ClipboardCancelTransfer([u8; 16]),
    RespondDirectFileOffer {
        offer_id: [u8; 16],
        accepted: bool,
    },
    SendDirectFiles {
        peer_id: String,
        paths: Vec<PathBuf>,
    },
    Operate(String),
    ReleaseTarget,
    TakeFocus,
    Suspend,
    Resume,
    Away,
    ResumeNetwork,
    AutoResume,
    Initialize,
    Initialized(Result<String, String>),
    StartPortableNode,
    PortableNodeStarted(Result<String, String>),
    LanguageChanged,
    Pair,
    PairingBack,
    StartPairing,
    PairStartResult {
        token: u64,
        result: Box<Result<Reply, String>>,
    },
    ShowLayout,
    ShowNetworks,
    ShowSettings,
    ShowAbout,
    SetDeviceName(String),
    SetPeerPinnedAddress {
        peer_id: String,
        address: Option<String>,
    },
    UpdateSettings(SettingsPatch),
    IdentifyScreen {
        peer: String,
        output: u16,
    },
    CalibrationOpen {
        session: u64,
    },
    CalibrationDraft {
        session: u64,
        seam: limina_layout::SeamKey,
        start: u16,
        end: u16,
        revision: u64,
    },
    CalibrationPointer {
        session: u64,
        output: u16,
        x_norm: u16,
        y_norm: u16,
    },
    CalibrationGesture {
        session: u64,
        dragging: bool,
    },
    RelayCalibration {
        session: u64,
        action: String,
    },
    SetEdgeSuppress(bool),
    SetGameMode(bool),
    SetTopology {
        topology: limina_proto::TopologyAnnounce,
        expected_network_id: String,
        expected_revision: u64,
    },
    NetworkCreate,
    NetworkActivate(String),
    NetworkLeave(String),
    NetworkClose(String),
    NetworkRename(String),
    NetworkRemoveMember {
        network_id: String,
        peer_id: String,
    },
    CheckForUpdate,
    UpdateCheckResult {
        token: u64,
        result: Result<crate::update::UpdateOutcome, String>,
    },
    Discover,
    DiscoveryPeer {
        token: u64,
        peer: Box<limina_discovery::Discovered>,
    },
    Discovered {
        token: u64,
        result: Result<Vec<limina_discovery::Discovered>, String>,
    },
    Submit {
        address: String,
        code: String,
    },
    PairConnectResult {
        token: u64,
        result: Box<Result<Reply, String>>,
    },
    PairingStage {
        token: u64,
        stage: PairingStage,
    },
    Quit {
        force: bool,
    },
    RequestQuit,
    RequestExit,
    DismissQuit,
    LoadNodeLog,
    LoadLocalLog(std::path::PathBuf),
    LocalLogLoaded {
        generation: u64,
        tail: Option<String>,
    },
    StatusUpdate {
        status: Box<Status>,
        backend: Option<ControlBackend>,
    },
    StatusSubscriptionError(String),
    PendingControlDone,
}

pub fn topology_edit_action(
    topology: limina_proto::TopologyAnnounce,
    network_id: &str,
    base_revision: u64,
) -> Action {
    Action::SetTopology {
        topology,
        expected_network_id: network_id.to_owned(),
        expected_revision: base_revision,
    }
}

pub const DEFAULT_PAIR_PORT: u16 = 29382;
pub(crate) const PAIRING_CODE_TTL_MS: u64 = 120_000;

pub fn pairing_peer_address(peer: &limina_discovery::Discovered) -> String {
    std::net::SocketAddr::new(peer.address.ip(), peer.announcement.pair_port).to_string()
}

/// Add the default pairing port and normalize forgiving pasted address forms.
pub fn normalize_pairing_address(
    raw: &str,
) -> Result<String, limina_proto::pairing_input::AddressNormalizeError> {
    limina_proto::pairing_input::normalize_pairing_address(raw, DEFAULT_PAIR_PORT)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PairingConnectPlan {
    pub expected_peer_id: Option<PeerId>,
    pub expected_session_id: Option<String>,
    pub intent: limina_ipc::PairingTarget,
}

pub fn pairing_connect_plan(model: &Model, address: &str) -> PairingConnectPlan {
    let Ok(normalized) = normalize_pairing_address(address) else {
        return PairingConnectPlan::default();
    };
    let selected = model
        .discovered
        .iter()
        .find(|peer| pairing_peer_address(peer) == normalized);
    let local_active = model
        .server
        .status
        .active_network
        .as_deref()
        .filter(|id| !id.trim().is_empty());
    let intent = if let Some(peer) = selected {
        if let Some(remote_id) = peer
            .announcement
            .network_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            limina_ipc::PairingTarget::JoinActiveNetwork {
                network_id: remote_id.to_owned(),
            }
        } else if let Some(local_id) = local_active {
            limina_ipc::PairingTarget::JoinActiveNetwork {
                network_id: local_id.to_owned(),
            }
        } else {
            limina_ipc::PairingTarget::Auto
        }
    } else {
        limina_ipc::PairingTarget::Auto
    };
    PairingConnectPlan {
        expected_peer_id: selected.map(|peer| peer.announcement.peer_id),
        expected_session_id: selected.and_then(|peer| peer.announcement.pairing_session_id.clone()),
        intent,
    }
}

/// Keep only devices actively showing a pairing code, collapse duplicate
/// addresses, and auto-select a single candidate unless the user already
/// entered a manual address.
pub(crate) fn update_pairing_discovered(
    model: &mut Model,
    peers: Vec<limina_discovery::Discovered>,
) {
    update_pairing_discovered_with(model, peers, true);
}

pub(crate) fn merge_pairing_discovered(model: &mut Model, peer: limina_discovery::Discovered) {
    let mut peers = model.discovered.clone();
    peers.push(peer);
    update_pairing_discovered_with(model, peers, false);
}

fn update_pairing_discovered_with(
    model: &mut Model,
    peers: Vec<limina_discovery::Discovered>,
    completed: bool,
) {
    let local = model
        .server
        .status
        .local_peer_id
        .trim()
        .to_ascii_lowercase();
    let mut filtered: Vec<_> = peers
        .into_iter()
        .filter(|peer| {
            let announcement = &peer.announcement;
            let is_local =
                !local.is_empty() && peer_hex(announcement.peer_id).eq_ignore_ascii_case(&local);
            announcement.pairing_active
                && announcement.pairing_expires_in_secs != Some(0)
                && !is_local
        })
        .collect();
    filtered.sort_by(|left, right| {
        left.announcement
            .name
            .to_ascii_lowercase()
            .cmp(&right.announcement.name.to_ascii_lowercase())
            .then_with(|| {
                peer_hex(left.announcement.peer_id).cmp(&peer_hex(right.announcement.peer_id))
            })
            .then_with(|| pairing_peer_address(left).cmp(&pairing_peer_address(right)))
    });
    let mut seen = BTreeSet::new();
    filtered.retain(|peer| seen.insert(peer_hex(peer.announcement.peer_id)));
    model.discovered = filtered;
    model.discovery_completed = completed;
    model.discovery_busy = true;
    match model.discovered.as_slice() {
        [only] => {
            let address = pairing_peer_address(only);
            let can_auto = model.address.trim().is_empty()
                || model.pairing_auto_address.as_deref() == Some(model.address.as_str());
            if can_auto {
                model.address = address.clone();
                model.pairing_auto_address = Some(address);
            }
        }
        _ => {
            if let Some(auto) = model.pairing_auto_address.take()
                && model.address == auto
            {
                model.address.clear();
            }
        }
    }
}

pub fn grouped_code(code: &str) -> String {
    if let Some(normalized) = limina_proto::pairing_input::normalize_pairing_code(code) {
        if let Some((head, tail)) = normalized.split_at_checked(4) {
            return format!("{head} {tail}");
        }
        return normalized;
    }
    if (5..=7).contains(&code.len())
        && code.bytes().all(|byte| byte.is_ascii_digit())
        && let Some((head, tail)) = code.split_at_checked(4)
    {
        return format!("{head} {tail}");
    }
    code.to_owned()
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

pub fn peer_short(peer: Option<&str>) -> String {
    match peer {
        Some(peer) if peer.len() > 8 => format!("{}…", &peer[..8]),
        Some(peer) => peer.to_owned(),
        None => t(Key::CommonNone).to_owned(),
    }
}

pub fn peer_hex(peer: PeerId) -> String {
    hex(&peer.0)
}

/// Resolves human-readable device names and disambiguates duplicate labels.
#[derive(Debug, Clone, Default)]
pub struct DeviceDirectory {
    entries: Vec<(String, Option<String>)>,
}

impl DeviceDirectory {
    pub fn from_status(status: &Status) -> Self {
        let mut directory = Self::default();
        if !status.local_peer_id.trim().is_empty() {
            directory.insert(&status.local_peer_id, status.local_name.as_deref());
        }
        for peer in &status.peers {
            directory.insert(&peer.peer_id, Some(&peer.name));
        }
        if let Some(topology) = &status.topology {
            for node in &topology.nodes {
                directory.insert(&peer_hex(node.peer), Some(&node.name));
            }
        }
        for network in &status.networks {
            for peer in &network.members {
                directory.insert(&peer.peer_id, Some(&peer.name));
            }
        }
        directory
    }

    pub fn from_topology(topology: &limina_layout::Topology) -> Self {
        let mut directory = Self::default();
        for node in topology.nodes() {
            directory.insert(&peer_hex(node.peer), Some(&node.name));
        }
        directory
    }

    pub fn from_discovered(discovered: &[limina_discovery::Discovered]) -> Self {
        let mut directory = Self::default();
        for peer in discovered {
            directory.insert(
                &peer_hex(peer.announcement.peer_id),
                Some(&peer.announcement.name),
            );
        }
        directory
    }

    fn insert(&mut self, peer_id: &str, name: Option<&str>) {
        let key = peer_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        let cleaned = clean_device_name(name);
        if let Some((_, existing)) = self.entries.iter_mut().find(|(id, _)| *id == key) {
            if existing.is_none() {
                *existing = cleaned;
            }
            return;
        }
        self.entries.push((key, cleaned));
    }

    fn named_label(&self, peer_id: &str) -> Option<String> {
        let key = peer_id.trim().to_ascii_lowercase();
        let (_, name) = self
            .entries
            .iter()
            .find(|(id, _)| *id == key)
            .and_then(|entry| entry.1.as_ref().map(|name| (entry, name)))?;
        let normalized = name.to_lowercase();
        let duplicates = self
            .entries
            .iter()
            .filter(|(_, other)| {
                other
                    .as_deref()
                    .is_some_and(|other| other.to_lowercase() == normalized)
            })
            .count();
        if duplicates > 1 {
            Some(format!("{} ({})", name, short_suffix(&key)))
        } else {
            Some(name.clone())
        }
    }

    pub fn label(&self, peer_id: &str) -> String {
        self.named_label(peer_id).unwrap_or_else(|| {
            if peer_id.trim().is_empty() {
                t(Key::CommonUnnamedDevice).to_owned()
            } else {
                peer_short(Some(peer_id.trim()))
            }
        })
    }

    pub fn has_name(&self, peer_id: &str) -> bool {
        self.named_label(peer_id).is_some()
    }
}

fn clean_device_name(raw: Option<&str>) -> Option<String> {
    let name = raw?.trim();
    if name.is_empty() || name.eq_ignore_ascii_case("Unnamed device") {
        return None;
    }
    Some(name.to_owned())
}

fn short_suffix(peer_id: &str) -> String {
    let len = peer_id.chars().count();
    peer_id.chars().skip(len.saturating_sub(4)).collect()
}

pub fn local_device_label(status: &Status) -> String {
    let directory = DeviceDirectory::from_status(status);
    if !status.local_peer_id.trim().is_empty() && directory.has_name(&status.local_peer_id) {
        return directory.label(&status.local_peer_id);
    }
    clean_device_name(status.local_name.as_deref())
        .map(|name| i18n::display_device_name(&name).to_owned())
        .unwrap_or_else(|| t(Key::CommonUnnamedDevice).to_owned())
}

pub fn editable_local_device_name(status: &Status) -> String {
    status
        .local_name
        .as_deref()
        .and_then(|name| clean_device_name(Some(name)))
        .unwrap_or_default()
}

pub fn editable_network_name(status: &Status, id: &str) -> String {
    status
        .networks
        .iter()
        .find(|network| network.id == id)
        .map(|network| network.name.trim().to_owned())
        .unwrap_or_default()
}

pub fn local_input_missing(status: &Status) -> bool {
    status.local_input_present == Some(false)
}

pub fn service_online(model: &Model) -> bool {
    model.link_error.is_none() && !model.server.status.local_peer_id.is_empty()
}

pub fn outbound_active(status: &Status) -> bool {
    status
        .outbound
        .as_ref()
        .is_some_and(|lease| lease.state == "active")
}

pub fn can_toggle_game_mode(model: &Model) -> bool {
    service_online(model)
        && (model.server.status.game_mode_active || outbound_active(&model.server.status))
}

pub fn pending_action_for(action: &Action) -> Option<PendingAction> {
    match action {
        Action::Away => Some(PendingAction::Away),
        Action::ResumeNetwork => Some(PendingAction::ResumeNetwork),
        Action::Reconnect => Some(PendingAction::Reconnect),
        Action::Operate(target) => Some(PendingAction::Operate(target.clone())),
        Action::ReleaseTarget => Some(PendingAction::ReleaseTarget),
        Action::TakeFocus => Some(PendingAction::TakeFocus),
        _ => None,
    }
}

pub fn action_pending(model: &Model, action: &Action) -> bool {
    match (&model.pending_action, action) {
        (Some(PendingAction::Operate(pending)), Action::Operate(target)) => pending == target,
        (Some(pending), action) => pending_action_for(action).as_ref() == Some(pending),
        _ => false,
    }
}

pub fn action_enabled(model: &Model, action: &Action) -> bool {
    !action_pending(model, action)
}

pub fn pending_action_success_notice(pending: &PendingAction, status: &Status) -> String {
    match pending {
        PendingAction::Away => t(Key::NoticeNetworkPaused).to_owned(),
        PendingAction::ResumeNetwork => t(Key::NoticeNetworkResumed).to_owned(),
        PendingAction::Reconnect => t(Key::NoticeReconnected).to_owned(),
        PendingAction::Operate(target) => {
            let names = DeviceDirectory::from_status(status);
            let device = names.label(target);
            i18n::format(Key::NoticeNowControlling, &[("device", &device)])
        }
        PendingAction::ReleaseTarget | PendingAction::TakeFocus => {
            t(Key::NoticeReturnedLocal).to_owned()
        }
    }
}

pub fn begin_action(model: &mut Model) {
    model.notice = None;
}

/// Only user-initiated actions start a new interaction and clear transient
/// notices. Async completion callbacks must not erase a notice produced by
/// a later user action (for example a stale pairing-cancel completion).
pub fn action_clears_notice(action: &Action) -> bool {
    !matches!(
        action,
        Action::AutoResume
            | Action::Initialized(_)
            | Action::PortableNodeStarted(_)
            | Action::Discovered { .. }
            | Action::PairStartResult { .. }
            | Action::PairConnectResult { .. }
            | Action::PairingStage { .. }
            | Action::UpdateCheckResult { .. }
            | Action::LoadNodeLog
            | Action::LoadLocalLog(_)
            | Action::LocalLogLoaded { .. }
            | Action::StatusUpdate { .. }
            | Action::StatusSubscriptionError(_)
            | Action::PendingControlDone
            | Action::CalibrationOpen { .. }
            | Action::CalibrationDraft { .. }
            | Action::CalibrationPointer { .. }
            | Action::CalibrationGesture { .. }
            | Action::RelayCalibration { .. }
    )
}

pub fn pairing_error_is_expired(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("pairing") && lower.contains("expired")
}

pub fn pairing_cooldown_wait_seconds(reply: &Reply) -> Option<u64> {
    (reply.code == Some(ReplyCode::PairingCooldown)).then(|| {
        reply
            .params
            .get("seconds")
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .unwrap_or(10)
            .clamp(1, 30)
            .saturating_add(1)
    })
}

pub fn set_view(model: &mut Model, view: View) {
    if model.view != view {
        model.view = view;
        model.notice = None;
    }
}

pub fn reset_discovery(model: &mut Model) {
    model.discovered.clear();
    model.discovery_busy = false;
    model.discovery_completed = false;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusHomeState {
    Offline,
    Welcome,
    SingleDevice,
    MultiDevice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfflinePrimaryAction {
    StartService,
    StartPortableNode,
}

pub fn offline_primary_action_for(windows: bool, service_installed: bool) -> OfflinePrimaryAction {
    if windows && !service_installed {
        OfflinePrimaryAction::StartPortableNode
    } else {
        OfflinePrimaryAction::StartService
    }
}

pub fn offline_primary_action(model: &Model) -> OfflinePrimaryAction {
    offline_primary_action_for(cfg!(windows), model.windows_service_installed)
}

pub fn has_active_network(status: &Status) -> bool {
    status
        .active_network
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
        || status
            .networks
            .iter()
            .any(|network| network.active && !network.closed)
}

/// Count remote paired devices; this device is never part of the count.
pub fn paired_device_count(status: &Status) -> usize {
    let local = status.local_peer_id.trim().to_ascii_lowercase();
    let mut peers = BTreeSet::new();
    let mut insert = |peer_id: &str| {
        let key = peer_id.trim().to_ascii_lowercase();
        if !key.is_empty() && key != local {
            peers.insert(key);
        }
    };
    for peer in &status.peers {
        insert(&peer.peer_id);
    }
    if let Some(topology) = &status.topology {
        for node in &topology.nodes {
            insert(&peer_hex(node.peer));
        }
    }
    for network in &status.networks {
        for member in &network.members {
            insert(&member.peer_id);
        }
    }
    peers.len()
}

pub fn status_home_state(model: &Model) -> StatusHomeState {
    if !service_online(model) {
        return StatusHomeState::Offline;
    }
    if paired_device_count(&model.server.status) > 0 {
        return StatusHomeState::MultiDevice;
    }
    if has_active_network(&model.server.status) {
        StatusHomeState::SingleDevice
    } else {
        StatusHomeState::Welcome
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconState {
    Sharing,
    Paused,
    Offline,
}

impl TrayIconState {
    pub fn index(self) -> usize {
        match self {
            Self::Sharing => 0,
            Self::Paused => 1,
            Self::Offline => 2,
        }
    }

    #[cfg(unix)]
    pub fn icon_name(self) -> &'static str {
        // Only the sharing state has a packaged theme icon; other states let
        // the host render the state-specific icon_pixmap instead.
        match self {
            Self::Sharing => "limina",
            Self::Paused | Self::Offline => "",
        }
    }
}

pub fn tray_icon_state(model: &Model) -> TrayIconState {
    if !service_online(model)
        || model.server.status.session == "blocked"
        || matches!(model.server.status.presence.as_str(), "left" | "closed")
    {
        TrayIconState::Offline
    } else if model.server.status.capture != "on" || model.server.status.presence == "away" {
        TrayIconState::Paused
    } else {
        TrayIconState::Sharing
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayNetwork {
    pub id: String,
    pub name: String,
}

/// Suggest switching when the active network has no connected members while
/// a discovered member of another joined network is online.
pub fn commute_candidate(model: &Model) -> Option<(String, String, String)> {
    let status = &model.server.status;
    let active = status
        .networks
        .iter()
        .find(|network| network.id == status.active_network.as_deref().unwrap_or_default())?;
    if active.members.iter().any(|member| member.connected) {
        return None;
    }
    let mut candidates: Vec<&limina_ipc::NetworkView> = status
        .networks
        .iter()
        .filter(|network| {
            if network.closed || network.id == active.id {
                return false;
            }
            model.commute_discovered.iter().any(|peer| {
                peer.announcement.network_id.as_deref() == Some(network.id.as_str())
                    && network.members.iter().any(|member| {
                        member
                            .peer_id
                            .eq_ignore_ascii_case(&peer_hex(peer.announcement.peer_id))
                    })
            })
        })
        .collect();
    candidates.sort_by(|left, right| left.name.cmp(&right.name).then(left.id.cmp(&right.id)));
    let target = candidates.first()?;
    Some((
        target.id.clone(),
        crate::i18n::display_network_name(&target.name).to_owned(),
        format!("{}->{}", active.id, target.id),
    ))
}

pub fn tray_inactive_networks(model: &Model) -> Vec<TrayNetwork> {
    model
        .server
        .status
        .networks
        .iter()
        .filter(|network| !network.active && !network.closed)
        .map(|network| {
            let name = i18n::display_network_name(&network.name).trim();
            TrayNetwork {
                id: network.id.clone(),
                name: if name.is_empty() {
                    network.id.clone()
                } else {
                    name.to_owned()
                },
            }
        })
        .collect()
}

pub fn tray_presence_away(model: &Model) -> bool {
    model.server.status.presence == "away"
}

pub fn tray_can_toggle_presence(model: &Model) -> bool {
    service_online(model) && !matches!(model.server.status.presence.as_str(), "left" | "closed")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    ToggleCapture,
    TakeFocus,
    AddDevice,
    Discover,
    Reconnect,
    Layout,
    Quit,
}

impl TrayAction {
    pub fn enabled(self, online: bool) -> bool {
        match self {
            Self::ToggleCapture | Self::TakeFocus | Self::AddDevice | Self::Reconnect => online,
            Self::Show | Self::Discover | Self::Layout | Self::Quit => true,
        }
    }

    pub fn label(self, capture_enabled: bool) -> &'static str {
        match self {
            Self::Show => t(Key::TrayShow),
            Self::ToggleCapture => t(if capture_enabled {
                Key::TrayStopCapture
            } else {
                Key::TrayResumeCapture
            }),
            Self::TakeFocus => t(Key::TrayTakeFocus),
            Self::AddDevice => t(Key::TrayPairDevice),
            Self::Discover => t(Key::TrayDiscoverPeers),
            Self::Reconnect => t(Key::TrayReconnectMesh),
            Self::Layout => t(Key::TrayScreenLayout),
            Self::Quit => t(Key::TrayQuitAgent),
        }
    }

    #[cfg(unix)]
    pub fn icon_name(self, capture_enabled: bool) -> &'static str {
        match self {
            Self::Show => "window-restore",
            Self::ToggleCapture if capture_enabled => "media-playback-pause",
            Self::ToggleCapture => "media-playback-start",
            Self::TakeFocus => "input-keyboard",
            Self::AddDevice => "network-connect",
            Self::Discover => "network-wired",
            Self::Reconnect => "view-refresh",
            Self::Layout => "preferences-desktop-display",
            Self::Quit => "application-exit",
        }
    }

    pub fn action(self, capture_enabled: bool) -> Action {
        match self {
            Self::Show => Action::Show,
            Self::ToggleCapture if capture_enabled => Action::Suspend,
            Self::ToggleCapture => Action::Resume,
            Self::TakeFocus => Action::TakeFocus,
            Self::AddDevice => Action::Pair,
            Self::Discover => Action::Discover,
            Self::Reconnect => Action::Reconnect,
            Self::Layout => Action::ShowLayout,
            Self::Quit => Action::RequestExit,
        }
    }
}

pub fn tray_status_label(status: &Status) -> String {
    if status.local_peer_id.is_empty() {
        return t(Key::TrayStatusOffline).to_owned();
    }
    let device = local_device_label(status);
    let base = if status.capture == "on"
        && let Some(target) = status
            .outbound
            .as_ref()
            .map(|lease| lease.target.as_str())
            .or(status.peer.as_deref())
        && !target.trim().is_empty()
        && !target
            .trim()
            .eq_ignore_ascii_case(status.local_peer_id.trim())
    {
        let peer = DeviceDirectory::from_status(status).label(target);
        i18n::format(
            Key::TrayStatusControlling,
            &[("device", &device), ("peer", &peer)],
        )
    } else {
        let state = if status.capture == "on" {
            t(Key::TrayStatusActive)
        } else {
            t(Key::TrayStatusPaused)
        };
        i18n::format(
            Key::TrayStatusSummary,
            &[("device", &device), ("state", state)],
        )
    };
    if status.game_mode_active {
        let shortcut = emergency_shortcut_label(status);
        i18n::format(
            Key::TrayStatusGameMode,
            &[("status", &base), ("shortcut", &shortcut)],
        )
    } else {
        base
    }
}

pub fn tray_status_text(model: &Model) -> String {
    if service_online(model) {
        tray_status_label(&model.server.status)
    } else {
        t(Key::TrayStatusOffline).to_owned()
    }
}

pub fn clipboard_rate_label(bytes_per_second: u64) -> String {
    format!("{}/s", clipboard_size_label(bytes_per_second))
}

pub fn clipboard_transfer_label(transfer: &limina_ipc::ClipboardTransferView) -> String {
    let percent = transfer.percent.to_string();
    match transfer.bytes_per_second.filter(|rate| *rate > 0) {
        Some(rate) => {
            let rate = clipboard_rate_label(rate);
            i18n::format(
                Key::TrayClipboardTransferRate,
                &[("percent", &percent), ("rate", &rate)],
            )
        }
        None => i18n::format(Key::TrayClipboardTransfer, &[("percent", &percent)]),
    }
}

pub fn clipboard_size_label(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

pub fn tray_attention(model: &Model) -> bool {
    let status = &model.server.status;
    status.clipboard_pending_offer.is_some()
        || !status.pending_direct_offers.is_empty()
        || status
            .clipboard_transfer
            .as_ref()
            .is_some_and(|transfer| transfer.error.is_none() && !transfer.completed)
}

pub fn tray_tooltip_text(model: &Model) -> String {
    let base = tray_status_text(model);
    let status = &model.server.status;
    if let Some(offer) = status.clipboard_pending_offer.as_ref() {
        let size = clipboard_size_label(offer.total_bytes);
        return format!(
            "{base}\n{}",
            i18n::format(
                Key::TrayClipboardOffer,
                &[
                    ("peer", &offer.peer_name),
                    ("size", &size),
                    ("entries", &offer.entries.to_string()),
                ],
            )
        );
    }
    if let Some(offer) = status.pending_direct_offers.first() {
        let size = clipboard_size_label(offer.total_bytes);
        let peer = if offer.peer_name.trim().is_empty() {
            t(Key::CommonUnnamedDevice)
        } else {
            offer.peer_name.trim()
        };
        return format!(
            "{base}\n{}",
            i18n::format(
                Key::TrayClipboardOffer,
                &[
                    ("peer", peer),
                    ("size", &size),
                    ("entries", &offer.entries.to_string()),
                ],
            )
        );
    }
    if let Some(transfer) = status
        .clipboard_transfer
        .as_ref()
        .filter(|transfer| transfer.error.is_none() && !transfer.completed)
    {
        return format!("{base}\n{}", clipboard_transfer_label(transfer));
    }
    base
}

pub fn device_name_error(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        Some(t(Key::ErrorDeviceNameInvalid).to_owned())
    } else {
        None
    }
}

pub fn normalized_device_name(raw: &str) -> Result<String, String> {
    match device_name_error(raw) {
        Some(error) => Err(error),
        None => Ok(raw.trim().to_owned()),
    }
}

pub fn validate_pinned_address(raw: &str) -> Result<Option<String>, String> {
    let address = raw.trim();
    if address.is_empty() {
        return Ok(None);
    }
    limina_config::normalize_peer_address(address)
        .map(Some)
        .map_err(|_| t(Key::ErrorPinnedAddressInvalid).to_owned())
}

pub fn network_name_error(raw: &str) -> Option<String> {
    let name = raw.trim();
    if raw.chars().any(char::is_control) || name.is_empty() || name.len() > 128 {
        Some(t(Key::ErrorNetworkNameInvalid).to_owned())
    } else {
        None
    }
}

pub fn normalized_network_name(raw: &str) -> Result<String, String> {
    match network_name_error(raw) {
        Some(error) => Err(error),
        None => Ok(raw.trim().to_owned()),
    }
}

#[cfg(all(test, unix))]
pub(crate) async fn mock_accept_command(
    listener: &tokio::net::UnixListener,
) -> (tokio::net::UnixStream, String) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    loop {
        let (stream, _) = listener.accept().await.expect("accept mock client");
        let mut reader = BufReader::new(stream);
        loop {
            let mut line = String::new();
            let read = reader
                .read_line(&mut line)
                .await
                .expect("read mock request");
            assert!(read > 0, "mock client closed before a command");
            let value: serde_json::Value =
                serde_json::from_str(line.trim()).expect("mock request JSON");
            match value.get("cmd").and_then(|value| value.as_str()) {
                Some("hello") => {
                    reader
                        .get_mut()
                        .write_all(b"{\"ok\":true,\"message\":\"hello\"}\n")
                        .await
                        .expect("write mock hello");
                    reader.get_mut().flush().await.expect("flush mock hello");
                }
                Some("status_subscribe") => {
                    let reply = serde_json::to_string(&Reply::ok("status subscribed", None))
                        .expect("mock status ack")
                        + "\n";
                    reader
                        .get_mut()
                        .write_all(reply.as_bytes())
                        .await
                        .expect("write mock status ack");
                    reader
                        .get_mut()
                        .flush()
                        .await
                        .expect("flush mock status ack");
                    tokio::spawn(async move {
                        let _reader = reader;
                        std::future::pending::<()>().await;
                    });
                    break;
                }
                _ => return (reader.into_inner(), line),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, set_lang};

    #[cfg(unix)]
    #[tokio::test]
    async fn control_inner_keeps_the_json_line_protocol() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(request, "{\"cmd\":\"status\"}\n");
            stream
                .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                .await
                .expect("write control reply");
        });
        let reply = control_inner(&socket, &Command::Status)
            .await
            .expect("control reply");
        assert!(reply.ok);
        server.await.expect("control server");
    }

    #[test]
    fn control_timeout_matches_command_urgency() {
        assert_eq!(command_timeout(&Command::Status), Duration::from_secs(2));
        assert_eq!(command_timeout(&Command::Shutdown), Duration::from_secs(2));
        assert_eq!(command_timeout(&Command::Away), Duration::from_secs(40));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_records_the_connected_control_backend() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(request, "{\"cmd\":\"status\"}\n");
            stream
                .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                .await
                .expect("write status reply");
        });
        let model = Arc::new(Mutex::new(Model::default()));
        refresh(&socket, &model).await;
        server.await.expect("status server");
        let model = model.lock().expect("model mutex");
        assert_eq!(model.control_backend, Some(ControlBackend::Portable));
    }

    #[test]
    fn close_prompt_copy_only_depends_on_hide_capability() {
        let can_hide = close_prompt_copy(true, true);
        assert_eq!(can_hide.detail, Key::DialogQuitDetail);
        assert_eq!(can_hide.secondary, Some(Key::DialogTrayDetail));

        let wayland = close_prompt_copy(false, true);
        assert_eq!(wayland.detail, Key::DialogQuitDetailWayland);
        assert_eq!(wayland.secondary, Some(Key::DialogWaylandDetail));

        let no_tray = close_prompt_copy(false, false);
        assert_eq!(no_tray.detail, Key::DialogQuitDetailNoTray);
        assert_eq!(no_tray.secondary, None);
    }

    #[test]
    fn close_button_preference_falls_back_when_hiding_is_impossible() {
        use crate::settings::CloseBehavior;
        assert!(matches!(
            close_action(CloseBehavior::Hide, true, false),
            Action::Hide
        ));
        assert!(matches!(
            close_action(CloseBehavior::Hide, true, true),
            Action::RequestQuit
        ));
        assert!(matches!(
            close_action(CloseBehavior::Hide, false, false),
            Action::RequestQuit
        ));
        assert!(matches!(
            close_action(CloseBehavior::Ask, true, false),
            Action::RequestQuit
        ));
        assert!(matches!(
            close_action(CloseBehavior::Quit, true, false),
            Action::RequestExit
        ));
    }

    #[test]
    fn tray_quit_always_requests_full_exit() {
        assert!(matches!(
            TrayAction::Quit.action(false),
            Action::RequestExit
        ));
        assert_eq!(TrayAction::Quit.label(false), t(Key::TrayQuitAgent));
    }

    #[test]
    fn active_cross_screen_session_requires_a_lease() {
        let mut status = Status::default();
        assert!(!has_active_cross_screen_session(&status));
        status.outbound = Some(limina_ipc::LeaseView {
            target: "peer".to_owned(),
            source: "peer".to_owned(),
            epoch: 1,
            remaining_ms: 1,
            policy: "exclusive".to_owned(),
            state: "active".to_owned(),
        });
        assert!(has_active_cross_screen_session(&status));
        status.outbound = None;
        status.inbounds.push(limina_ipc::LeaseView {
            target: "local".to_owned(),
            source: "peer".to_owned(),
            epoch: 1,
            remaining_ms: 1,
            policy: "exclusive".to_owned(),
            state: "active".to_owned(),
        });
        assert!(has_active_cross_screen_session(&status));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_inner_missing_socket_reports_endpoint() {
        let path = PathBuf::from("/nonexistent/limina-agent-missing.sock");
        let err = control_inner(&path, &Command::Status)
            .await
            .expect_err("missing socket");
        assert_eq!(err, t(Key::ErrorDaemonUnavailable));
        assert!(!err.contains("nonexistent"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_dispatches_manual_target_actions() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let target = "00112233445566778899aabbccddeeff".to_owned();
        let operate = format!("{{\"cmd\":\"operate\",\"target\":\"{target}\"}}\n");
        let release = "{\"cmd\":\"release_target\"}\n".to_owned();
        let status = "{\"cmd\":\"status\"}\n".to_owned();
        let server = tokio::spawn(async move {
            let mut operated = false;
            let mut released = false;
            loop {
                let (mut stream, line) = mock_accept_command(&listener).await;
                if released {
                    // The worker always refreshes after a control action.
                    assert_eq!(line, status, "unexpected request after release");
                    stream
                        .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                        .await
                        .expect("write control reply");
                    break;
                }
                if line == status {
                    // The worker's periodic tick may interleave with actions.
                } else if line == operate {
                    assert!(!operated, "operate dispatched twice");
                    operated = true;
                } else if line == release {
                    assert!(operated, "release dispatched before operate");
                    released = true;
                } else {
                    panic!("unexpected control request: {line:?}");
                }
                stream
                    .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                    .await
                    .expect("write control reply");
            }
        });

        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::Operate(target))
            .expect("queue operate");
        actions_tx
            .send(Action::ReleaseTarget)
            .expect("queue release");
        drop(actions_tx);

        // The worker keeps its own action sender for spawned tasks, so the
        // channel cannot be closed from the test. The fake control server is
        // the completion signal: it answers the refresh after the release.
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("control server completes")
            .expect("control server");
        worker.abort();
        let _ = worker.await;
        assert!(model.lock().expect("model mutex").error.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_dispatches_set_device_name_action() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, line) = mock_accept_command(&listener).await;
                if line == "{\"cmd\":\"set_device_name\",\"name\":\"Studio\"}\n" {
                    let status = Status {
                        local_name: Some("Studio".to_owned()),
                        ..Default::default()
                    };
                    let reply = serde_json::to_string(&Reply::ok("ok", Some(status)))
                        .expect("serialize rename reply")
                        + "\n";
                    stream
                        .write_all(reply.as_bytes())
                        .await
                        .expect("write rename reply");
                    break;
                }
                assert_eq!(line, "{\"cmd\":\"status\"}\n");
                stream
                    .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                    .await
                    .expect("write status reply");
            }
        });
        let model = Arc::new(Mutex::new(Model {
            draft: UiDraftState {
                device_name_draft: Some("Studio".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::SetDeviceName("Studio".to_owned()))
            .expect("queue rename");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("control server completes")
            .expect("control server");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = model
                    .lock()
                    .map(|model| {
                        model.server.status.local_name.as_deref() == Some("Studio")
                            && model.draft.device_name_draft.is_none()
                    })
                    .unwrap_or(false);
                if done {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker handles rename reply");
        worker_handle.abort();
        let _ = worker_handle.await;
        let model = model.lock().expect("model mutex");
        assert_eq!(model.server.status.local_name.as_deref(), Some("Studio"));
        assert!(model.draft.device_name_draft.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_dispatches_set_peer_pinned_address_action() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let peer_id = "cc".repeat(16);
        let request_peer = peer_id.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, line) = mock_accept_command(&listener).await;
                let expected = format!(
                    "{{\"cmd\":\"set_peer_pinned_address\",\"peer_id\":\"{request_peer}\",\"address\":\"203.0.113.10:29381\"}}\n"
                );
                if line == expected {
                    let status = Status {
                        peers: vec![limina_ipc::PeerView {
                            peer_id: request_peer,
                            name: "desk".to_owned(),
                            address: Some("203.0.113.10:29381".to_owned()),
                            pinned_address: Some("203.0.113.10:29381".to_owned()),
                            connected: true,
                            app_version: None,
                            rtt_ms: None,
                            rttvar_ms: None,
                        }],
                        ..Default::default()
                    };
                    let reply = serde_json::to_string(&Reply::ok("saved", Some(status)))
                        .expect("serialize pin reply")
                        + "\n";
                    stream
                        .write_all(reply.as_bytes())
                        .await
                        .expect("write pin reply");
                    break;
                }
                assert_eq!(line, "{\"cmd\":\"status\"}\n");
                stream
                    .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                    .await
                    .expect("write status reply");
            }
        });
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    peers: vec![limina_ipc::PeerView {
                        peer_id: peer_id.clone(),
                        name: "desk".to_owned(),
                        address: None,
                        pinned_address: None,
                        connected: true,
                        app_version: None,
                        rtt_ms: None,
                        rttvar_ms: None,
                    }],
                    ..Default::default()
                },
            },
            draft: UiDraftState {
                peer_pinned_address_drafts: [(peer_id.clone(), "unsaved".to_owned())].into(),
                ..Default::default()
            },
            ..Default::default()
        }));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::SetPeerPinnedAddress {
                peer_id: peer_id.clone(),
                address: Some("203.0.113.10:29381".to_owned()),
            })
            .expect("queue pin");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("control server completes")
            .expect("control server");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = model
                    .lock()
                    .map(|model| {
                        model.server.status.peers.iter().any(|peer| {
                            peer.peer_id == peer_id
                                && peer.pinned_address.as_deref() == Some("203.0.113.10:29381")
                        }) && !model
                            .draft
                            .peer_pinned_address_drafts
                            .contains_key(&peer_id)
                    })
                    .unwrap_or(false);
                if done {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker handles pin reply");
        worker_handle.abort();
        let _ = worker_handle.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_dispatches_network_rename_action() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, line) = mock_accept_command(&listener).await;
                let status = Status {
                    active_network: Some("net-1".to_owned()),
                    networks: vec![limina_ipc::NetworkView {
                        id: "net-1".to_owned(),
                        name: "Office".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: None,
                    }],
                    ..Default::default()
                };
                if line == "{\"cmd\":\"network_rename\",\"id\":\"net-1\",\"name\":\"Office\"}\n" {
                    let reply = serde_json::to_string(&Reply::ok("ok", Some(status)))
                        .expect("serialize rename reply")
                        + "\n";
                    stream
                        .write_all(reply.as_bytes())
                        .await
                        .expect("write rename reply");
                } else {
                    assert_eq!(line, "{\"cmd\":\"status\"}\n");
                    let reply = serde_json::to_string(&Reply::ok("status", Some(status)))
                        .expect("serialize status reply")
                        + "\n";
                    stream
                        .write_all(reply.as_bytes())
                        .await
                        .expect("write status reply");
                    break;
                }
            }
        });
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-1".to_owned()),
                    networks: vec![limina_ipc::NetworkView {
                        id: "net-1".to_owned(),
                        name: "Home".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: None,
                    }],
                    ..Default::default()
                },
            },
            draft: UiDraftState {
                network_name_draft: Some("Office".to_owned()),
                network_name_target: Some("net-1".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::NetworkRename("Office".to_owned()))
            .expect("queue rename");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("control server completes")
            .expect("control server");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = model
                    .lock()
                    .map(|model| {
                        model
                            .server
                            .status
                            .networks
                            .first()
                            .is_some_and(|network| network.name == "Office")
                            && model.draft.network_name_draft.is_none()
                    })
                    .unwrap_or(false);
                if done {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker handles network rename reply");
        worker_handle.abort();
        let _ = worker_handle.await;
        let model = model.lock().expect("model mutex");
        assert_eq!(
            model
                .server
                .status
                .networks
                .first()
                .map(|network| network.name.as_str()),
            Some("Office")
        );
        assert!(model.draft.network_name_draft.is_none());
        assert!(model.draft.network_name_target.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_sends_guarded_topology_and_preserves_preview_generation() {
        use tokio::io::AsyncWriteExt;
        let local = PeerId([1; 16]);
        let topology = limina_layout::Topology::empty(local, "Studio").announcement();
        let status_topology = topology.clone();
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, line) = mock_accept_command(&listener).await;
            let request: serde_json::Value =
                serde_json::from_str(line.trim()).expect("decode set topology");
            assert_eq!(request["cmd"], "set_topology");
            assert_eq!(request["expected_network_id"], "net-1");
            assert_eq!(request["expected_revision"], 3);
            let reply = serde_json::to_string(&Reply::ok("topology updated", None))
                .expect("serialize topology reply")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write topology reply");

            let (mut stream, line) = mock_accept_command(&listener).await;
            assert_eq!(line, "{\"cmd\":\"status\"}\n");
            let status = Status {
                active_network: Some("net-1".to_owned()),
                topology: Some(status_topology),
                ..Default::default()
            };
            let reply = serde_json::to_string(&Reply::ok("status", Some(status)))
                .expect("serialize status reply")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write status reply");
        });
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-1".to_owned()),
                    ..Default::default()
                },
            },
            topology_reset_generation: 0,
            ..Default::default()
        }));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::SetTopology {
                topology,
                expected_network_id: "net-1".to_owned(),
                expected_revision: 3,
            })
            .expect("queue topology edit");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("control server completes")
            .expect("control server");
        tokio::time::timeout(Duration::from_secs(5), async {
            let notices = [
                i18n::text(i18n::Lang::En, Key::NoticeTopologyUpdated),
                i18n::text(i18n::Lang::Zh, Key::NoticeTopologyUpdated),
            ];
            loop {
                let done = model
                    .lock()
                    .map(|model| {
                        model
                            .notice
                            .as_deref()
                            .is_some_and(|notice| notices.contains(&notice))
                            && model.server.status.topology.is_some()
                    })
                    .unwrap_or(false);
                if done {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker completes topology update");
        worker_handle.abort();
        let _ = worker_handle.await;
        let model = model.lock().expect("model mutex");
        assert!(model.error.is_none());
        assert_eq!(model.topology_reset_generation, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_topology_rejection_resets_preview_with_localized_error() {
        use tokio::io::AsyncWriteExt;
        let local = PeerId([1; 16]);
        let initial = limina_layout::Topology::empty(local, "Studio").announcement();
        let mut graph = limina_layout::Topology::empty(local, "Studio");
        graph
            .upsert_node(PeerId([2; 16]), "desk")
            .expect("remote node");
        let current = graph.announcement();
        let server_current = current.clone();
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, line) = mock_accept_command(&listener).await;
            let request: serde_json::Value =
                serde_json::from_str(line.trim()).expect("decode set topology");
            assert_eq!(request["expected_network_id"], "net-1");
            assert_eq!(request["expected_revision"], 1);
            let reply = serde_json::to_string(
                &Reply::coded(
                    ReplyCode::TopologyRejected,
                    "stale topology revision: topology changed since it was read",
                )
                .with_param("network", "net-1"),
            )
            .expect("serialize topology rejection")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write topology rejection");

            let (mut stream, line) = mock_accept_command(&listener).await;
            assert_eq!(line, "{\"cmd\":\"status\"}\n");
            let status = Status {
                active_network: Some("net-1".to_owned()),
                topology: Some(server_current),
                ..Default::default()
            };
            let reply = serde_json::to_string(&Reply::ok("status", Some(status)))
                .expect("serialize status reply")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write status reply");
        });
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-1".to_owned()),
                    topology: Some(initial.clone()),
                    ..Default::default()
                },
            },
            topology_reset_generation: 0,
            ..Default::default()
        }));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::SetTopology {
                topology: initial,
                expected_network_id: "net-1".to_owned(),
                expected_revision: 1,
            })
            .expect("queue stale topology edit");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("control server completes")
            .expect("control server");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = model
                    .lock()
                    .map(|model| {
                        model.topology_reset_generation == 1
                            && model
                                .server
                                .status
                                .topology
                                .as_ref()
                                .is_some_and(|topology| topology.revision == current.revision)
                    })
                    .unwrap_or(false);
                if done {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker handles topology rejection");
        worker_handle.abort();
        let _ = worker_handle.await;
        let expected_errors = [
            i18n::text(i18n::Lang::En, Key::ErrorCodeTopologyRejected)
                .replace("{network}", "net-1"),
            i18n::text(i18n::Lang::Zh, Key::ErrorCodeTopologyRejected)
                .replace("{network}", "net-1"),
        ];
        let model = model.lock().expect("model mutex");
        assert_eq!(model.topology_reset_generation, 1);
        assert_eq!(model.topology_reset_network.as_deref(), Some("net-1"));
        assert_eq!(model.topology_reset_revision, Some(1));
        assert!(
            model
                .error
                .as_deref()
                .is_some_and(|error| expected_errors.iter().any(|expected| expected == error)),
            "unexpected localized topology error: {:?}",
            model.error
        );
        assert_eq!(
            model
                .server
                .status
                .topology
                .as_ref()
                .map(|topology| topology.revision),
            Some(current.revision)
        );
        assert!(!model.busy);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_request_quit_opens_confirmation_without_shutdown() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let commands = Arc::new(Mutex::new(Vec::new()));
        let server_commands = commands.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, line) = mock_accept_command(&listener).await;
                server_commands.lock().expect("commands mutex").push(line);
                let _ = stream
                    .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                    .await;
            }
        });
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::RequestQuit)
            .expect("queue quit request");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ready = model
                    .lock()
                    .map(|model| model.close_request && model.visible)
                    .unwrap_or(false);
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker opens quit confirmation");
        worker_handle.abort();
        let _ = worker_handle.await;
        server.abort();
        let commands = commands.lock().expect("commands mutex");
        assert!(
            !commands
                .iter()
                .any(|line| line.contains("\"cmd\":\"shutdown\"")),
            "tray quit request must not send shutdown: {commands:?}"
        );
    }

    #[tokio::test]
    async fn worker_request_exit_confirms_only_with_an_active_lease() {
        let model = Arc::new(Mutex::new(Model::default()));
        model.lock().expect("model mutex").server.status.outbound = Some(limina_ipc::LeaseView {
            target: "peer".to_owned(),
            source: "peer".to_owned(),
            epoch: 1,
            remaining_ms: 1,
            policy: "exclusive".to_owned(),
            state: "active".to_owned(),
        });
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            PathBuf::from("/nonexistent/limina-agent-exit-test.sock"),
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::RequestExit)
            .expect("queue exit request");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if model
                    .lock()
                    .map(|model| model.quit_confirm && model.visible)
                    .unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("active lease must open the quit confirmation");
        assert!(
            !model.lock().expect("model mutex").close_request,
            "full-exit confirmation must not reuse the close prompt"
        );
        actions_tx
            .send(Action::DismissQuit)
            .expect("dismiss quit confirmation");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !model
                    .lock()
                    .map(|model| model.quit_confirm)
                    .unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("dismiss clears the quit confirmation");
        worker_handle.abort();
        let _ = worker_handle.await;
    }

    #[tokio::test]
    async fn worker_pair_opens_mode_chooser() {
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            PathBuf::from("/nonexistent/limina-agent-pair-test.sock"),
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx.send(Action::Pair).expect("queue pair");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ready = model
                    .lock()
                    .map(|model| {
                        model.visible
                            && model.view == View::Pairing
                            && model.pairing_mode == PairingMode::Choose
                    })
                    .unwrap_or(false);
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker opens pairing chooser");
        worker_handle.abort();
        let _ = worker_handle.await;
    }

    #[tokio::test]
    async fn worker_discover_opens_pairing_view() {
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            PathBuf::from("/nonexistent/limina-agent-discover-test.sock"),
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx.send(Action::Discover).expect("queue discover");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ready = model
                    .lock()
                    .map(|model| {
                        model.visible
                            && model.view == View::Pairing
                            && model.pairing_mode == PairingMode::JoinDevice
                            && model.discovery_busy
                    })
                    .unwrap_or(false);
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker opens pairing discovery view");
        worker_handle.abort();
        let _ = worker_handle.await;
    }

    #[test]
    fn pending_action_helpers_scope_enablement_to_the_inflight_action() {
        let cases = [
            (Action::Away, PendingAction::Away),
            (Action::ResumeNetwork, PendingAction::ResumeNetwork),
            (Action::Reconnect, PendingAction::Reconnect),
            (
                Action::Operate("00112233445566778899aabbccddeeff".to_owned()),
                PendingAction::Operate("00112233445566778899aabbccddeeff".to_owned()),
            ),
            (Action::ReleaseTarget, PendingAction::ReleaseTarget),
            (Action::TakeFocus, PendingAction::TakeFocus),
        ];
        for (action, pending) in &cases {
            assert_eq!(pending_action_for(action).as_ref(), Some(pending));
            let model = Model {
                pending_action: Some(pending.clone()),
                ..Default::default()
            };
            assert!(action_pending(&model, action));
            assert!(!action_enabled(&model, action));
            for (other, other_pending) in &cases {
                if pending != other_pending {
                    assert!(
                        action_enabled(&model, other),
                        "unrelated action {other:?} should stay enabled while {pending:?} pends"
                    );
                }
            }
        }
        let first = "00112233445566778899aabbccddeeff".to_owned();
        let second = "ffeeddccbbaa99887766554433221100".to_owned();
        let target_scoped = Model {
            pending_action: Some(PendingAction::Operate(first.clone())),
            ..Default::default()
        };
        assert!(!action_enabled(
            &target_scoped,
            &Action::Operate(first.clone())
        ));
        assert!(action_enabled(
            &target_scoped,
            &Action::Operate(second.clone())
        ));
        let idle = Model::default();
        assert!(action_enabled(&idle, &Action::Away));
        assert!(action_enabled(&idle, &Action::Show));
        assert_eq!(pending_action_for(&Action::Show), None);
        assert_eq!(pending_action_for(&Action::Refresh), None);
    }

    #[test]
    fn pending_action_success_notices_are_localized() {
        let remote = "02".repeat(16);
        let status = Status {
            local_peer_id: "01".repeat(16),
            local_name: Some("Studio".to_owned()),
            peers: vec![limina_ipc::PeerView {
                peer_id: remote.clone(),
                name: "Desk".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Status::default()
        };
        for lang in [Lang::En, Lang::Zh] {
            set_lang(lang);
            assert_eq!(
                pending_action_success_notice(&PendingAction::Away, &status),
                i18n::text(lang, Key::NoticeNetworkPaused)
            );
            assert_eq!(
                pending_action_success_notice(&PendingAction::ResumeNetwork, &status),
                i18n::text(lang, Key::NoticeNetworkResumed)
            );
            assert_eq!(
                pending_action_success_notice(&PendingAction::Reconnect, &status),
                i18n::text(lang, Key::NoticeReconnected)
            );
            assert_eq!(
                pending_action_success_notice(&PendingAction::ReleaseTarget, &status),
                i18n::text(lang, Key::NoticeReturnedLocal)
            );
            assert_eq!(
                pending_action_success_notice(&PendingAction::TakeFocus, &status),
                i18n::text(lang, Key::NoticeReturnedLocal)
            );
            let controlling =
                i18n::text(lang, Key::NoticeNowControlling).replace("{device}", "Desk");
            assert_eq!(
                pending_action_success_notice(&PendingAction::Operate(remote.clone()), &status),
                controlling
            );
        }
    }

    #[cfg(unix)]
    struct MockControl {
        requests:
            tokio::sync::mpsc::UnboundedReceiver<(String, tokio::sync::oneshot::Sender<Reply>)>,
        task: tokio::task::JoinHandle<()>,
    }

    #[cfg(unix)]
    impl MockControl {
        fn spawn(socket: &Path) -> Self {
            let listener =
                tokio::net::UnixListener::bind(socket).expect("bind mock control socket");
            let (tx, requests) = tokio::sync::mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                loop {
                    let (mut stream, line) = mock_accept_command(&listener).await;
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    if tx.send((line, reply_tx)).is_err() {
                        break;
                    }
                    if let Ok(reply) = reply_rx.await
                        && let Ok(text) = serde_json::to_string(&reply)
                    {
                        let _ = stream.write_all(text.as_bytes()).await;
                        let _ = stream.write_all(b"\n").await;
                        let _ = stream.flush().await;
                    }
                }
            });
            Self { requests, task }
        }

        async fn next(&mut self) -> (String, tokio::sync::oneshot::Sender<Reply>) {
            tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
                .await
                .expect("mock control request timeout")
                .expect("mock control request")
        }

        async fn expect_status(&mut self) {
            let (line, reply_tx) = self.next().await;
            assert!(
                line.contains("\"cmd\":\"status\""),
                "expected status refresh: {line}"
            );
            let _ = reply_tx.send(Reply::ok("status", Some(Status::default())));
        }
    }

    #[cfg(unix)]
    async fn exercise_pending_action(action: Action, pending: PendingAction, success: bool) {
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let mut server = MockControl::spawn(&socket);
        let status = Status {
            local_peer_id: "01".repeat(16),
            local_name: Some("Studio".to_owned()),
            peers: vec![limina_ipc::PeerView {
                peer_id: "02".repeat(16),
                name: "Desk".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Status::default()
        };
        let model = Arc::new(Mutex::new(Model {
            server: ServerState { status },
            notice: Some("stale notice".to_owned()),
            ..Default::default()
        }));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(action.clone())
            .expect("queue pending action");
        let (line, reply_tx) = server.next().await;
        assert!(
            line.contains(&match pending {
                PendingAction::Away => "\"cmd\":\"away\"".to_owned(),
                PendingAction::ResumeNetwork => "\"cmd\":\"resume_network\"".to_owned(),
                PendingAction::Reconnect => "\"cmd\":\"reconnect\"".to_owned(),
                PendingAction::Operate(_) => "\"cmd\":\"operate\"".to_owned(),
                PendingAction::ReleaseTarget => "\"cmd\":\"release_target\"".to_owned(),
                PendingAction::TakeFocus => "\"cmd\":\"take_focus\"".to_owned(),
            }),
            "unexpected request {line:?}"
        );
        assert_eq!(
            model.lock().expect("model mutex").pending_action.as_ref(),
            Some(&pending),
            "pending state must be set before awaiting the control reply"
        );
        let reply = if success {
            Reply::ok("ok", None)
        } else {
            Reply::coded(ReplyCode::NoActiveNetwork, "no active network")
        };
        let _ = reply_tx.send(reply);
        server.expect_status().await;
        {
            let model = model.lock().expect("model mutex");
            assert_eq!(model.pending_action, None);
            if success {
                let notice = model.notice.as_deref().expect("success notice");
                let expected = match &pending {
                    PendingAction::Away => [
                        i18n::text(Lang::En, Key::NoticeNetworkPaused).to_owned(),
                        i18n::text(Lang::Zh, Key::NoticeNetworkPaused).to_owned(),
                    ],
                    PendingAction::ResumeNetwork => [
                        i18n::text(Lang::En, Key::NoticeNetworkResumed).to_owned(),
                        i18n::text(Lang::Zh, Key::NoticeNetworkResumed).to_owned(),
                    ],
                    PendingAction::Reconnect => [
                        i18n::text(Lang::En, Key::NoticeReconnected).to_owned(),
                        i18n::text(Lang::Zh, Key::NoticeReconnected).to_owned(),
                    ],
                    PendingAction::Operate(_) => [
                        i18n::text(Lang::En, Key::NoticeNowControlling).replace("{device}", "Desk"),
                        i18n::text(Lang::Zh, Key::NoticeNowControlling).replace("{device}", "Desk"),
                    ],
                    PendingAction::ReleaseTarget | PendingAction::TakeFocus => [
                        i18n::text(Lang::En, Key::NoticeReturnedLocal).to_owned(),
                        i18n::text(Lang::Zh, Key::NoticeReturnedLocal).to_owned(),
                    ],
                };
                assert!(expected.iter().any(|value| value == notice));
                assert!(model.error.is_none());
            } else {
                let error = model.error.as_deref().expect("localized error");
                let expected = [
                    i18n::text(Lang::En, Key::ErrorCodeNoActiveNetwork).to_owned(),
                    i18n::text(Lang::Zh, Key::ErrorCodeNoActiveNetwork).to_owned(),
                ];
                assert!(expected.iter().any(|value| value == error));
                assert!(model.notice.is_none());
            }
        }
        worker_handle.abort();
        let _ = worker_handle.await;
        server.task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_actions_set_and_clear_for_each_success_and_failure() {
        let cases = [
            (Action::Away, PendingAction::Away),
            (Action::ResumeNetwork, PendingAction::ResumeNetwork),
            (Action::Reconnect, PendingAction::Reconnect),
            (
                Action::Operate("02".repeat(16)),
                PendingAction::Operate("02".repeat(16)),
            ),
            (Action::ReleaseTarget, PendingAction::ReleaseTarget),
            (Action::TakeFocus, PendingAction::TakeFocus),
        ];
        for (action, pending) in cases {
            exercise_pending_action(action.clone(), pending.clone(), true).await;
            exercise_pending_action(action, pending, false).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_actions_drop_duplicates_and_keep_unrelated_actions_usable() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let (request_tx, mut request_rx) =
            tokio::sync::mpsc::unbounded_channel::<(String, tokio::sync::oneshot::Sender<Reply>)>();
        let server_task = tokio::spawn(async move {
            loop {
                let (mut stream, line) = mock_accept_command(&listener).await;
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                if request_tx.send((line, reply_tx)).is_err() {
                    break;
                }
                if let Ok(reply) = reply_rx.await
                    && let Ok(text) = serde_json::to_string(&reply)
                {
                    let _ = stream.write_all(text.as_bytes()).await;
                    let _ = stream.write_all(b"\n").await;
                    let _ = stream.flush().await;
                }
            }
        });
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx.send(Action::Reconnect).expect("queue reconnect");
        let (line, reply_tx) = tokio::time::timeout(Duration::from_secs(5), request_rx.recv())
            .await
            .expect("reconnect request timeout")
            .expect("reconnect request");
        assert!(line.contains("\"cmd\":\"reconnect\""), "{line}");
        assert_eq!(
            model.lock().expect("model mutex").pending_action,
            Some(PendingAction::Reconnect)
        );

        actions_tx.send(Action::Reconnect).expect("queue duplicate");
        actions_tx
            .send(Action::Away)
            .expect("queue unrelated action");
        actions_tx
            .send(Action::Away)
            .expect("queue duplicate unrelated action");
        let duplicate_or_unrelated =
            tokio::time::timeout(Duration::from_millis(150), request_rx.recv()).await;
        assert!(
            duplicate_or_unrelated.is_err(),
            "duplicate or unrelated action dispatched before the pending action completed"
        );

        let _ = reply_tx.send(Reply::ok("ok", None));
        let (line, status_reply) = tokio::time::timeout(Duration::from_secs(5), request_rx.recv())
            .await
            .expect("status refresh timeout")
            .expect("status refresh");
        assert!(line.contains("\"cmd\":\"status\""), "{line}");
        let _ = status_reply.send(Reply::ok("status", Some(Status::default())));

        let (line, away_reply) = tokio::time::timeout(Duration::from_secs(5), request_rx.recv())
            .await
            .expect("unrelated action timeout")
            .expect("unrelated action");
        assert!(line.contains("\"cmd\":\"away\""), "{line}");
        assert_eq!(
            model.lock().expect("model mutex").pending_action,
            Some(PendingAction::Away)
        );
        let _ = away_reply.send(Reply::ok("ok", None));
        let (line, final_status) = tokio::time::timeout(Duration::from_secs(5), request_rx.recv())
            .await
            .expect("final status timeout")
            .expect("final status");
        assert!(line.contains("\"cmd\":\"status\""), "{line}");
        let _ = final_status.send(Reply::ok("status", Some(Status::default())));
        {
            let model = model.lock().expect("model mutex");
            assert_eq!(model.pending_action, None);
            let expected = [
                i18n::text(Lang::En, Key::NoticeNetworkPaused),
                i18n::text(Lang::Zh, Key::NoticeNetworkPaused),
            ];
            assert!(
                model
                    .notice
                    .as_deref()
                    .is_some_and(|notice| expected.contains(&notice))
            );
        }
        if let Ok(Some((line, extra_reply))) =
            tokio::time::timeout(Duration::from_millis(150), request_rx.recv()).await
        {
            assert!(
                line.contains("\"cmd\":\"status\""),
                "queued duplicate action was dispatched after the unrelated action completed: {line}"
            );
            let _ = extra_reply.send(Reply::ok("status", Some(Status::default())));
        }
        worker_handle.abort();
        let _ = worker_handle.await;
        server_task.abort();
    }

    #[test]
    fn code_is_grouped_for_display() {
        assert_eq!(grouped_code("12345678"), "1234 5678");
        assert_eq!(grouped_code("1234-5678"), "1234 5678");
        assert_eq!(grouped_code("１２３４　５６７８"), "1234 5678");
        assert_eq!(grouped_code("12345"), "1234 5");
        assert_eq!(grouped_code("123"), "123");
        assert_eq!(grouped_code("１２３"), "１２３");
    }

    #[test]
    fn peer_is_shortened() {
        set_lang(Lang::En);
        assert_eq!(peer_short(Some("0123456789abcdef")), "01234567…");
        assert_eq!(peer_short(None), t(Key::CommonNone));
    }

    #[test]
    fn device_names_resolve_and_disambiguate_duplicates() {
        set_lang(Lang::En);
        let local = "01".repeat(16);
        let studio = "02".repeat(16);
        let laptop = "03".repeat(16);
        let unnamed = "04".repeat(16);
        let status = Status {
            local_peer_id: local.clone(),
            local_name: Some("Studio".to_owned()),
            peers: vec![
                limina_ipc::PeerView {
                    peer_id: studio.clone(),
                    name: "Studio".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: true,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
                limina_ipc::PeerView {
                    peer_id: laptop.clone(),
                    name: "Laptop".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: true,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
                limina_ipc::PeerView {
                    peer_id: unnamed.clone(),
                    name: "Unnamed device".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: false,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
            ],
            ..Default::default()
        };
        let names = DeviceDirectory::from_status(&status);
        assert_eq!(names.label(&local), "Studio (0101)");
        assert_eq!(names.label(&studio), "Studio (0202)");
        assert_ne!(names.label(&local), names.label(&studio));
        assert_eq!(names.label(&laptop), "Laptop");
        assert_eq!(names.label(&unnamed), peer_short(Some(&unnamed)));
        assert_eq!(local_device_label(&status), "Studio (0101)");

        let mut active = status.clone();
        // local_peer_id already populated
        active.capture = "on".to_owned();
        assert_eq!(
            tray_status_label(&active),
            "Studio (0101) · Sharing keyboard and mouse"
        );

        let mut topology = limina_layout::Topology::empty(PeerId([1; 16]), "Studio");
        topology
            .upsert_node(PeerId([2; 16]), "Studio")
            .expect("remote node");
        let topology_names = DeviceDirectory::from_topology(&topology);
        let first = topology_names.label(&peer_hex(PeerId([1; 16])));
        let second = topology_names.label(&peer_hex(PeerId([2; 16])));
        assert_ne!(first, second);
        assert!(first.starts_with("Studio ("));
    }

    #[test]
    fn device_names_fall_back_when_unnamed() {
        set_lang(Lang::En);
        let local = "01".repeat(16);
        let remote = "02".repeat(16);
        let status = Status {
            local_peer_id: local.clone(),
            local_name: None,
            peers: vec![limina_ipc::PeerView {
                peer_id: remote.clone(),
                name: String::new(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Default::default()
        };
        let names = DeviceDirectory::from_status(&status);
        assert_eq!(names.label(&remote), peer_short(Some(&remote)));
        assert_eq!(names.label(""), "Unnamed device");
        assert_eq!(local_device_label(&status), "Unnamed device");
    }

    #[test]
    fn device_name_validation_matches_daemon_rules() {
        set_lang(Lang::En);
        for invalid in ["", "   ", "bad\nname"] {
            assert!(device_name_error(invalid).is_some(), "accepted {invalid:?}");
        }
        assert!(device_name_error(&"a".repeat(129)).is_some());
        assert!(device_name_error(" Studio ").is_none());
        for valid in ["node", "Paired", "limina"] {
            assert!(
                device_name_error(valid).is_none(),
                "ordinary word {valid:?} should be a valid device name"
            );
            assert_eq!(clean_device_name(Some(valid)), Some(valid.to_owned()));
        }
        assert_eq!(
            normalized_device_name(" Studio ").expect("valid device name"),
            "Studio"
        );
    }

    #[test]
    fn pinned_address_validation_and_draft_sync_match_daemon_rules() {
        set_lang(Lang::En);
        assert_eq!(
            validate_pinned_address(" 203.0.113.10:29381 ").expect("host port"),
            Some("203.0.113.10:29381".to_owned())
        );
        assert_eq!(
            validate_pinned_address("[2001:db8::1]:29381").expect("IPv6 host port"),
            Some("[2001:db8::1]:29381".to_owned())
        );
        assert_eq!(validate_pinned_address("   ").expect("empty clears"), None);
        for invalid in [
            "desk".to_owned(),
            "desk:".to_owned(),
            "desk:0".to_owned(),
            "desk:65536".to_owned(),
            "desk:99999".to_owned(),
            "2001:db8::1:29381".to_owned(),
            "[2001:db8::1]".to_owned(),
            "bad address:1".to_owned(),
            "bad\taddress:1".to_owned(),
            "bad\naddress:1".to_owned(),
            "a".repeat(257),
        ] {
            assert!(
                validate_pinned_address(&invalid).is_err(),
                "accepted {invalid:?}"
            );
        }

        let peer = "aa".repeat(16);
        let status = |pinned: Option<&str>| Status {
            peers: vec![limina_ipc::PeerView {
                peer_id: peer.clone(),
                name: "desk".to_owned(),
                address: None,
                pinned_address: pinned.map(str::to_owned),
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Status::default()
        };
        let previous = status(Some("203.0.113.10:29381"));
        let mut draft = UiDraftState::default();
        draft
            .peer_pinned_address_drafts
            .insert(peer.clone(), "203.0.113.10:29381".to_owned());
        let fresh = status(Some("203.0.113.20:29381"));
        draft.sync_peer_pinned_addresses(&previous, &fresh);
        assert_eq!(
            draft
                .peer_pinned_address_drafts
                .get(&peer)
                .map(String::as_str),
            Some("203.0.113.20:29381")
        );

        draft
            .peer_pinned_address_drafts
            .insert(peer.clone(), "203.0.113.99:29381".to_owned());
        let newer = status(Some("203.0.113.30:29381"));
        draft.sync_peer_pinned_addresses(&fresh, &newer);
        assert_eq!(
            draft
                .peer_pinned_address_drafts
                .get(&peer)
                .map(String::as_str),
            Some("203.0.113.99:29381")
        );
        draft.sync_peer_pinned_addresses(&newer, &Status::default());
        assert!(draft.peer_pinned_address_drafts.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn set_peer_pinned_address_updates_status_and_clears_draft() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let peer_id = "bb".repeat(16);
        let request_peer = peer_id.clone();
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(
                request,
                format!(
                    "{{\"cmd\":\"set_peer_pinned_address\",\"peer_id\":\"{request_peer}\",\"address\":\"203.0.113.10:29381\"}}\n"
                )
            );
            let status = Status {
                peers: vec![limina_ipc::PeerView {
                    peer_id: request_peer,
                    name: "desk".to_owned(),
                    address: Some("203.0.113.10:29381".to_owned()),
                    pinned_address: Some("203.0.113.10:29381".to_owned()),
                    connected: true,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                }],
                ..Default::default()
            };
            let reply = serde_json::to_string(&Reply::ok("saved", Some(status)))
                .expect("serialize pin reply")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write pin reply");
        });
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    peers: vec![limina_ipc::PeerView {
                        peer_id: peer_id.clone(),
                        name: "desk".to_owned(),
                        address: None,
                        pinned_address: None,
                        connected: true,
                        app_version: None,
                        rtt_ms: None,
                        rttvar_ms: None,
                    }],
                    ..Status::default()
                },
            },
            draft: UiDraftState {
                peer_pinned_address_drafts: [(peer_id.clone(), "unsaved".to_owned())].into(),
                ..Default::default()
            },
            ..Default::default()
        }));
        set_peer_pinned_address(
            &socket,
            &model,
            peer_id.clone(),
            Some(" 203.0.113.10:29381 ".to_owned()),
        )
        .await;
        server.await.expect("control server completes");
        {
            let model = model.lock().expect("model mutex");
            assert_eq!(
                model.server.status.peers[0].pinned_address.as_deref(),
                Some("203.0.113.10:29381")
            );
            assert!(
                !model
                    .draft
                    .peer_pinned_address_drafts
                    .contains_key(&peer_id)
            );
            assert_eq!(
                model.notice.as_deref(),
                Some(t(Key::NoticePinnedAddressUpdated))
            );
            assert!(model.error.is_none());
            assert!(!model.busy);
        }

        let invalid = Arc::new(Mutex::new(Model {
            draft: UiDraftState {
                peer_pinned_address_drafts: [(peer_id.clone(), "bad address:1".to_owned())].into(),
                ..Default::default()
            },
            ..Default::default()
        }));
        set_peer_pinned_address(
            Path::new("/nonexistent/limina-agent-test.sock"),
            &invalid,
            peer_id.clone(),
            Some("bad address:1".to_owned()),
        )
        .await;
        let invalid = invalid.lock().expect("model mutex");
        assert_eq!(
            invalid.error.as_deref(),
            Some(t(Key::ErrorPinnedAddressInvalid))
        );
        assert_eq!(
            invalid
                .draft
                .peer_pinned_address_drafts
                .get(&peer_id)
                .map(String::as_str),
            Some("bad address:1")
        );
        assert!(!invalid.busy);
    }

    #[test]
    fn network_name_validation_matches_daemon_rules() {
        set_lang(Lang::En);
        for invalid in ["", "   ", "bad\nname", "bad\tname", "bad\r"] {
            assert!(
                network_name_error(invalid).is_some(),
                "accepted {invalid:?}"
            );
        }
        assert!(network_name_error(&"a".repeat(129)).is_some());
        assert!(network_name_error(" Home ").is_none());
        assert_eq!(
            normalized_network_name(" Home ").expect("valid network name"),
            "Home"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn set_device_name_updates_status_and_clears_draft() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(
                request,
                "{\"cmd\":\"set_device_name\",\"name\":\"Studio\"}\n"
            );
            let status = Status {
                local_name: Some("Studio".to_owned()),
                ..Default::default()
            };
            let reply = serde_json::to_string(&Reply::ok("ok", Some(status)))
                .expect("serialize rename reply")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write rename reply");
        });
        let model = Arc::new(Mutex::new(Model {
            draft: UiDraftState {
                device_name_draft: Some("Studio".to_owned()),
                ..Default::default()
            },
            error: Some("old error".to_owned()),
            ..Default::default()
        }));
        set_device_name(&socket, &model, " Studio ".to_owned()).await;
        server.await.expect("control server completes");
        {
            let model = model.lock().expect("model mutex");
            assert_eq!(model.server.status.local_name.as_deref(), Some("Studio"));
            assert!(model.draft.device_name_draft.is_none());
            assert_eq!(
                model.notice.as_deref(),
                Some(t(Key::NoticeDeviceNameUpdated))
            );
            assert!(model.error.is_none());
            assert!(!model.busy);
        }

        let invalid = Arc::new(Mutex::new(Model {
            draft: UiDraftState {
                device_name_draft: Some("bad\nname".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }));
        set_device_name(
            Path::new("/nonexistent/limina-agent-test.sock"),
            &invalid,
            "bad\nname".to_owned(),
        )
        .await;
        let invalid = invalid.lock().expect("model mutex");
        assert_eq!(
            invalid.error.as_deref(),
            Some(t(Key::ErrorDeviceNameInvalid))
        );
        assert_eq!(
            invalid.draft.device_name_draft.as_deref(),
            Some("bad\nname")
        );
        assert!(!invalid.busy);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rename_network_updates_status_and_clears_draft() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(
                request,
                "{\"cmd\":\"network_rename\",\"id\":\"net-1\",\"name\":\"Office\"}\n"
            );
            let status = Status {
                active_network: Some("net-1".to_owned()),
                networks: vec![limina_ipc::NetworkView {
                    id: "net-1".to_owned(),
                    name: "Office".to_owned(),
                    active: true,
                    closed: false,
                    membership_epoch: 1,
                    members: Vec::new(),
                    topology: None,
                }],
                ..Default::default()
            };
            let reply = serde_json::to_string(&Reply::ok("ok", Some(status)))
                .expect("serialize rename reply")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write rename reply");
        });
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-1".to_owned()),
                    networks: vec![limina_ipc::NetworkView {
                        id: "net-1".to_owned(),
                        name: "Home".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: None,
                    }],
                    ..Default::default()
                },
            },
            draft: UiDraftState {
                network_name_draft: Some(" Office ".to_owned()),
                network_name_target: Some("net-1".to_owned()),
                ..Default::default()
            },
            error: Some("old error".to_owned()),
            ..Default::default()
        }));
        rename_network(&socket, &model, " Office ".to_owned()).await;
        server.await.expect("control server completes");
        let model = model.lock().expect("model mutex");
        assert_eq!(
            model
                .server
                .status
                .networks
                .first()
                .map(|network| network.name.as_str()),
            Some("Office")
        );
        assert!(model.draft.network_name_draft.is_none());
        assert!(model.draft.network_name_target.is_none());
        let expected_notice = i18n::format(Key::NoticeNetworkRenamed, &[("network", "Office")]);
        assert_eq!(model.notice.as_deref(), Some(expected_notice.as_str()));
        assert!(model.error.is_none());
        assert!(!model.busy);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rename_network_preserves_draft_on_local_and_daemon_errors() {
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-1".to_owned()),
                    ..Default::default()
                },
            },
            draft: UiDraftState {
                network_name_draft: Some("   ".to_owned()),
                network_name_target: Some("net-1".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }));
        rename_network(
            Path::new("/nonexistent/limina-agent-test.sock"),
            &model,
            "   ".to_owned(),
        )
        .await;
        {
            let model = model.lock().expect("model mutex");
            assert_eq!(
                model.error.as_deref(),
                Some(t(Key::ErrorNetworkNameInvalid))
            );
            assert_eq!(model.draft.network_name_draft.as_deref(), Some("   "));
            assert_eq!(model.draft.network_name_target.as_deref(), Some("net-1"));
            assert!(!model.busy);
        }

        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(
                request,
                "{\"cmd\":\"network_rename\",\"id\":\"net-1\",\"name\":\"Bad\"}\n"
            );
            let reply = serde_json::to_string(
                &Reply::coded(ReplyCode::InvalidSettings, "invalid network name")
                    .with_param("network", "net-1"),
            )
            .expect("serialize rename error")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write rename reply");
        });
        let daemon_error = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-1".to_owned()),
                    ..Default::default()
                },
            },
            draft: UiDraftState {
                network_name_draft: Some(" Bad ".to_owned()),
                network_name_target: Some("net-1".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }));
        rename_network(&socket, &daemon_error, " Bad ".to_owned()).await;
        server.await.expect("control server completes");
        let daemon_error = daemon_error.lock().expect("model mutex");
        assert_eq!(
            daemon_error.error.as_deref(),
            Some(t(Key::ErrorNetworkNameInvalid))
        );
        assert_eq!(
            daemon_error.draft.network_name_draft.as_deref(),
            Some(" Bad ")
        );
        assert_eq!(
            daemon_error.draft.network_name_target.as_deref(),
            Some("net-1")
        );
        assert!(!daemon_error.busy);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_preserves_network_name_draft() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(request, "{\"cmd\":\"status\"}\n");
            let status = Status {
                active_network: Some("net-1".to_owned()),
                networks: vec![limina_ipc::NetworkView {
                    id: "net-1".to_owned(),
                    name: "Home Updated".to_owned(),
                    active: true,
                    closed: false,
                    membership_epoch: 1,
                    members: Vec::new(),
                    topology: None,
                }],
                ..Default::default()
            };
            let reply = serde_json::to_string(&Reply::ok("status", Some(status)))
                .expect("serialize status reply")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write status reply");
        });
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-1".to_owned()),
                    networks: vec![limina_ipc::NetworkView {
                        id: "net-1".to_owned(),
                        name: "Home".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: None,
                    }],
                    ..Default::default()
                },
            },
            draft: UiDraftState {
                network_name_draft: Some("Unsaved".to_owned()),
                network_name_target: Some("net-1".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }));
        refresh(&socket, &model).await;
        server.await.expect("status server completes");
        let model = model.lock().expect("model mutex");
        assert_eq!(model.draft.network_name_draft.as_deref(), Some("Unsaved"));
        assert_eq!(model.draft.network_name_target.as_deref(), Some("net-1"));
        assert_eq!(
            model
                .server
                .status
                .networks
                .first()
                .map(|network| network.name.as_str()),
            Some("Home Updated")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_clears_stale_network_draft_when_active_changes() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(request, "{\"cmd\":\"status\"}\n");
            let status = Status {
                active_network: Some("net-2".to_owned()),
                networks: vec![limina_ipc::NetworkView {
                    id: "net-2".to_owned(),
                    name: "Office".to_owned(),
                    active: true,
                    closed: false,
                    membership_epoch: 1,
                    members: Vec::new(),
                    topology: None,
                }],
                ..Default::default()
            };
            let reply = serde_json::to_string(&Reply::ok("status", Some(status)))
                .expect("serialize status reply")
                + "\n";
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write status reply");
        });
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-1".to_owned()),
                    networks: vec![limina_ipc::NetworkView {
                        id: "net-1".to_owned(),
                        name: "Home".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: None,
                    }],
                    ..Default::default()
                },
            },
            draft: UiDraftState {
                network_name_draft: Some("Old Home".to_owned()),
                network_name_target: Some("net-1".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }));
        refresh(&socket, &model).await;
        server.await.expect("status server completes");
        let model = model.lock().expect("model mutex");
        assert!(model.draft.network_name_draft.is_none());
        assert!(model.draft.network_name_target.is_none());
        assert_eq!(model.server.status.active_network.as_deref(), Some("net-2"));
    }

    #[tokio::test]
    async fn rename_network_rejects_stale_target_without_mutating_new_active() {
        set_lang(Lang::En);
        let model = Arc::new(Mutex::new(Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-2".to_owned()),
                    networks: vec![limina_ipc::NetworkView {
                        id: "net-2".to_owned(),
                        name: "Office".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: None,
                    }],
                    ..Default::default()
                },
            },
            draft: UiDraftState {
                network_name_draft: Some("Home 2".to_owned()),
                network_name_target: Some("net-1".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }));
        rename_network(
            Path::new("/nonexistent/limina-agent-test.sock"),
            &model,
            "Home 2".to_owned(),
        )
        .await;
        let model = model.lock().expect("model mutex");
        assert_eq!(model.error.as_deref(), Some(t(Key::ErrorNetworkChanged)));
        assert!(model.draft.network_name_draft.is_none());
        assert!(model.draft.network_name_target.is_none());
        assert_eq!(model.server.status.active_network.as_deref(), Some("net-2"));
        assert_eq!(
            model
                .server
                .status
                .networks
                .first()
                .map(|network| network.name.as_str()),
            Some("Office")
        );
        assert!(!model.busy);
    }

    #[test]
    fn apply_server_status_preserves_inactive_network_rename_draft() {
        let mut model = Model {
            server: ServerState {
                status: Status {
                    active_network: Some("net-1".to_owned()),
                    networks: vec![limina_ipc::NetworkView {
                        id: "net-1".to_owned(),
                        name: "Home".to_owned(),
                        active: true,
                        closed: false,
                        membership_epoch: 1,
                        members: Vec::new(),
                        topology: None,
                    }],
                    ..Default::default()
                },
            },
            draft: UiDraftState {
                network_name_draft: Some("Office Draft".to_owned()),
                network_name_target: Some("net-2".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        };
        let status = Status {
            active_network: Some("net-1".to_owned()),
            networks: vec![
                limina_ipc::NetworkView {
                    id: "net-1".to_owned(),
                    name: "Home".to_owned(),
                    active: true,
                    closed: false,
                    membership_epoch: 1,
                    members: Vec::new(),
                    topology: None,
                },
                limina_ipc::NetworkView {
                    id: "net-2".to_owned(),
                    name: "Office".to_owned(),
                    active: false,
                    closed: false,
                    membership_epoch: 1,
                    members: Vec::new(),
                    topology: None,
                },
            ],
            ..Default::default()
        };
        apply_server_status(&mut model, status, None);
        assert_eq!(
            model.draft.network_name_draft.as_deref(),
            Some("Office Draft")
        );
        assert_eq!(model.draft.network_name_target.as_deref(), Some("net-2"));
    }

    fn test_discovered_peer(
        byte: u8,
        name: &str,
        ip: [u8; 4],
        pair_port: u16,
        network: Option<(&str, &str)>,
        pairing_active: bool,
        expires: Option<u64>,
    ) -> limina_discovery::Discovered {
        let mut announcement =
            limina_discovery::Announcement::node(PeerId([byte; 16]), name, 29381)
                .with_pair_port(pair_port)
                .with_network(
                    network.map(|(id, _)| id.to_owned()),
                    network.map(|(_, name)| name.to_owned()),
                );
        announcement.pairing_active = pairing_active;
        announcement.pairing_session_id = pairing_active.then(|| format!("{:032x}", byte as u64));
        announcement.pairing_expires_in_secs = expires;
        limina_discovery::Discovered {
            announcement,
            address: std::net::SocketAddr::from((ip, 29381)),
        }
    }

    #[test]
    fn pairing_address_defaults_port_for_hosts_and_ipv6() {
        assert!(normalize_pairing_address("").is_err());
        assert_eq!(
            normalize_pairing_address("192.0.2.10").expect("host"),
            "192.0.2.10:29382"
        );
        assert_eq!(
            normalize_pairing_address("desk.example").expect("domain"),
            "desk.example:29382"
        );
        assert_eq!(
            normalize_pairing_address("192.0.2.10:7420").expect("ipv4 port"),
            "192.0.2.10:7420"
        );
        assert_eq!(
            normalize_pairing_address(" limina://192.0.2.10:7420/ ").expect("prefixed"),
            "192.0.2.10:7420"
        );
        assert_eq!(
            normalize_pairing_address("192．0．2．10：7420").expect("fullwidth"),
            "192.0.2.10:7420"
        );
        assert_eq!(
            normalize_pairing_address("2001:db8::1").expect("bare ipv6"),
            "[2001:db8::1]:29382"
        );
        assert_eq!(
            normalize_pairing_address("[2001:db8::1]").expect("bracketed ipv6"),
            "[2001:db8::1]:29382"
        );
        assert_eq!(
            normalize_pairing_address("[2001:db8::1]:7420").expect("ipv6 port"),
            "[2001:db8::1]:7420"
        );
        assert!(normalize_pairing_address("192.0.2.10:0").is_err());
        assert!(normalize_pairing_address("192.0.2.10:70000").is_err());
        assert!(normalize_pairing_address("[::1").is_err());
    }

    #[test]
    fn pairing_discovery_keeps_only_active_remote_codes_and_auto_selects_unique() {
        let mut model = Model::default();
        model.server.status.local_peer_id = peer_hex(PeerId([1; 16]));
        let peers = vec![
            test_discovered_peer(1, "Local", [192, 0, 2, 1], 29382, None, true, Some(60)),
            test_discovered_peer(2, "Hidden", [192, 0, 2, 2], 29382, None, false, Some(60)),
            test_discovered_peer(
                3,
                "ThinkPad",
                [192, 0, 2, 10],
                29382,
                Some(("net-office", "Office")),
                true,
                Some(60),
            ),
            test_discovered_peer(
                3,
                "ThinkPad",
                [192, 0, 2, 11],
                29382,
                Some(("net-office", "Office")),
                true,
                Some(60),
            ),
            test_discovered_peer(4, "Expired", [192, 0, 2, 20], 29382, None, true, Some(0)),
        ];
        update_pairing_discovered(&mut model, peers);
        assert_eq!(model.discovered.len(), 1);
        assert_eq!(model.discovered[0].announcement.name, "ThinkPad");
        assert_eq!(model.address, "192.0.2.10:29382");
        assert_eq!(
            model.pairing_auto_address.as_deref(),
            Some("192.0.2.10:29382")
        );

        let mut manual = Model {
            address: "198.51.100.20:29382".to_owned(),
            ..Default::default()
        };
        update_pairing_discovered(
            &mut manual,
            vec![test_discovered_peer(
                3,
                "ThinkPad",
                [192, 0, 2, 10],
                29382,
                None,
                true,
                Some(60),
            )],
        );
        assert_eq!(manual.address, "198.51.100.20:29382");
        assert!(manual.pairing_auto_address.is_none());

        update_pairing_discovered(
            &mut model,
            vec![
                test_discovered_peer(3, "ThinkPad", [192, 0, 2, 10], 29382, None, true, Some(60)),
                test_discovered_peer(4, "Laptop", [192, 0, 2, 20], 29382, None, true, Some(60)),
            ],
        );
        assert_eq!(model.discovered.len(), 2);
        assert!(model.address.is_empty());
        assert!(model.pairing_auto_address.is_none());
    }

    #[test]
    fn pairing_incremental_discovery_merges_without_completing_round() {
        let mut model = Model {
            discovery_completed: true,
            ..Default::default()
        };
        merge_pairing_discovered(
            &mut model,
            test_discovered_peer(3, "ThinkPad", [192, 0, 2, 10], 29382, None, true, Some(60)),
        );
        assert_eq!(model.discovered.len(), 1);
        assert!(!model.discovery_completed);
        assert_eq!(model.address, "192.0.2.10:29382");
        merge_pairing_discovered(
            &mut model,
            test_discovered_peer(4, "Laptop", [192, 0, 2, 20], 29382, None, true, Some(60)),
        );
        assert_eq!(model.discovered.len(), 2);
        assert!(!model.discovery_completed);
        assert!(model.address.is_empty());
        let discovered = model.discovered.clone();
        update_pairing_discovered(&mut model, discovered);
        assert!(model.discovery_completed);
    }

    #[test]
    fn pairing_connect_plan_joins_selected_remote_or_local_network() {
        let mut model = Model::default();
        model.server.status.active_network = Some("net-home".to_owned());
        model.server.status.networks = vec![
            limina_ipc::NetworkView {
                id: "net-home".to_owned(),
                name: "Home".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            },
            limina_ipc::NetworkView {
                id: "net-office".to_owned(),
                name: "Office".to_owned(),
                active: false,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            },
        ];
        update_pairing_discovered(
            &mut model,
            vec![test_discovered_peer(
                3,
                "ThinkPad",
                [192, 0, 2, 10],
                29382,
                Some(("net-office", "Office")),
                true,
                Some(60),
            )],
        );
        let plan = pairing_connect_plan(&model, &model.address);
        assert_eq!(plan.expected_peer_id, Some(PeerId([3; 16])));
        assert_eq!(
            plan.expected_session_id.as_deref(),
            Some("00000000000000000000000000000003")
        );
        assert_eq!(
            plan.intent,
            limina_ipc::PairingTarget::JoinActiveNetwork {
                network_id: "net-office".to_owned()
            }
        );

        model.discovered[0].announcement.network_id = None;
        model.discovered[0].announcement.network_name = None;
        let plan = pairing_connect_plan(&model, &model.address);
        assert_eq!(
            plan.intent,
            limina_ipc::PairingTarget::JoinActiveNetwork {
                network_id: "net-home".to_owned()
            }
        );

        let manual = pairing_connect_plan(&model, "192.0.2.30");
        assert_eq!(manual.expected_peer_id, None);
        assert_eq!(manual.expected_session_id, None);
        assert_eq!(manual.intent, limina_ipc::PairingTarget::Auto);
    }

    #[test]
    fn default_model_is_hidden_status() {
        let model = Model::default();
        assert!(!model.visible);
        assert_eq!(model.view, View::Status);
    }

    #[test]
    fn set_view_and_begin_action_clear_transient_notices() {
        let mut model = Model {
            view: View::Layout,
            notice: Some("Network updated".to_owned()),
            error: Some("Old error".to_owned()),
            ..Default::default()
        };
        set_view(&mut model, View::Layout);
        assert_eq!(model.notice.as_deref(), Some("Network updated"));
        set_view(&mut model, View::Settings);
        assert_eq!(model.view, View::Settings);
        assert!(model.notice.is_none());
        assert_eq!(model.error.as_deref(), Some("Old error"));

        model.notice = Some("Saved".to_owned());
        begin_action(&mut model);
        assert!(model.notice.is_none());
        assert_eq!(model.error.as_deref(), Some("Old error"));

        model.discovery_busy = true;
        model.discovery_completed = true;
        model.discovered = vec![limina_discovery::Discovered {
            announcement: limina_discovery::Announcement::node(
                limina_proto::PeerId([2; 16]),
                "Laptop",
                29381,
            ),
            address: "192.0.2.20:29381".parse().expect("address"),
        }];
        reset_discovery(&mut model);
        assert!(!model.discovery_busy);
        assert!(!model.discovery_completed);
        assert!(model.discovered.is_empty());

        assert!(action_clears_notice(&Action::Submit {
            address: "host:29382".to_owned(),
            code: "12345678".to_owned(),
        }));
        assert!(action_clears_notice(&Action::PairingBack));
        assert!(!action_clears_notice(&Action::AutoResume));
        assert!(!action_clears_notice(&Action::Initialized(Err(
            "x".to_owned()
        ))));
        assert!(!action_clears_notice(&Action::Discovered {
            token: 1,
            result: Ok(Vec::new()),
        }));
        assert!(!action_clears_notice(&Action::PairStartResult {
            token: 1,
            result: Box::new(Err("stale".to_owned())),
        }));
        assert!(!action_clears_notice(&Action::PairConnectResult {
            token: 1,
            result: Box::new(Err("stale".to_owned())),
        }));
    }

    #[test]
    fn pairing_expiry_and_cooldown_helpers_cover_daemon_lifecycle() {
        assert!(pairing_error_is_expired("pairing code expired"));
        assert!(!pairing_error_is_expired("pairing handshake timed out"));
        let cooldown = Reply::coded(ReplyCode::PairingCooldown, "wait").with_param("seconds", "7");
        assert_eq!(pairing_cooldown_wait_seconds(&cooldown), Some(8));
        let fallback = Reply::coded(ReplyCode::PairingCooldown, "wait");
        assert_eq!(pairing_cooldown_wait_seconds(&fallback), Some(11));
        let failed = Reply::coded(ReplyCode::PairingFailed, "failed");
        assert_eq!(pairing_cooldown_wait_seconds(&failed), None);
    }

    #[test]
    fn paired_device_count_excludes_this_device() {
        let local = "01".repeat(16);
        let remote = "02".repeat(16);
        let status = Status {
            local_peer_id: local.clone(),
            ..Default::default()
        };
        assert_eq!(paired_device_count(&status), 0);

        let mut with_peer = status.clone();
        with_peer.peers = vec![limina_ipc::PeerView {
            peer_id: remote.clone(),
            name: "Laptop".to_owned(),
            address: None,
            pinned_address: None,
            connected: true,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        }];
        assert_eq!(paired_device_count(&with_peer), 1);

        let mut with_local_in_peer_list = with_peer.clone();
        with_local_in_peer_list.peers.push(limina_ipc::PeerView {
            peer_id: local.clone(),
            name: "Studio".to_owned(),
            address: None,
            pinned_address: None,
            connected: true,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        });
        assert_eq!(paired_device_count(&with_local_in_peer_list), 1);

        let mut with_topology = status.clone();
        with_topology.topology = Some(limina_proto::TopologyAnnounce {
            revision: 1,
            author: limina_proto::PeerId([1; 16]),
            nodes: vec![
                limina_proto::TopologyNode {
                    peer: limina_proto::PeerId([1; 16]),
                    name: "Studio".to_owned(),
                    x: 0,
                    y: 0,
                    presence: Default::default(),
                    hidden_outputs: Vec::new(),
                },
                limina_proto::TopologyNode {
                    peer: limina_proto::PeerId([2; 16]),
                    name: "Laptop".to_owned(),
                    x: 100,
                    y: 0,
                    presence: Default::default(),
                    hidden_outputs: Vec::new(),
                },
            ],
            edges: Vec::new(),
            aligned: false,
            alignments: Vec::new(),
        });
        assert_eq!(paired_device_count(&with_topology), 1);
    }

    #[test]
    fn home_state_classification_covers_offline_welcome_single_and_multi() {
        set_lang(Lang::En);
        let offline = Model::default();
        assert_eq!(status_home_state(&offline), StatusHomeState::Offline);

        let mut welcome = Model::default();
        welcome.server.status.local_peer_id = "01".repeat(16);
        assert_eq!(status_home_state(&welcome), StatusHomeState::Welcome);

        let mut single = welcome.clone();
        single.server.status.active_network = Some("net-1".to_owned());
        assert_eq!(status_home_state(&single), StatusHomeState::SingleDevice);

        let mut multi = single;
        multi.server.status.peers = vec![limina_ipc::PeerView {
            peer_id: "02".repeat(16),
            name: "Laptop".to_owned(),
            address: None,
            pinned_address: None,
            connected: true,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        }];
        assert_eq!(status_home_state(&multi), StatusHomeState::MultiDevice);

        assert_eq!(
            offline_primary_action_for(false, false),
            OfflinePrimaryAction::StartService
        );
        assert_eq!(
            offline_primary_action_for(true, true),
            OfflinePrimaryAction::StartService
        );
        assert_eq!(
            offline_primary_action_for(true, false),
            OfflinePrimaryAction::StartPortableNode
        );
        let default_model = Model::default();
        assert_eq!(
            offline_primary_action(&default_model),
            if cfg!(windows) {
                OfflinePrimaryAction::StartPortableNode
            } else {
                OfflinePrimaryAction::StartService
            }
        );
        let installed_model = Model {
            windows_service_installed: true,
            ..Model::default()
        };
        assert_eq!(
            offline_primary_action(&installed_model),
            OfflinePrimaryAction::StartService
        );
    }
    #[test]
    fn pretty_key_formats_media_numpad_and_side_modifiers() {
        let super_left = if cfg!(windows) { "LWin" } else { "LSuper" };
        let super_right = if cfg!(windows) { "RWin" } else { "RSuper" };
        assert_eq!(pretty_key("lsuper"), super_left);
        assert_eq!(pretty_key("rsuper"), super_right);
        assert_eq!(pretty_key("LCtrl"), "LCtrl");
        assert_eq!(pretty_key("rshift"), "RShift");
        for (raw, expected) in [
            ("kp0", "Num 0"),
            ("kp9", "Num 9"),
            ("kpasterisk", "Num *"),
            ("kpslash", "Num /"),
            ("kpminus", "Num -"),
            ("kpplus", "Num +"),
            ("kpdot", "Num ."),
            ("kpenter", "Num Enter"),
            ("capslock", "Caps"),
            ("printscreen", "PrtSc"),
            ("scrolllock", "ScrLk"),
            ("pause", "Pause"),
            ("menu", "Menu"),
            ("volumedown", "Vol-"),
            ("volumeup", "Vol+"),
            ("mute", "Mute"),
            ("playpause", "Play/Pause"),
            ("prevsong", "Prev"),
            ("nextsong", "Next"),
            ("stopcd", "Stop"),
        ] {
            assert_eq!(pretty_key(raw), expected, "{raw}");
        }
    }

    #[test]
    fn shortcut_rows_validate_conflicts_and_reserved_keys() {
        set_lang(Lang::En);
        let mut rows = vec![ShortcutRow::from_chord("a+b+c")];
        assert_eq!(shortcut_row_errors(&rows), vec![None]);
        rows.push(ShortcutRow::from_chord("c+b+a"));
        assert!(
            shortcut_row_errors(&rows)[1]
                .as_deref()
                .is_some_and(|error| error == t(Key::SettingsShortcutDuplicate))
        );
        rows[1] = ShortcutRow::from_chord("printscreen");
        assert!(
            shortcut_row_errors(&rows)[1]
                .as_deref()
                .is_some_and(|error| error.contains("Reserved by the system"))
        );
        rows[1] = ShortcutRow::default();
        assert!(shortcut_row_errors(&rows)[1].is_some());
    }

    #[test]
    fn emergency_labels_cover_fallbacks_and_modes() {
        set_lang(Lang::En);
        let default = Status::default();
        assert_eq!(
            emergency_shortcut_label(&default),
            "LCtrl + LAlt + LShift + F12"
        );
        assert_eq!(emergency_trigger_label(&default), "Press once");

        let f12 = Status {
            emergency_shortcut: String::new(),
            emergency_single_key: true,
            emergency_trigger_mode: String::new(),
            emergency_hold_ms: 800,
            ..Status::default()
        };
        assert_eq!(emergency_shortcut_label(&f12), "F12");
        assert_eq!(emergency_trigger_label(&f12), "Press once");

        let rshift = Status {
            emergency_shortcut: "RShift".to_owned(),
            emergency_trigger_mode: "hold".to_owned(),
            emergency_hold_ms: 800,
            ..Status::default()
        };
        assert_eq!(emergency_shortcut_label(&rshift), "RShift");
        assert_eq!(emergency_trigger_label(&rshift), "Hold for 800 ms");

        let multi = Status {
            emergency_shortcut: "RShift".to_owned(),
            emergency_trigger_mode: "multi_tap".to_owned(),
            emergency_tap_count: 3,
            emergency_double_tap_ms: 250,
            emergency_allow_inactive: true,
            ..Status::default()
        };
        assert_eq!(emergency_shortcut_label(&multi), "RShift");
        assert_eq!(
            emergency_trigger_label(&multi),
            "Press 3 times (250 ms apart) · Also works while paused or locked"
        );
    }

    #[test]
    fn model_sync_builds_emergency_patch_and_preserves_active_edits() {
        set_lang(Lang::En);
        let status = Status {
            emergency_shortcut: "F12".to_owned(),
            emergency_single_key: true,
            emergency_trigger_mode: "multi_tap".to_owned(),
            emergency_tap_count: 3,
            emergency_hold_ms: 800,
            emergency_double_tap_ms: 250,
            emergency_allow_inactive: true,
            ..Status::default()
        };
        let mut receiver = ReceiverSettings::from_status(&status);
        assert_eq!(receiver.emergency_shortcut.chord(), "F12");
        assert_eq!(receiver.emergency_trigger_mode, "multi_tap");
        let patch = receiver.emergency_patch().expect("valid emergency patch");
        assert_eq!(patch.emergency_shortcut.as_deref(), Some("F12"));
        assert_eq!(patch.emergency_single_key, Some(true));
        assert_eq!(patch.emergency_trigger_mode.as_deref(), Some("multi_tap"));
        assert_eq!(patch.emergency_tap_count, Some(3));
        assert_eq!(patch.emergency_hold_ms, Some(800));
        assert_eq!(patch.emergency_double_tap_ms, Some(250));
        assert_eq!(patch.emergency_allow_inactive, Some(true));

        let mut inconsistent = receiver.clone();
        inconsistent.emergency_single_key = true;
        inconsistent.emergency_shortcut = ShortcutRow::from_chord("Ctrl+F12");
        assert!(inconsistent.emergency_settings_error().is_some());

        receiver.emergency_hold_ms = 900;
        let mut updated = status.clone();
        updated.emergency_hold_ms = 900;
        receiver.sync_after_patch(&updated, &patch);
        assert_eq!(
            receiver.emergency_hold_ms, 900,
            "newer local edit must not be overwritten"
        );

        let mut receiver = ReceiverSettings::from_status(&status);
        let patch = receiver.emergency_patch().expect("valid emergency patch");
        let mut updated = status.clone();
        updated.emergency_hold_ms = 1000;
        receiver.sync_after_patch(&updated, &patch);
        assert_eq!(
            receiver.emergency_hold_ms, 1000,
            "matching submitted patch syncs daemon status"
        );
    }

    #[test]
    fn admin_windows_setting_syncs_without_clobbering_newer_edits() {
        set_lang(Lang::En);
        let status = Status {
            allow_admin_windows: true,
            remote_unlock: true,
            ..Status::default()
        };
        let mut receiver = ReceiverSettings::from_status(&status);
        assert!(receiver.allow_admin_windows);
        assert!(receiver.remote_unlock);

        let patch = SettingsPatch {
            allow_admin_windows: Some(true),
            ..SettingsPatch::default()
        };
        let mut updated = status.clone();
        updated.allow_admin_windows = false;
        receiver.allow_admin_windows = false;
        receiver.sync_after_patch(&updated, &patch);
        assert!(
            !receiver.allow_admin_windows,
            "submitted field syncs from daemon status"
        );

        let mut newer = ReceiverSettings::from_status(&status);
        newer.allow_admin_windows = false;
        newer.sync_after_patch(&updated, &patch);
        assert!(!newer.allow_admin_windows, "newer local edit is preserved");
    }

    #[test]
    fn shake_to_locate_defaults_true_and_syncs_from_status_and_patch() {
        assert!(ReceiverSettings::default().shake_to_locate);
        let status = Status {
            shake_to_locate: false,
            ..Status::default()
        };
        assert!(!ReceiverSettings::from_status(&status).shake_to_locate);

        let mut receiver = ReceiverSettings::from_status(&Status::default());
        let patch = SettingsPatch {
            shake_to_locate: Some(false),
            ..SettingsPatch::default()
        };
        let updated = Status {
            shake_to_locate: false,
            ..Status::default()
        };
        receiver.shake_to_locate = false;
        receiver.sync_after_patch(&updated, &patch);
        assert!(!receiver.shake_to_locate);

        let mut newer = ReceiverSettings::from_status(&Status::default());
        newer.shake_to_locate = true;
        newer.sync_after_patch(&updated, &patch);
        assert!(newer.shake_to_locate);

        let previous = ReceiverSettings::from_status(&Status::default());
        let fresh = ReceiverSettings::from_status(&updated);
        let mut edited = ReceiverSettings::from_status(&Status::default());
        edited.shake_to_locate = false;
        assert!(!edited.sync_from_server(&previous, &fresh));
        assert!(!edited.shake_to_locate);
    }

    #[test]
    fn touchpad_capture_defaults_true_and_syncs_from_status_and_patch() {
        set_lang(Lang::En);
        assert!(ReceiverSettings::default().capture_linux_touchpad);
        let status = Status {
            capture_linux_touchpad: false,
            ..Status::default()
        };
        assert!(
            !ReceiverSettings::from_status(&status).capture_linux_touchpad,
            "status false must reach the receiver buffer"
        );

        let mut receiver = ReceiverSettings::from_status(&Status::default());
        let patch = SettingsPatch {
            capture_linux_touchpad: Some(false),
            ..SettingsPatch::default()
        };
        let updated = Status {
            capture_linux_touchpad: false,
            ..Status::default()
        };
        receiver.capture_linux_touchpad = false;
        receiver.sync_after_patch(&updated, &patch);
        assert!(
            !receiver.capture_linux_touchpad,
            "submitted field syncs from daemon status"
        );

        let mut newer = ReceiverSettings::from_status(&Status::default());
        newer.capture_linux_touchpad = true;
        newer.sync_after_patch(&updated, &patch);
        assert!(
            newer.capture_linux_touchpad,
            "newer local edit is preserved"
        );
    }

    #[test]
    fn peer_scroll_settings_sync_validate_and_preserve_edits() {
        set_lang(Lang::En);
        let defaults = ReceiverSettings::default();
        assert!(defaults.peer_scroll_scales.is_empty());
        assert!(defaults.peer_natural_scroll.is_empty());
        let peer = "aa".repeat(16);
        let other = "bb".repeat(16);
        let status = Status {
            pointer_scale_milli: 1000,
            peer_scroll_scales: std::collections::BTreeMap::from([(peer.clone(), 1250)]),
            peer_natural_scroll: std::collections::BTreeMap::from([(peer.clone(), true)]),
            ..Status::default()
        };
        let mut receiver = ReceiverSettings::from_status(&status);
        assert_eq!(receiver.peer_scroll_scales.get(&peer), Some(&1250));
        assert_eq!(receiver.peer_natural_scroll.get(&peer), Some(&true));

        let patch = SettingsPatch {
            peer_scroll_scales: Some(std::collections::BTreeMap::from([(peer.clone(), 750)])),
            peer_natural_scroll: Some(std::collections::BTreeMap::from([(peer.clone(), false)])),
            ..SettingsPatch::default()
        };
        let updated = Status {
            pointer_scale_milli: 1000,
            peer_scroll_scales: std::collections::BTreeMap::from([(peer.clone(), 750)]),
            peer_natural_scroll: std::collections::BTreeMap::from([(peer.clone(), false)]),
            ..Status::default()
        };
        receiver.peer_scroll_scales.insert(peer.clone(), 750);
        receiver.peer_natural_scroll.insert(peer.clone(), false);
        receiver.sync_after_patch(&updated, &patch);
        assert_eq!(receiver.peer_scroll_scales.get(&peer), Some(&750));
        assert_eq!(receiver.peer_natural_scroll.get(&peer), Some(&false));

        let mut newer = ReceiverSettings::from_status(&status);
        let previous = newer.clone();
        let fresh = ReceiverSettings::from_status(&updated);
        assert!(!newer.sync_from_server(&previous, &fresh));
        assert_eq!(newer.peer_scroll_scales.get(&peer), Some(&750));
        assert_eq!(newer.peer_natural_scroll.get(&peer), Some(&false));

        let mut edited = ReceiverSettings::from_status(&status);
        edited.peer_scroll_scales.insert(peer.clone(), 3000);
        let previous = ReceiverSettings::from_status(&status);
        assert!(edited.sync_from_server(&previous, &fresh));
        assert_eq!(edited.peer_scroll_scales.get(&peer), Some(&3000));
        assert_eq!(edited.peer_natural_scroll.get(&peer), Some(&false));

        for bad in [0, 199, 5001] {
            receiver.peer_scroll_scales.insert(other.clone(), bad);
            assert!(
                receiver.boundary_settings_error().is_some(),
                "scroll speed {bad} must be rejected"
            );
        }
        receiver.peer_scroll_scales.insert(other.clone(), 200);
        let boundary_error = receiver.boundary_settings_error();
        assert!(boundary_error.is_none(), "{boundary_error:?}");
        receiver.peer_scroll_scales.insert(other.clone(), 5000);
        assert!(receiver.boundary_settings_error().is_none());
        for bad_peer in ["not-a-peer".to_owned(), "0g".repeat(16)] {
            receiver.peer_scroll_scales.insert(bad_peer.clone(), 1000);
            assert!(receiver.boundary_settings_error().is_some());
            receiver.peer_scroll_scales.remove(&bad_peer);
            receiver.peer_natural_scroll.insert(bad_peer.clone(), true);
            assert!(receiver.boundary_settings_error().is_some());
            receiver.peer_natural_scroll.remove(&bad_peer);
        }
    }

    #[test]
    fn emergency_and_blocked_guardrails_reject_unsafe_and_conflicting_shortcuts() {
        set_lang(Lang::En);
        let mut receiver = ReceiverSettings {
            emergency_shortcut: ShortcutRow::from_chord("Ctrl+Alt+Shift+F12"),
            ..ReceiverSettings::default()
        };
        for key in ["a", "1", "space", "enter", "backspace", "tab", "esc", "up"] {
            receiver.emergency_shortcut = ShortcutRow::from_chord(key);
            assert!(
                receiver.emergency_settings_error().is_some(),
                "single-key emergency {key} must be rejected"
            );
        }
        receiver.emergency_shortcut = ShortcutRow::from_chord("F12");
        assert!(receiver.emergency_settings_error().is_none());
        receiver.emergency_shortcut = ShortcutRow::from_chord("Ctrl+Alt+Shift+F12");
        assert!(receiver.emergency_settings_error().is_none());
        for bad_hold in [299, 3001] {
            let mut invalid = receiver.clone();
            invalid.emergency_hold_ms = bad_hold;
            assert!(invalid.emergency_settings_error().is_some());
        }
        for bad_taps in [1, 6] {
            let mut invalid = receiver.clone();
            invalid.emergency_tap_count = bad_taps;
            assert!(invalid.emergency_settings_error().is_some());
        }
        let emergency_chord = receiver.emergency_shortcut.chord();
        let rows = vec![
            ShortcutRow::from_chord("a"),
            ShortcutRow::from_chord("Ctrl+Alt+Shift+F12"),
            ShortcutRow::from_chord("F12"),
            ShortcutRow::from_chord("Ctrl+Shift+A"),
        ];
        let errors = shortcut_row_errors_with_emergency(&rows, Some(&emergency_chord));
        assert!(
            errors[0].is_some(),
            "single-key letter blocked shortcut must be rejected"
        );
        assert!(
            errors[1].is_some(),
            "equal emergency shortcut must be rejected"
        );
        assert!(
            errors[2].is_some(),
            "covering emergency shortcut must be rejected"
        );
        assert!(errors[3].is_none());
        let mut boundary = ReceiverSettings::default();
        for bad_pointer in [0, 199, 5001] {
            boundary.pointer_scale_milli = bad_pointer;
            assert!(boundary.boundary_settings_error().is_some());
        }
        boundary.pointer_scale_milli = 200;
        assert!(boundary.boundary_settings_error().is_none());
        boundary.pointer_scale_milli = 5000;
        assert!(boundary.boundary_settings_error().is_none());
        boundary.corner_deadzone_px = 129;
        assert!(boundary.boundary_settings_error().is_some());
    }

    #[test]
    fn conflict_and_watchdog_status_sync_and_patch_round_trip() {
        set_lang(Lang::En);
        let status = Status {
            conflict_mode: "blend".to_owned(),
            conflict_cooldown_ms: 2200,
            conflict_pointer_preempts: true,
            watchdog_enabled: true,
            watchdog_timeout_ms: 3000,
            watchdog_threshold: 3,
            ..Status::default()
        };
        let receiver = ReceiverSettings::from_status(&status);
        assert_eq!(receiver.conflict_mode, "blend");
        assert_eq!(receiver.conflict_cooldown_ms, 2200);
        assert!(receiver.conflict_pointer_preempts);
        assert!(receiver.watchdog_enabled);
        assert_eq!(receiver.watchdog_timeout_ms, 3000);
        assert_eq!(receiver.watchdog_threshold, 3);

        let patch = receiver
            .conflict_watchdog_patch()
            .expect("valid conflict/watchdog patch");
        assert_eq!(patch.conflict_mode.as_deref(), Some("blend"));
        assert_eq!(patch.conflict_cooldown_ms, Some(2200));
        assert_eq!(patch.conflict_pointer_preempts, Some(true));
        assert_eq!(patch.watchdog_enabled, Some(true));
        assert_eq!(patch.watchdog_timeout_ms, Some(3000));
        assert_eq!(patch.watchdog_threshold, Some(3));
    }

    #[test]
    fn conflict_and_watchdog_validation_rejects_invalid_values() {
        set_lang(Lang::En);
        let mut receiver = ReceiverSettings {
            conflict_mode: "invalid".to_owned(),
            ..Default::default()
        };
        assert!(receiver.conflict_watchdog_settings_error().is_some());
        receiver.conflict_mode = "exclusive".to_owned();
        receiver.conflict_cooldown_ms = 10_001;
        assert!(receiver.conflict_watchdog_settings_error().is_some());
        receiver.conflict_cooldown_ms = 0;
        receiver.watchdog_timeout_ms = 499;
        assert!(receiver.conflict_watchdog_settings_error().is_some());
        receiver.watchdog_timeout_ms = 60_001;
        assert!(receiver.conflict_watchdog_settings_error().is_some());
        receiver.watchdog_timeout_ms = 500;
        receiver.watchdog_threshold = 0;
        assert!(receiver.conflict_watchdog_settings_error().is_some());
        receiver.watchdog_threshold = 101;
        assert!(receiver.conflict_watchdog_settings_error().is_some());
        receiver.watchdog_threshold = 1;
        receiver.conflict_mode = "blend".to_owned();
        receiver.conflict_cooldown_ms = 10_000;
        receiver.watchdog_timeout_ms = 60_000;
        assert!(receiver.conflict_watchdog_settings_error().is_none());
        assert!(receiver.conflict_watchdog_patch().is_ok());
    }

    #[test]
    fn conflict_and_watchdog_sync_preserves_unsent_edits() {
        set_lang(Lang::En);
        let status = Status {
            conflict_mode: "exclusive".to_owned(),
            conflict_cooldown_ms: 1500,
            conflict_pointer_preempts: false,
            watchdog_enabled: true,
            watchdog_timeout_ms: 2000,
            watchdog_threshold: 6,
            ..Status::default()
        };
        let mut receiver = ReceiverSettings::from_status(&status);
        let patch = receiver.conflict_watchdog_patch().expect("valid patch");
        receiver.conflict_cooldown_ms = 8888;
        receiver.watchdog_threshold = 9;
        let mut refreshed = status.clone();
        refreshed.watchdog_timeout_ms = 3000;
        receiver.sync_after_patch(&refreshed, &patch);
        assert_eq!(
            receiver.conflict_cooldown_ms, 8888,
            "unsent edit must survive refresh"
        );
        assert_eq!(
            receiver.watchdog_threshold, 9,
            "unsent edit must survive refresh"
        );
        assert_eq!(
            receiver.watchdog_timeout_ms, 3000,
            "submitted fields still sync from daemon status"
        );
        assert_eq!(receiver.conflict_mode, "exclusive");

        let mut receiver = ReceiverSettings::from_status(&status);
        let patch = receiver.conflict_watchdog_patch().expect("valid patch");
        let mut updated = status.clone();
        updated.conflict_mode = "blend".to_owned();
        updated.watchdog_timeout_ms = 3000;
        receiver.sync_after_patch(&updated, &patch);
        assert_eq!(receiver.conflict_mode, "blend");
        assert_eq!(receiver.watchdog_timeout_ms, 3000);
    }

    #[test]
    fn status_summary_formats_conflict_mode_and_watchdog() {
        set_lang(Lang::En);
        let blend = Status {
            conflict_mode: "blend".to_owned(),
            watchdog_enabled: true,
            watchdog_last_action: "focus ping-pong".to_owned(),
            ..Status::default()
        };
        assert_eq!(conflict_mode_label(&blend), "Allow at the same time");
        assert_eq!(
            watchdog_summary_label(&blend),
            "Automatic recovery on · Last time: control switched back and forth"
        );
        assert_eq!(
            input_policy_summary_label(&blend),
            "Allow at the same time · Automatic recovery on · Last time: control switched back and forth"
        );
        let off = Status {
            conflict_mode: "exclusive".to_owned(),
            watchdog_enabled: false,
            ..Status::default()
        };
        assert_eq!(
            input_policy_summary_label(&off),
            "One device at a time · Automatic recovery off"
        );
        let default = Status::default();
        assert_eq!(
            input_policy_summary_label(&default),
            "One device at a time · Automatic recovery off"
        );
        let enabled = Status {
            watchdog_enabled: true,
            ..Status::default()
        };
        assert_eq!(
            input_policy_summary_label(&enabled),
            "One device at a time · Automatic recovery on"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_preserves_unsent_conflict_and_watchdog_edits_in_settings() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let status = Status {
            connected: true,
            conflict_mode: "blend".to_owned(),
            conflict_cooldown_ms: 2200,
            conflict_pointer_preempts: true,
            watchdog_enabled: true,
            watchdog_timeout_ms: 3000,
            watchdog_threshold: 3,
            ..Status::default()
        };
        let line = serde_json::to_string(&Reply::ok("ok", Some(status)))
            .expect("serialize status reply")
            + "\n";
        let server = tokio::spawn(async move {
            let (mut stream, request) = mock_accept_command(&listener).await;
            assert_eq!(request, "{\"cmd\":\"status\"}\n");
            stream
                .write_all(line.as_bytes())
                .await
                .expect("write status reply");
        });
        let mut model = Model {
            view: View::Settings,
            ..Default::default()
        };
        model.server.status.local_peer_id = "01".repeat(16);
        model.server.status.conflict_mode = "blend".to_owned();
        model.draft.receiver.conflict_mode = "exclusive".to_owned();
        model.draft.receiver.conflict_cooldown_ms = 7777;
        model.draft.receiver.watchdog_threshold = 9;
        let model = Arc::new(Mutex::new(model));
        refresh(&socket, &model).await;
        server.await.expect("control server completes");
        let model = model.lock().expect("model mutex");
        assert_eq!(model.server.status.conflict_mode, "blend");
        assert_eq!(model.draft.receiver.conflict_mode, "exclusive");
        assert_eq!(model.draft.receiver.conflict_cooldown_ms, 7777);
        assert_eq!(model.draft.receiver.watchdog_threshold, 9);
        assert_eq!(
            model.draft.receiver.watchdog_timeout_ms, 3000,
            "unedited settings must follow a fresh authoritative snapshot"
        );
    }

    #[test]
    fn tray_actions_route_safely_and_gate_offline() {
        let online = Model {
            server: ServerState {
                status: Status {
                    local_peer_id: "01".repeat(16),
                    ..Default::default()
                },
            },
            ..Default::default()
        };
        let offline = Model::default();
        let disconnected = Model {
            server: ServerState {
                status: online.server.status.clone(),
            },
            link_error: Some("offline".to_owned()),
            ..Default::default()
        };
        assert!(service_online(&online));
        assert!(!service_online(&offline));
        assert!(!service_online(&disconnected));

        for action in [
            TrayAction::Show,
            TrayAction::Discover,
            TrayAction::Layout,
            TrayAction::Quit,
        ] {
            assert!(action.enabled(false), "{action:?} should work offline");
        }
        for action in [
            TrayAction::ToggleCapture,
            TrayAction::TakeFocus,
            TrayAction::AddDevice,
            TrayAction::Reconnect,
        ] {
            assert!(
                !action.enabled(false),
                "{action:?} should be disabled offline"
            );
            assert!(action.enabled(true), "{action:?} should be enabled online");
        }

        assert!(matches!(TrayAction::Show.action(false), Action::Show));
        assert!(matches!(
            TrayAction::Discover.action(false),
            Action::Discover
        ));
        assert!(matches!(
            TrayAction::Layout.action(false),
            Action::ShowLayout
        ));
        assert!(matches!(
            TrayAction::Reconnect.action(false),
            Action::Reconnect
        ));
        assert!(matches!(TrayAction::AddDevice.action(false), Action::Pair));
        assert!(matches!(
            TrayAction::ToggleCapture.action(false),
            Action::Resume
        ));
        assert!(matches!(
            TrayAction::ToggleCapture.action(true),
            Action::Suspend
        ));
        assert!(matches!(
            TrayAction::TakeFocus.action(false),
            Action::TakeFocus
        ));
        assert!(matches!(
            TrayAction::Quit.action(false),
            Action::RequestExit
        ));
    }

    #[test]
    fn tray_status_summary_is_localized_and_concise() {
        set_lang(Lang::En);
        let active = Status {
            local_peer_id: "01".repeat(16),
            local_name: Some("Studio".to_owned()),
            capture: "on".to_owned(),
            ..Default::default()
        };
        assert_eq!(
            tray_status_label(&active),
            "Studio · Sharing keyboard and mouse"
        );
        let remote_id = "02020202020202020202020202020202";
        let controlling = Status {
            peer: Some(remote_id.to_owned()),
            peers: vec![limina_ipc::PeerView {
                peer_id: remote_id.to_owned(),
                name: "Desk".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..active.clone()
        };
        assert_eq!(tray_status_label(&controlling), "Studio · Using Desk");
        let paused = Status {
            capture: "off".to_owned(),
            ..active.clone()
        };
        assert_eq!(tray_status_label(&paused), "Studio · Sharing paused");
        assert_eq!(
            tray_status_label(&Status::default()),
            "Limina is not running"
        );
        let model = Model {
            server: ServerState { status: active },
            ..Default::default()
        };
        assert_eq!(
            tray_status_text(&model),
            "Studio · Sharing keyboard and mouse"
        );
        let disconnected = Model {
            server: ServerState { status: paused },
            link_error: Some("offline".to_owned()),
            ..Default::default()
        };
        assert_eq!(tray_status_text(&disconnected), "Limina is not running");
    }

    #[test]
    fn setup_errors_map_to_the_existing_messages() {
        use crate::platform::setup::SetupError;

        set_lang(Lang::En);
        assert_eq!(
            setup_error_text(SetupError::SudoFailed("denied".to_owned())),
            "Limina did not start because administrator permission was not granted. Run it again and allow access."
        );
        assert_eq!(
            setup_error_text(SetupError::PkexecFailed("denied".to_owned())),
            "Limina did not start because administrator permission was not granted. Run it again and allow access."
        );
        assert_eq!(
            setup_error_text(SetupError::HelperMissing),
            "Administrator permission is needed to finish setup."
        );
        assert_eq!(
            setup_error_text(SetupError::Unsupported),
            "Setup did not finish. Try again."
        );
    }

    #[test]
    fn multiple_setup_failures_keep_both_messages() {
        use crate::platform::setup::SetupError;

        set_lang(Lang::En);
        assert_eq!(
            setup_error_text(SetupError::Multiple(vec![
                SetupError::SudoFailed("denied".to_owned()),
                SetupError::PkexecFailed("denied".to_owned()),
            ])),
            "Limina did not start because administrator permission was not granted. Run it again and allow access.\nLimina did not start because administrator permission was not granted. Run it again and allow access."
        );
    }

    #[test]
    fn edge_suppress_shortcut_validates_and_conflicts_with_other_roles() {
        let receiver = ReceiverSettings::default();
        assert_eq!(
            receiver.edge_suppress_shortcut.chord(),
            "LCtrl+LAlt+LShift+Pause"
        );
        assert!(receiver.edge_suppress_settings_error().is_none());

        let same_as_emergency = ReceiverSettings {
            edge_suppress_shortcut: ShortcutRow::from_chord("Ctrl+Alt+Shift+F12"),
            ..ReceiverSettings::default()
        };
        assert!(same_as_emergency.edge_suppress_settings_error().is_some());
        assert!(same_as_emergency.emergency_patch().is_err());

        let same_as_blocked = ReceiverSettings {
            blocked_shortcuts: vec![ShortcutRow::from_chord("Ctrl+Alt+Shift+Pause")],
            ..ReceiverSettings::default()
        };
        assert!(same_as_blocked.edge_suppress_settings_error().is_some());
        assert!(same_as_blocked.emergency_patch().is_err());

        let unsafe_single = ReceiverSettings {
            edge_suppress_shortcut: ShortcutRow::from_chord("A"),
            ..ReceiverSettings::default()
        };
        assert!(unsafe_single.edge_suppress_settings_error().is_some());
    }

    #[test]
    fn status_disconnect_clears_pairing_pending_and_offline_marker() {
        let mut model = Model {
            pairing: Some(PairingInfo {
                code: "12345678".to_owned(),
                address: "127.0.0.1:29382".to_owned(),
                network_id: None,
                network_name: None,
                expires_at_unix_ms: None,
                source: None,
                single_use: true,
            }),
            pairing_start_pending: true,
            pairing_expired: true,
            pairing_stage: PairingStage::Syncing,
            pending_action: Some(PendingAction::Away),
            busy: true,
            server: ServerState {
                status: Status {
                    local_peer_id: "peer-local".to_owned(),
                    connected: true,
                    pairing_active: true,
                    pairing: Some(PairingInfo {
                        code: "87654321".to_owned(),
                        address: "127.0.0.1:29382".to_owned(),
                        network_id: None,
                        network_name: None,
                        expires_at_unix_ms: None,
                        source: None,
                        single_use: true,
                    }),
                    ..Default::default()
                },
            },
            ..Default::default()
        };

        apply_status_disconnect(&mut model, "stream closed".to_owned());

        assert_eq!(model.link_error.as_deref(), Some("stream closed"));
        assert!(!model.busy);
        assert!(model.pairing.is_none());
        assert!(!model.pairing_start_pending);
        assert!(!model.pairing_expired);
        assert_eq!(model.pairing_stage, PairingStage::None);
        assert!(model.pending_action.is_none());
        assert!(!model.server.status.connected);
        assert!(!model.server.status.pairing_active);
        assert!(model.server.status.pairing.is_none());
        assert!(model.server.status.local_peer_id.is_empty());

        let status = Status {
            local_peer_id: "peer-local".to_owned(),
            connected: true,
            ..Default::default()
        };
        apply_server_status(&mut model, status.clone(), None);
        assert!(model.link_error.is_none());
        assert_eq!(model.draft.receiver, ReceiverSettings::from_status(&status));
    }

    #[test]
    fn mixed_windows_settings_patch_keeps_ordinary_fields() {
        let mut patch = SettingsPatch {
            allow_admin_windows: Some(true),
            remote_unlock: Some(true),
            visual_cues: Some(true),
            edge_dwell_ms: Some(120),
            ..Default::default()
        };
        strip_handled_elevated_fields(&mut patch);
        assert!(patch.allow_admin_windows.is_none());
        assert!(patch.remote_unlock.is_none());
        assert_eq!(patch.visual_cues, Some(true));
        assert_eq!(patch.edge_dwell_ms, Some(120));
        assert!(settings_patch_has_fields(&patch));

        let mut only_elevated = SettingsPatch {
            allow_admin_windows: Some(true),
            remote_unlock: Some(true),
            ..Default::default()
        };
        strip_handled_elevated_fields(&mut only_elevated);
        assert!(!settings_patch_has_fields(&only_elevated));
    }

    #[test]
    fn status_disconnect_clears_stale_failure_and_block_projection() {
        let mut model = Model::default();
        model.server.status.local_peer_id = "peer-local".to_owned();
        model.server.status.connected = true;
        model.server.status.session = "blocked".to_owned();
        model.server.status.capture = "on".to_owned();
        model.server.status.capture_effective = false;
        model.server.status.capture_block_reason = Some("admin_window".to_owned());
        model.server.status.layout_warning = Some("display changed".to_owned());
        model.server.status.outbound = Some(limina_ipc::LeaseView {
            target: "peer".to_owned(),
            source: "local".to_owned(),
            epoch: 1,
            remaining_ms: 1,
            policy: "exclusive".to_owned(),
            state: "active".to_owned(),
        });
        model.server.status.inbounds.push(limina_ipc::LeaseView {
            target: "local".to_owned(),
            source: "peer".to_owned(),
            epoch: 1,
            remaining_ms: 1,
            policy: "exclusive".to_owned(),
            state: "active".to_owned(),
        });

        apply_status_disconnect(&mut model, "stream closed".to_owned());

        assert!(model.server.status.session.is_empty());
        assert!(model.server.status.capture.is_empty());
        assert!(!model.server.status.capture_effective);
        assert!(model.server.status.capture_block_reason.is_none());
        assert!(model.server.status.layout_warning.is_none());
        assert!(model.server.status.outbound.is_none());
        assert!(model.server.status.inbounds.is_empty());
        assert!(model.server.status.local_peer_id.is_empty());
    }
    #[test]
    fn commute_candidate_requires_an_offline_active_network_and_an_online_alternative() {
        let peer = |id: &str, connected| limina_ipc::PeerView {
            peer_id: id.repeat(32),
            name: id.to_owned(),
            address: None,
            pinned_address: None,
            connected,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        };
        let network = |id: &str, active: bool, connected: bool| limina_ipc::NetworkView {
            id: id.to_owned(),
            name: id.to_owned(),
            active,
            closed: false,
            membership_epoch: 1,
            members: vec![peer(id, connected)],
            topology: None,
        };
        let status = limina_ipc::Status {
            active_network: Some("home".to_owned()),
            networks: vec![network("home", true, false), network("office", false, true)],
            ..limina_ipc::Status::default()
        };
        let mut status = status;
        status.networks[1].members[0].peer_id = "0a".repeat(16);
        let mut model = Model::default();
        model.server.status = status;
        let mut announcement =
            limina_discovery::Announcement::new(limina_proto::PeerId([0x0a; 16]), "office", 29381);
        announcement.network_id = Some("office".to_owned());
        model.commute_discovered.push(limina_discovery::Discovered {
            announcement,
            address: "192.0.2.10:29381".parse().expect("addr"),
        });
        let (id, name, signature) = commute_candidate(&model).expect("candidate");
        assert_eq!(id, "office");
        assert_eq!(name, "office");
        assert!(signature.contains("home") && signature.contains("office"));
        model.server.status.networks[0].members[0].connected = true;
        assert!(commute_candidate(&model).is_none());
        model.server.status.active_network = None;
        assert!(commute_candidate(&model).is_none());
    }

    #[test]
    fn action_hotkeys_round_trip_localize_and_reject_conflicts() {
        set_lang(Lang::En);
        let status = Status {
            emergency_shortcut: "LCtrl+LAlt+LShift+F12".to_owned(),
            emergency_hold_ms: 1200,
            emergency_double_tap_ms: 350,
            emergency_trigger_mode: "press".to_owned(),
            emergency_tap_count: 2,
            action_hotkeys: vec![
                ActionHotkeyBinding {
                    shortcut: "MouseBack".to_owned(),
                    action: HotkeyAction::ToggleGameMode,
                },
                ActionHotkeyBinding {
                    shortcut: "Alt+MouseForward".to_owned(),
                    action: HotkeyAction::JumpPeer {
                        peer_id: "02".repeat(16),
                    },
                },
            ],
            ..Status::default()
        };
        let mut receiver = ReceiverSettings::from_status(&status);
        assert_eq!(receiver.action_hotkeys.len(), 2);
        assert!(receiver.action_hotkeys_settings_error().is_none());
        let patch = receiver.emergency_patch().expect("action hotkeys patch");
        assert_eq!(
            patch.action_hotkeys.as_ref().map(Vec::len),
            Some(2),
            "shortcut saves carry action bindings"
        );
        let names = DeviceDirectory::from_status(&status);
        assert_eq!(
            action_hotkey_label(&HotkeyAction::ToggleGameMode, &names),
            "Toggle relative pointer mode"
        );
        assert!(action_hotkey_label(&receiver.action_hotkeys[1].action, &names).contains("02"));

        receiver.action_hotkeys[0].shortcut = ShortcutRow::from_chord("LCtrl+LAlt+LShift+F12");
        assert!(receiver.action_hotkeys_settings_error().is_some());
        assert!(receiver.emergency_patch().is_err());

        receiver.action_hotkeys[0].shortcut = ShortcutRow::from_chord("MouseBack");
        receiver.action_hotkeys[1].action = HotkeyAction::ToggleGameMode;
        assert!(receiver.action_hotkeys_settings_error().is_some());
        assert!(receiver.emergency_patch().is_err());

        receiver.action_hotkeys[1].action = HotkeyAction::ToggleCapture;
        receiver.action_hotkeys[0].shortcut = ShortcutRow::from_chord("BTN_LEFT");
        assert!(receiver.action_hotkeys_settings_error().is_some());
        receiver.action_hotkeys[0].shortcut = ShortcutRow::from_chord("LCtrl+LAlt");
        assert!(receiver.action_hotkeys_settings_error().is_some());
        receiver.action_hotkeys[0].shortcut = ShortcutRow::from_chord("MouseForward");
        assert!(receiver.action_hotkeys_settings_error().is_none());

        let mut updated = status.clone();
        updated.action_hotkeys = receiver.action_hotkeys_bindings();
        let patch = receiver.emergency_patch().expect("valid patch");
        receiver.sync_after_patch(&updated, &patch);
        assert_eq!(receiver.action_hotkeys_bindings(), updated.action_hotkeys);
    }

    #[test]
    fn tray_status_includes_game_mode_capsule_text() {
        set_lang(Lang::En);
        let status = Status {
            local_peer_id: "01".repeat(16),
            local_name: Some("Studio".to_owned()),
            capture: "on".to_owned(),
            game_mode_active: true,
            ..Status::default()
        };
        assert_eq!(
            tray_status_label(&status),
            "Studio · Sharing keyboard and mouse · Relative pointer mode (LCtrl + LAlt + LShift + F12 exits)"
        );
    }

    #[test]
    fn game_mode_toggle_requires_active_outbound_and_online_service() {
        let active = limina_ipc::LeaseView {
            target: "02".repeat(16),
            source: "01".repeat(16),
            epoch: 1,
            remaining_ms: 1000,
            policy: String::new(),
            state: "active".to_owned(),
        };
        let mut model = Model::default();
        assert!(!can_toggle_game_mode(&model));
        model.server.status.local_peer_id = "01".repeat(16);
        model.server.status.outbound = Some(limina_ipc::LeaseView {
            state: "provisional".to_owned(),
            ..active.clone()
        });
        assert!(!can_toggle_game_mode(&model));
        model.server.status.outbound = Some(active);
        assert!(can_toggle_game_mode(&model));
        model.server.status.game_mode_active = true;
        model.link_error = Some("offline".to_owned());
        assert!(!can_toggle_game_mode(&model));
    }
}
