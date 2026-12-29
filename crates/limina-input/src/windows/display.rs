//! Platform-neutral Windows display geometry and mouse-key policy.
//! Win32 enumeration and cursor helpers live in the `win32` submodule; keeping
//! the math platform neutral lets Linux CI exercise seam suppression, DPI
//! conversion, and absolute coordinate normalization without a Windows host.

use crate::windows_convert::{VirtualDesktop, absolute_normalized as normalize_absolute};
use limina_proto::monitor::PhysicalMonitor;
use limina_proto::{OutputAnnounce, physical_to_logical};
use std::path::{Path, PathBuf};

/// Recovery sentinel prefixes for session-scoped temporary Windows state.
/// A crashed helper leaves the corresponding `.session-<id>` marker behind;
/// the next helper startup restores the system cursor / MouseKeys and clears
/// the marker instead of trusting Limina's temporary state as a user choice.
pub const CURSOR_HIDDEN_PREFIX: &str = "cursor-hidden";
pub const MOUSEKEYS_TEMP_PREFIX: &str = "mousekeys-temp";

/// `MOUSEKEYS.dw_flags` bit that enables the Mouse Keys accessibility feature
/// (`MKF_MOUSEKEYSON`).
pub const MKF_MOUSEKEYSON: u32 = 0x0000_0001;
/// `MOUSEKEYS.dw_flags` bit that makes the numeric keypad drive the pointer
/// (`MKF_REPLACENUMBERS`).
pub const MKF_REPLACENUMBERS: u32 = 0x0000_0080;

/// Desired temporary Mouse Keys transition computed from the user's flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemporaryMouseKeysPlan {
    /// The user already enabled Mouse Keys; Limina must not touch the setting.
    AlreadyEnabled,
    /// Snapshot the original flags and apply the temporary flags that keep the
    /// numeric keypad usable.
    Enable {
        saved_flags: u32,
        applied_flags: u32,
    },
}

/// Parsed contents of the `mousekeys-temp.session-<id>` crash marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKeysMarker {
    /// A full `MOUSEKEYS.dw_flags` snapshot encoded as ASCII hex.
    Snapshot(u32),
    /// Zero-byte marker written by older helpers; clear only the enable bit.
    LegacyEmpty,
    /// Unparseable marker contents; clear only the enable bit and never
    /// restore garbage flags.
    Malformed,
}

/// Recovery mode derived from a MouseKeys crash marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKeysRecovery {
    /// Restore an exact original `MOUSEKEYS.dw_flags` snapshot.
    RestoreFlags(u32),
    /// Legacy or malformed marker: only clear `MKF_MOUSEKEYSON`.
    ClearEnableBit,
}

impl MouseKeysMarker {
    /// Convert the parsed marker into the recovery action it authorizes.
    pub fn recovery(self) -> MouseKeysRecovery {
        match self {
            Self::Snapshot(flags) => MouseKeysRecovery::RestoreFlags(flags),
            Self::LegacyEmpty | Self::Malformed => MouseKeysRecovery::ClearEnableBit,
        }
    }
}

/// Encode a `MOUSEKEYS.dw_flags` snapshot for the crash marker file.
pub fn encode_mouse_keys_marker(flags: u32) -> String {
    format!("0x{flags:08x}")
}

/// Parse a MouseKeys crash marker. Accepts the canonical `0x`-prefixed form,
/// up to eight hex digits without a prefix, and surrounding ASCII whitespace;
/// an empty file is the legacy disable-only marker.
pub fn parse_mouse_keys_marker(bytes: &[u8]) -> MouseKeysMarker {
    if bytes.is_empty() {
        return MouseKeysMarker::LegacyEmpty;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return MouseKeysMarker::Malformed;
    };
    let text = text.trim();
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return MouseKeysMarker::Malformed;
    }
    match u32::from_str_radix(digits, 16) {
        Ok(flags) => MouseKeysMarker::Snapshot(flags),
        Err(_) => MouseKeysMarker::Malformed,
    }
}

/// Compute the flags written while Limina temporarily enables Mouse Keys:
/// enable Mouse Keys but clear `MKF_REPLACENUMBERS` so the keypad stays a
/// numeric keypad.
pub fn temporary_mouse_keys_flags(original: u32) -> u32 {
    (original | MKF_MOUSEKEYSON) & !MKF_REPLACENUMBERS
}

/// Plan a temporary Mouse Keys enable from the current flags. A user-enabled
/// Mouse Keys setting is left completely untouched.
pub fn plan_temporary_mouse_keys(current: u32) -> TemporaryMouseKeysPlan {
    if current & MKF_MOUSEKEYSON != 0 {
        TemporaryMouseKeysPlan::AlreadyEnabled
    } else {
        TemporaryMouseKeysPlan::Enable {
            saved_flags: current,
            applied_flags: temporary_mouse_keys_flags(current),
        }
    }
}

/// Compute the `dw_flags` value a crash recovery should write. Valid snapshot
/// markers restore their exact flags; legacy or malformed markers only clear
/// the enable bit from the live flags.
pub fn recovered_mouse_keys_flags(recovery: MouseKeysRecovery, current: u32) -> u32 {
    match recovery {
        MouseKeysRecovery::RestoreFlags(flags) => flags,
        MouseKeysRecovery::ClearEnableBit => current & !MKF_MOUSEKEYSON,
    }
}

/// Temporary directory shared by helper instances for the same temp scope.
/// The session id in each marker scopes recovery to the crashed session.
///
/// `std::env::temp_dir()` follows each helper's environment block: a normal
/// session helper uses the interactive user's temp, while the privileged
/// LocalSystem helper keeps the system temp. If a helper crashes and the
/// supervisor then flips `allow_admin_windows` before restarting, a marker can
/// be stranded in the other temp scope. Cursor visibility recovery is
/// unconditional on startup, and graceful `Shutdown` clears markers on every
/// non-crash path; only a crash immediately followed by a mode flip can leave
/// temporary MouseKeys without its marker until the next privileged helper
/// starts. A machine-wide writable directory shared by SYSTEM and
/// unprivileged users cannot be created securely by default, so this remains
/// scoped per temp root and is documented as a known residual limitation.
pub fn recovery_state_dir() -> PathBuf {
    std::env::temp_dir().join("limina")
}

pub fn recovery_marker_path(state_dir: &Path, session: u32, prefix: &str) -> PathBuf {
    state_dir.join(format!("{prefix}.session-{session}"))
}

pub fn write_recovery_marker(state_dir: &Path, session: u32, prefix: &str) -> std::io::Result<()> {
    write_recovery_marker_contents(state_dir, session, prefix, b"")
}

pub fn write_recovery_marker_contents(
    state_dir: &Path,
    session: u32,
    prefix: &str,
    contents: &[u8],
) -> std::io::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    std::fs::write(recovery_marker_path(state_dir, session, prefix), contents)
}

pub fn clear_recovery_marker(state_dir: &Path, session: u32, prefix: &str) -> std::io::Result<()> {
    match std::fs::remove_file(recovery_marker_path(state_dir, session, prefix)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn recovery_marker_present(state_dir: &Path, session: u32, prefix: &str) -> bool {
    recovery_marker_path(state_dir, session, prefix).exists()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SentinelRecovery {
    pub cursor: bool,
    pub mouse_keys: bool,
}

/// Restore each crash-pending piece of temporary state and delete its marker
/// only when the restore succeeds. Injectable actions keep the ordering and
/// failure retention testable off Windows.
pub fn recover_session_sentinels(
    state_dir: &Path,
    session: u32,
    restore_cursor: impl FnOnce() -> bool,
    restore_mouse_keys: impl FnOnce(MouseKeysRecovery) -> bool,
) -> SentinelRecovery {
    let mut recovered = SentinelRecovery::default();
    if recovery_marker_present(state_dir, session, CURSOR_HIDDEN_PREFIX)
        && restore_cursor()
        && clear_recovery_marker(state_dir, session, CURSOR_HIDDEN_PREFIX).is_ok()
    {
        recovered.cursor = true;
    }
    let marker_path = recovery_marker_path(state_dir, session, MOUSEKEYS_TEMP_PREFIX);
    if let Ok(bytes) = std::fs::read(&marker_path) {
        let recovery = parse_mouse_keys_marker(&bytes).recovery();
        if restore_mouse_keys(recovery)
            && clear_recovery_marker(state_dir, session, MOUSEKEYS_TEMP_PREFIX).is_ok()
        {
            recovered.mouse_keys = true;
        }
    }
    recovered
}

/// One monitor rectangle in physical pixels as reported by Win32 under
/// Per-Monitor V2 DPI awareness, plus its effective DPI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMonitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale_milli: u16,
}

/// Outer-edge hit in virtual-desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayEdge {
    pub output: u16,
    pub side: &'static str,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Sort monitors into the stable output-id order used by the Windows backend.
pub fn sort_monitors(monitors: &mut [DisplayMonitor]) {
    monitors.sort_by(|a, b| (a.x, a.y, &a.name).cmp(&(b.x, b.y, &b.name)));
}

fn physical_monitors(monitors: &[DisplayMonitor]) -> Vec<PhysicalMonitor> {
    monitors
        .iter()
        .map(|monitor| PhysicalMonitor {
            x: monitor.x,
            y: monitor.y,
            width: monitor.width,
            height: monitor.height,
            scale_milli: monitor.scale_milli,
        })
        .collect()
}

/// Convert sorted monitors to the wire output list. Win32 reports physical
/// pixels while the mesh carries logical pixels, so each monitor's extent is
/// scaled by its effective DPI. Logical origins are propagated across
/// physically touching seams using those scaled extents, rather than dividing
/// each absolute physical origin by that monitor's own scale; mixed-DPI
/// neighbours therefore meet without gaps or overlaps. Uniform-DPI layouts
/// keep the exact absolute physical-to-logical mapping. The index is the
/// stable output id; invalid or oversized rectangles are skipped.
pub fn output_announces(monitors: &[DisplayMonitor]) -> Vec<OutputAnnounce> {
    let physical = physical_monitors(monitors);
    limina_proto::monitor::logical_monitors(&physical)
        .into_iter()
        .zip(monitors)
        .enumerate()
        .filter_map(|(index, (logical, monitor))| {
            let width = u16::try_from(logical.width)
                .ok()
                .filter(|width| *width > 0)?;
            let height = u16::try_from(logical.height)
                .ok()
                .filter(|height| *height > 0)?;
            Some(OutputAnnounce {
                id: u16::try_from(index).ok()?,
                x: logical.x,
                y: logical.y,
                width,
                height,
                scale_milli: monitor.scale_milli,
                seat: "seat0".to_owned(),
            })
        })
        .collect()
}

/// Convert a physical-pixel pointer position to logical workspace coordinates
/// matching [`output_announces`]. Returns `None` outside every reported monitor.
pub fn logical_cursor_position(monitors: &[DisplayMonitor], x: i32, y: i32) -> Option<(i32, i32)> {
    let index = monitor_at(monitors, x, y)?;
    let monitor = monitors.get(index)?;
    let logical = limina_proto::monitor::logical_monitors(&physical_monitors(monitors));
    let origin = logical.get(index)?;
    let logical_x = origin.x.checked_add(physical_to_logical(
        x.checked_sub(monitor.x)?,
        monitor.scale_milli,
    ))?;
    let logical_y = origin.y.checked_add(physical_to_logical(
        y.checked_sub(monitor.y)?,
        monitor.scale_milli,
    ))?;
    Some((logical_x, logical_y))
}

impl DisplayMonitor {
    fn right(&self) -> i32 {
        self.x + self.width
    }

    fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

fn monitor_at(monitors: &[DisplayMonitor], x: i32, y: i32) -> Option<usize> {
    monitors.iter().position(|monitor| {
        x >= monitor.x && x < monitor.right() && y >= monitor.y && y < monitor.bottom()
    })
}

fn on_side(monitor: &DisplayMonitor, side: &str, x: i32, y: i32, tolerance: i32) -> bool {
    match side {
        "left" => x <= monitor.x + tolerance,
        "right" => x >= monitor.right() - 1 - tolerance,
        "top" => y <= monitor.y + tolerance,
        "bottom" => y >= monitor.bottom() - 1 - tolerance,
        _ => false,
    }
}

fn has_neighbour(
    monitors: &[DisplayMonitor],
    index: usize,
    side: &str,
    x: i32,
    y: i32,
    tolerance: i32,
) -> bool {
    let monitor = &monitors[index];
    monitors.iter().enumerate().any(|(other_index, other)| {
        if other_index == index {
            return false;
        }
        match side {
            "left" => {
                (other.right() - monitor.x).abs() <= tolerance && y >= other.y && y < other.bottom()
            }
            "right" => {
                (other.x - monitor.right()).abs() <= tolerance && y >= other.y && y < other.bottom()
            }
            "top" => {
                (other.bottom() - monitor.y).abs() <= tolerance && x >= other.x && x < other.right()
            }
            "bottom" => {
                (other.y - monitor.bottom()).abs() <= tolerance && x >= other.x && x < other.right()
            }
            _ => false,
        }
    })
}

/// Find every outer edge hit at a point, suppressing seams shared with another
/// monitor. Left/right/top/bottom order is preserved; a corner normally yields
/// two candidates.
pub fn edges_at(monitors: &[DisplayMonitor], x: i32, y: i32, tolerance: i32) -> Vec<DisplayEdge> {
    let Some(index) = monitor_at(monitors, x, y) else {
        return Vec::new();
    };
    let Ok(output) = u16::try_from(index) else {
        return Vec::new();
    };
    let monitor = &monitors[index];
    let mut edges = Vec::new();
    for side in ["left", "right", "top", "bottom"] {
        if !on_side(monitor, side, x, y, tolerance)
            || has_neighbour(monitors, index, side, x, y, tolerance)
        {
            continue;
        }
        edges.push(DisplayEdge {
            output,
            side,
            x: x - monitor.x,
            y: y - monitor.y,
            width: monitor.width,
            height: monitor.height,
        });
    }
    edges
}

/// Find the first outer edge, suppressing seams shared with another monitor.
pub fn edge_at(monitors: &[DisplayMonitor], x: i32, y: i32, tolerance: i32) -> Option<DisplayEdge> {
    edges_at(monitors, x, y, tolerance).into_iter().next()
}

/// Convert an effective DPI to the protocol's thousandths scale.
pub fn dpi_to_scale_milli(dpi: u32) -> u16 {
    if dpi == 0 {
        return 1000;
    }
    (dpi.saturating_mul(1000) / 96).clamp(1, u16::MAX as u32) as u16
}

/// Collapse an X/Y DPI pair into the single protocol scale. The wire
/// `OutputAnnounce` carries one `scale_milli`, so nonuniform axes are
/// normalised to the larger DPI (the more conservative, smaller logical
/// extents) instead of taking the minimum and claiming one axis scaled larger
/// than it is. Normal Per-Monitor V2 displays report equal X and Y DPI.
pub fn dpi_pair_to_scale_milli(dpi_x: u32, dpi_y: u32) -> u16 {
    dpi_to_scale_milli(dpi_x.max(dpi_y))
}

/// Choose the pixel rectangle used to scale a raw absolute mouse report:
/// the primary monitor unless `MOUSE_VIRTUAL_DESKTOP` selected the full
/// virtual desktop. Degenerate rectangles are rejected.
pub fn raw_mouse_desktop(
    virtual_desktop: bool,
    primary: VirtualDesktop,
    all_desktops: VirtualDesktop,
) -> Option<VirtualDesktop> {
    let desktop = if virtual_desktop {
        all_desktops
    } else {
        primary
    };
    (desktop.width > 1 && desktop.height > 1).then_some(desktop)
}

/// Normalize a virtual-desktop point for `MOUSEEVENTF_ABSOLUTE`.
/// The canonical math lives in [`crate::windows_convert::absolute_normalized`];
/// this adapter supplies the exclusive monitor bounds and keeps `None` for a
/// degenerate desktop.
pub fn absolute_normalized(
    x: i32,
    y: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Option<(u16, u16)> {
    let width = right - left;
    let height = bottom - top;
    if width <= 1 || height <= 1 {
        return None;
    }
    let (nx, ny) = normalize_absolute(x, y, VirtualDesktop::new(left, top, width, height));
    Some((u16::try_from(nx).ok()?, u16::try_from(ny).ok()?))
}

/// Windows only renders a pointer when it believes a mouse exists.
pub fn needs_mouse_keys(mouse_present: bool) -> bool {
    !mouse_present
}

/// Choose an interior point on the first usable monitor. Callers hide the
/// cursor as well; keeping the parked point away from outer edges prevents
/// edge detection or taskbar hover from treating the parked cursor as a real
/// crossing.
pub fn safe_park_point(monitors: &[DisplayMonitor]) -> Option<(i32, i32)> {
    monitors
        .iter()
        .find(|monitor| monitor.width >= 3 && monitor.height >= 3)
        .map(|monitor| {
            (
                monitor.x + monitor.width / 2,
                monitor.y + monitor.height / 2,
            )
        })
}

pub(crate) trait CursorControl {
    fn position(&mut self) -> Option<(i32, i32)>;
    fn visible(&mut self) -> Option<bool>;
    fn hide(&mut self) -> bool;
    fn restore_visibility(&mut self) -> bool;
    fn park_point(&self) -> Option<(i32, i32)>;
    fn move_to(&mut self, x: i32, y: i32) -> bool;
}

struct SavedCursor {
    original_position: Option<(i32, i32)>,
    position_pending: bool,
    visibility_pending: bool,
}

/// Saves the cursor position/visibility on capture entry and restores both on
/// every exit path. Re-entering while already active is a no-op so a repeated
/// grab cannot overwrite the original coordinates with the parked point.
pub(crate) struct CursorPark<C: CursorControl> {
    control: C,
    saved: Option<SavedCursor>,
    restore_pending: bool,
    last_restored_position: Option<(i32, i32)>,
}

impl<C: CursorControl> CursorPark<C> {
    pub(crate) fn new(control: C) -> Self {
        Self {
            control,
            saved: None,
            restore_pending: false,
            last_restored_position: None,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.saved.is_some()
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn restore_pending(&self) -> bool {
        self.restore_pending
    }

    /// Target coordinate saved at capture entry for the cursor restore. The
    /// helper uses this saved point instead of racing an asynchronous
    /// `GetCursorPos` against the pending `SendInput` restore.
    pub(crate) fn restore_target(&self) -> Option<(i32, i32)> {
        self.saved
            .as_ref()
            .and_then(|saved| saved.original_position)
            .or(self.last_restored_position)
    }

    pub(crate) fn begin(&mut self) -> bool {
        if self.is_active() {
            if !self.restore_pending {
                return true;
            }
            self.restore();
            if self.is_active() {
                self.rearm_active();
                return true;
            }
        }
        self.last_restored_position = None;
        let original_position = self.control.position();
        let visible = self.control.visible();
        let hidden_visibility = visible == Some(true) && self.control.hide();
        let moved = original_position.is_some()
            && self
                .control
                .park_point()
                .is_some_and(|(x, y)| self.control.move_to(x, y));
        // Keep the queried pre-capture position even when parking failed:
        // visibility-only capture still needs the real restore coordinate so
        // the helper can suppress the restored edge on release.
        if hidden_visibility || moved {
            self.saved = Some(SavedCursor {
                original_position,
                position_pending: moved,
                visibility_pending: hidden_visibility,
            });
            self.restore_pending = false;
            true
        } else {
            false
        }
    }

    /// A previous restore failed partway. Keep the saved original state, but
    /// make sure the newly active capture is still hidden and parked.
    fn rearm_active(&mut self) {
        let Some(saved) = self.saved.as_mut() else {
            return;
        };
        if !saved.visibility_pending {
            let visible = self.control.visible();
            if visible == Some(true) && self.control.hide() {
                saved.visibility_pending = true;
            }
        }
        let park_point = self.control.park_point();
        if saved.position_pending {
            if let Some((x, y)) = park_point {
                let _ = self.control.move_to(x, y);
            }
        } else {
            if saved.original_position.is_none() {
                saved.original_position = self.control.position();
            }
            if let Some((x, y)) = park_point
                && self.control.move_to(x, y)
            {
                saved.position_pending = saved.original_position.is_some();
            }
        }
    }

    pub(crate) fn restore(&mut self) -> bool {
        let Some(saved) = self.saved.as_mut() else {
            return false;
        };
        if saved.position_pending {
            if let Some((x, y)) = saved.original_position {
                if self.control.move_to(x, y) {
                    saved.position_pending = false;
                }
            } else {
                saved.position_pending = false;
            }
        }
        if saved.visibility_pending && self.control.restore_visibility() {
            saved.visibility_pending = false;
        }
        let restored = !saved.position_pending && !saved.visibility_pending;
        if restored {
            self.last_restored_position = saved.original_position;
            self.saved = None;
            self.restore_pending = false;
        } else {
            self.restore_pending = true;
        }
        restored
    }
}

/// Win32 `MOUSEKEYS` (winuser.h) is exactly seven `DWORD`s = 28 bytes. The
/// field order matches the SDK; do not add or reorder fields.
#[cfg(any(target_os = "windows", test))]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct MouseKeys {
    cb_size: u32,
    dw_flags: u32,
    i_max_speed: u32,
    i_time_to_max_speed: u32,
    i_ctrl_speed: u32,
    dw_reserved1: u32,
    dw_reserved2: u32,
}

#[cfg(any(target_os = "windows", test))]
impl Default for MouseKeys {
    fn default() -> Self {
        Self {
            cb_size: std::mem::size_of::<Self>() as u32,
            dw_flags: 0,
            i_max_speed: 10,
            i_time_to_max_speed: 100,
            i_ctrl_speed: 1,
            dw_reserved1: 0,
            dw_reserved2: 0,
        }
    }
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use windows_sys::Win32::Foundation::{LPARAM, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, ClipCursor, CreateCursor, DestroyCursor, GetCursorInfo,
        GetCursorPos, GetSystemMetrics, HTCLIENT, OCR_APPSTARTING, OCR_CROSS, OCR_HAND, OCR_HELP,
        OCR_IBEAM, OCR_NO, OCR_NORMAL, OCR_SIZEALL, OCR_SIZENESW, OCR_SIZENS, OCR_SIZENWSE,
        OCR_SIZEWE, OCR_UP, OCR_WAIT, SM_CXCURSOR, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYCURSOR,
        SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_MOUSEPRESENT, SM_REMOTESESSION, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG, SMTO_BLOCK, SPI_GETMOUSEKEYS, SPI_SETCURSORS,
        SPI_SETMOUSEKEYS, SPIF_SENDCHANGE, SYSTEM_CURSOR_ID, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        SendMessageTimeoutW, SetSystemCursor, SystemParametersInfoW, WM_MOUSEMOVE, WM_NCHITTEST,
        WM_SETCURSOR, WindowFromPoint,
    };

    use super::super::hook::INJECT_TAG;
    use super::{
        CURSOR_HIDDEN_PREFIX, DisplayMonitor, MOUSEKEYS_TEMP_PREFIX, MouseKeys, MouseKeysRecovery,
        TemporaryMouseKeysPlan, VirtualDesktop, clear_recovery_marker, dpi_pair_to_scale_milli,
        encode_mouse_keys_marker, plan_temporary_mouse_keys, raw_mouse_desktop,
        recovered_mouse_keys_flags, recovery_state_dir, sort_monitors, write_recovery_marker,
        write_recovery_marker_contents,
    };

    /// Pixel rectangle used to decode a raw absolute mouse report.
    pub fn raw_input_desktop(virtual_desktop: bool) -> Option<VirtualDesktop> {
        // SAFETY: GetSystemMetrics has no pointer arguments.
        let (left, top, width, height) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        // SAFETY: GetSystemMetrics has no pointer arguments.
        let (primary_width, primary_height) =
            unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        raw_mouse_desktop(
            virtual_desktop,
            VirtualDesktop::new(0, 0, primary_width, primary_height),
            VirtualDesktop::new(left, top, width, height),
        )
    }

    /// Enumerate active monitors with effective DPI.
    pub fn monitors() -> Vec<DisplayMonitor> {
        let mut monitors = Vec::new();
        // SAFETY: the callback only appends to the `Vec` whose address is
        // passed as `lParam`, and that `Vec` outlives the call.
        unsafe {
            EnumDisplayMonitors(
                0 as HDC,
                std::ptr::null(),
                Some(enum_monitor),
                &mut monitors as *mut Vec<DisplayMonitor> as LPARAM,
            );
        }
        sort_monitors(&mut monitors);
        monitors
    }

    unsafe extern "system" fn enum_monitor(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        // SAFETY: `data` is the live `&mut Vec` passed to `EnumDisplayMonitors`
        // as `lParam`; the callback cannot outlive that call.
        let monitors = unsafe { &mut *(data as *mut Vec<DisplayMonitor>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `info` is a valid `MONITORINFOEXW` with `cbSize` set, and the
        // monitor handle comes from the enumeration callback.
        if unsafe {
            GetMonitorInfoW(
                monitor,
                &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
            )
        } == 0
        {
            return 1;
        }
        let name = OsString::from_wide(&info.szDevice)
            .to_string_lossy()
            .trim_end_matches('\0')
            .to_owned();
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: `dpi_x`/`dpi_y` are valid output buffers; a failure leaves
        // the 96 DPI defaults in place.
        unsafe {
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        }
        let rect = info.monitorInfo.rcMonitor;
        monitors.push(DisplayMonitor {
            name,
            x: rect.left,
            y: rect.top,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
            scale_milli: dpi_pair_to_scale_milli(dpi_x, dpi_y),
        });
        1
    }

    pub fn cursor_position() -> Option<(i32, i32)> {
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: point is a valid output buffer.
        (unsafe { GetCursorPos(&mut point) } != 0).then_some((point.x, point.y))
    }

    pub fn cursor_visible() -> Option<bool> {
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..CURSORINFO::default()
        };
        // SAFETY: info is a writable CURSORINFO with cbSize initialized.
        (unsafe { GetCursorInfo(&mut info) } != 0).then_some(info.flags & CURSOR_SHOWING != 0)
    }

    const SYSTEM_CURSOR_IDS: [SYSTEM_CURSOR_ID; 14] = [
        OCR_NORMAL,
        OCR_IBEAM,
        OCR_WAIT,
        OCR_CROSS,
        OCR_UP,
        OCR_SIZENWSE,
        OCR_SIZENESW,
        OCR_SIZEWE,
        OCR_SIZENS,
        OCR_SIZEALL,
        OCR_NO,
        OCR_HAND,
        OCR_APPSTARTING,
        OCR_HELP,
    ];

    fn create_transparent_cursor() -> windows_sys::Win32::UI::WindowsAndMessaging::HCURSOR {
        // SAFETY: GetSystemMetrics has no pointer arguments.
        let (width, height) =
            unsafe { (GetSystemMetrics(SM_CXCURSOR), GetSystemMetrics(SM_CYCURSOR)) };
        if width <= 0 || height <= 0 {
            return std::ptr::null_mut();
        }
        let bytes_per_scanline = ((width as usize).div_ceil(16)) * 2;
        let mask_size = bytes_per_scanline.saturating_mul(height as usize);
        let and_mask = vec![0xffu8; mask_size];
        let xor_mask = vec![0u8; mask_size];
        // SAFETY: both masks contain mask_size initialized bytes for the
        // requested monochrome cursor dimensions.
        unsafe {
            CreateCursor(
                std::ptr::null_mut(),
                0,
                0,
                width,
                height,
                and_mask.as_ptr().cast(),
                xor_mask.as_ptr().cast(),
            )
        }
    }

    fn recovery_marker_scope() -> Option<(std::path::PathBuf, u32)> {
        let mut session = 0u32;
        // SAFETY: ProcessIdToSessionId writes one u32 into the provided slot.
        if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
            return None;
        }
        Some((recovery_state_dir(), session))
    }

    fn mark_cursor_hidden() {
        if let Some((state_dir, session)) = recovery_marker_scope() {
            let _ = write_recovery_marker(&state_dir, session, CURSOR_HIDDEN_PREFIX);
        }
    }

    fn clear_cursor_hidden_marker() {
        if let Some((state_dir, session)) = recovery_marker_scope() {
            let _ = clear_recovery_marker(&state_dir, session, CURSOR_HIDDEN_PREFIX);
        }
    }

    static CURSOR_REFRESH: std::sync::LazyLock<std::sync::mpsc::SyncSender<()>> =
        std::sync::LazyLock::new(|| {
            let (sender, receiver) = std::sync::mpsc::sync_channel::<()>(1);
            let _ = std::thread::Builder::new()
                .name("limina-cursor-refresh".to_owned())
                .spawn(move || {
                    while receiver.recv().is_ok() {
                        refresh_current_cursor_blocking();
                    }
                });
            sender
        });

    /// Coalesce cursor refreshes onto a dedicated thread so the single-thread
    /// Tokio helper runtime never blocks in `SendMessageTimeoutW`.
    fn refresh_current_cursor() {
        let _ = CURSOR_REFRESH.try_send(());
    }

    fn refresh_current_cursor_blocking() {
        let Some((x, y)) = cursor_position() else {
            return;
        };
        let point = POINT { x, y };
        // SAFETY: WindowFromPoint is a pure query taking a POINT value.
        let hwnd = unsafe { WindowFromPoint(point) };
        if hwnd.is_null() {
            return;
        }
        let mut hit_test = HTCLIENT as usize;
        let lparam = (((y as u32 & 0xffff) << 16) | (x as u32 & 0xffff)) as LPARAM;
        // SAFETY: hwnd is a live window handle returned by WindowFromPoint;
        // SendMessageTimeoutW bounds the wait and writes to a live local.
        unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_NCHITTEST,
                0,
                lparam,
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                100,
                &mut hit_test,
            );
        }
        let lparam = (((WM_MOUSEMOVE & 0xffff) << 16) | (hit_test as u32 & 0xffff)) as LPARAM;
        // SAFETY: same hwnd; SendMessageTimeoutW bounds the wait.
        unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_SETCURSOR,
                hwnd as WPARAM,
                lparam,
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                100,
                std::ptr::null_mut(),
            );
        }
    }

    fn restore_system_cursors() -> bool {
        // SAFETY: SPI_SETCURSORS reloads the user's configured cursor scheme
        // and ignores pvParam (null is allowed).
        let ok = unsafe { SystemParametersInfoW(SPI_SETCURSORS, 0, std::ptr::null_mut(), 0) } != 0;
        if ok {
            clear_cursor_hidden_marker();
        }
        refresh_current_cursor();
        ok
    }

    /// Replace all standard system cursors with a transparent cursor. This is
    /// the cross-process/thread supported path; per-thread `ShowCursor` cannot
    /// hide the cursor of another application's window.
    pub fn hide_cursor() -> bool {
        mark_cursor_hidden();
        for id in SYSTEM_CURSOR_IDS {
            let cursor = create_transparent_cursor();
            if cursor.is_null() {
                restore_system_cursors();
                return false;
            }
            // SAFETY: cursor is a freshly created owned cursor. SetSystemCursor
            // destroys it on success; on failure we destroy it ourselves.
            let replaced = unsafe { SetSystemCursor(cursor, id) } != 0;
            if !replaced {
                // SAFETY: SetSystemCursor failed, so ownership stays here.
                unsafe {
                    DestroyCursor(cursor);
                }
                restore_system_cursors();
                return false;
            }
        }
        refresh_current_cursor();
        true
    }

    pub fn restore_cursor_visibility() -> bool {
        restore_system_cursors()
    }

    /// Move the cursor with a tagged synthetic event so the capture hooks
    /// ignore the motion as local physical input.
    pub fn move_cursor(x: i32, y: i32) -> bool {
        // SAFETY: GetSystemMetrics is a side-effect-free query with no pointers.
        let (left, top, width, height) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        let Some((nx, ny)) =
            super::absolute_normalized(x, y, left, top, left + width, top + height)
        else {
            return false;
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: i32::from(nx),
                    dy: i32::from(ny),
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: INJECT_TAG,
                },
            },
        };
        // SAFETY: input is a fully initialized INPUT; SendInput reads it
        // synchronously and the extra info marks it as Limina synthetic input.
        unsafe { SendInput(1, &input, std::mem::size_of::<INPUT>() as i32) == 1 }
    }

    /// Lock the cursor into a virtual-desktop rectangle; `None` releases it.
    pub fn clip_cursor(rect: Option<(i32, i32, i32, i32)>) -> bool {
        match rect {
            Some((left, top, right, bottom)) => {
                let rect = RECT {
                    left,
                    top,
                    right,
                    bottom,
                };
                // SAFETY: rect lives for the duration of the call.
                unsafe { ClipCursor(&rect) != 0 }
            }
            // SAFETY: a null rectangle releases the clip and is never dereferenced.
            None => unsafe { ClipCursor(std::ptr::null()) != 0 },
        }
    }

    pub fn mouse_present() -> bool {
        // SAFETY: no pointer arguments.
        unsafe { GetSystemMetrics(SM_MOUSEPRESENT) != 0 }
    }

    pub fn is_remote_desktop_session() -> bool {
        // SAFETY: GetSystemMetrics has no pointer arguments.
        unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
    }

    fn read_mouse_keys() -> Option<MouseKeys> {
        let mut keys = MouseKeys::default();
        // SAFETY: keys is a valid MOUSEKEYS output buffer.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETMOUSEKEYS,
                keys.cb_size,
                &mut keys as *mut MouseKeys as *mut _,
                0,
            )
        };
        (ok != 0).then_some(keys)
    }

    pub fn mouse_keys_flags() -> Option<u32> {
        read_mouse_keys().map(|keys| keys.dw_flags)
    }

    /// Replace only `MOUSEKEYS.dw_flags`, preserving the user's timing and
    /// speed fields. `SPIF_UPDATEINIFILE` is intentionally omitted so the
    /// change stays scoped to the current session.
    pub fn set_mouse_keys_flags(flags: u32) -> bool {
        // SPI_SETMOUSEKEYS replaces the whole structure. Read the user's current
        // timing/speed values first and change only the flags. If the read
        // fails, do not overwrite the user's settings with defaults.
        let Some(mut keys) = read_mouse_keys() else {
            return false;
        };
        keys.dw_flags = flags;
        // SAFETY: keys is a valid 28-byte MOUSEKEYS buffer; flags are standard
        // SPIF values. Omitting SPIF_UPDATEINIFILE avoids registry persistence.
        unsafe {
            SystemParametersInfoW(
                SPI_SETMOUSEKEYS,
                keys.cb_size,
                &mut keys as *mut MouseKeys as *mut _,
                SPIF_SENDCHANGE as SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
            ) != 0
        }
    }

    /// Snapshot the user's `dw_flags` into the crash marker, then enable Mouse
    /// Keys for this session with `MKF_REPLACENUMBERS` cleared. Returns
    /// `Ok(None)` without touching the marker when the user already enabled
    /// Mouse Keys.
    pub fn enable_temporary_mouse_keys() -> std::io::Result<Option<u32>> {
        let current_flags =
            mouse_keys_flags().ok_or_else(|| std::io::Error::other("SPI_GETMOUSEKEYS failed"))?;
        let TemporaryMouseKeysPlan::Enable {
            saved_flags,
            applied_flags,
        } = plan_temporary_mouse_keys(current_flags)
        else {
            return Ok(None);
        };
        let (state_dir, session) = recovery_marker_scope().ok_or_else(|| {
            std::io::Error::other("current session unavailable for MouseKeys marker")
        })?;
        let marker = encode_mouse_keys_marker(saved_flags);
        write_recovery_marker_contents(
            &state_dir,
            session,
            MOUSEKEYS_TEMP_PREFIX,
            marker.as_bytes(),
        )?;
        if !set_mouse_keys_flags(applied_flags) {
            return Err(std::io::Error::other(
                "SPI_SETMOUSEKEYS failed while enabling temporary MouseKeys",
            ));
        }
        Ok(Some(saved_flags))
    }

    /// Restore the exact saved `dw_flags` and clear the crash marker only
    /// after the system accepted the restore.
    pub fn restore_mouse_keys(saved_flags: u32) -> std::io::Result<()> {
        if !set_mouse_keys_flags(saved_flags) {
            return Err(std::io::Error::other(
                "SPI_SETMOUSEKEYS failed while restoring MouseKeys",
            ));
        }
        clear_mouse_keys_marker()
    }

    pub fn clear_mouse_keys_marker() -> std::io::Result<()> {
        let (state_dir, session) = recovery_marker_scope().ok_or_else(|| {
            std::io::Error::other("current session unavailable for MouseKeys marker")
        })?;
        clear_recovery_marker(&state_dir, session, MOUSEKEYS_TEMP_PREFIX)
    }

    /// Crash recovery path: restore an exact snapshot, or clear only the
    /// enable bit for legacy empty and malformed markers.
    pub fn recover_mouse_keys(recovery: MouseKeysRecovery) -> bool {
        let Some(current_flags) = mouse_keys_flags() else {
            return false;
        };
        let flags = recovered_mouse_keys_flags(recovery, current_flags);
        set_mouse_keys_flags(flags)
    }
}

#[cfg(target_os = "windows")]
pub use win32::{
    clear_mouse_keys_marker, clip_cursor, cursor_position, cursor_visible,
    enable_temporary_mouse_keys, hide_cursor, is_remote_desktop_session, monitors,
    mouse_keys_flags, mouse_present, move_cursor, raw_input_desktop, recover_mouse_keys,
    restore_cursor_visibility, restore_mouse_keys, set_mouse_keys_flags,
};

#[cfg(target_os = "windows")]
pub(crate) struct SystemCursor;

#[cfg(target_os = "windows")]
impl CursorControl for SystemCursor {
    fn position(&mut self) -> Option<(i32, i32)> {
        cursor_position()
    }

    fn visible(&mut self) -> Option<bool> {
        cursor_visible()
    }

    fn hide(&mut self) -> bool {
        hide_cursor()
    }

    fn restore_visibility(&mut self) -> bool {
        restore_cursor_visibility()
    }

    fn park_point(&self) -> Option<(i32, i32)> {
        safe_park_point(&monitors())
    }

    fn move_to(&mut self, x: i32, y: i32) -> bool {
        move_cursor(x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, x: i32, y: i32, width: i32, height: i32) -> DisplayMonitor {
        DisplayMonitor {
            name: name.to_owned(),
            x,
            y,
            width,
            height,
            scale_milli: 1000,
        }
    }

    fn scaled_monitor(
        name: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        scale_milli: u16,
    ) -> DisplayMonitor {
        DisplayMonitor {
            name: name.to_owned(),
            x,
            y,
            width,
            height,
            scale_milli,
        }
    }

    #[test]
    fn outer_edges_are_relative_and_seams_are_suppressed() {
        let mut monitors = vec![
            monitor("L", 0, 0, 1920, 1080),
            monitor("R", 1920, 0, 1920, 1080),
        ];
        sort_monitors(&mut monitors);
        assert_eq!(edge_at(&monitors, 0, 500, 1).unwrap().side, "left");
        assert_eq!(edge_at(&monitors, 3839, 500, 1).unwrap().side, "right");
        assert!(edge_at(&monitors, 1919, 500, 1).is_none());
        assert!(edge_at(&monitors, 1920, 500, 1).is_none());
        assert!(edge_at(&monitors, 500, 500, 1).is_none());
        assert_eq!(
            edges_at(&monitors, 0, 500, 1)
                .iter()
                .map(|edge| edge.side)
                .collect::<Vec<_>>(),
            vec!["left"]
        );
    }

    #[test]
    fn corners_return_both_outer_edges_in_stable_order() {
        let monitors = vec![
            monitor("L", 0, 0, 1920, 1080),
            monitor("R", 1920, 0, 1920, 1080),
        ];
        let top_left = edges_at(&monitors, 0, 0, 1);
        assert_eq!(
            top_left
                .iter()
                .map(|edge| (edge.output, edge.side))
                .collect::<Vec<_>>(),
            vec![(0, "left"), (0, "top")]
        );
        assert_eq!((top_left[0].x, top_left[0].y), (0, 0));
        assert_eq!((top_left[0].width, top_left[0].height), (1920, 1080));

        let bottom_right = edges_at(&monitors, 3839, 1079, 1);
        assert_eq!(
            bottom_right
                .iter()
                .map(|edge| (edge.output, edge.side))
                .collect::<Vec<_>>(),
            vec![(1, "right"), (1, "bottom")]
        );
        assert_eq!(
            edges_at(&monitors, 1919, 0, 1)
                .iter()
                .map(|edge| (edge.output, edge.side))
                .collect::<Vec<_>>(),
            vec![(0, "top")]
        );
        assert_eq!(
            edges_at(&monitors, 1920, 0, 1)
                .iter()
                .map(|edge| (edge.output, edge.side))
                .collect::<Vec<_>>(),
            vec![(1, "top")]
        );
    }

    #[test]
    fn diagonal_corner_contact_does_not_suppress_outer_edges() {
        let monitors = vec![
            monitor("A", 0, 0, 100, 100),
            monitor("B", 100, 100, 100, 100),
        ];
        assert_eq!(
            edges_at(&monitors, 99, 99, 1)
                .iter()
                .map(|edge| (edge.output, edge.side))
                .collect::<Vec<_>>(),
            vec![(0, "right"), (0, "bottom")]
        );
        assert_eq!(
            edges_at(&monitors, 100, 100, 1)
                .iter()
                .map(|edge| (edge.output, edge.side))
                .collect::<Vec<_>>(),
            vec![(1, "left"), (1, "top")]
        );
    }

    #[test]
    fn monitors_become_stable_output_announces() {
        let mut monitors = vec![
            monitor("R", 1920, 0, 1920, 1080),
            monitor("L", -1920, 0, 1920, 1080),
        ];
        sort_monitors(&mut monitors);
        let outputs = output_announces(&monitors);
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].id, 0);
        assert_eq!(outputs[0].x, -1920);
        assert_eq!(outputs[1].id, 1);
        assert_eq!(outputs[1].x, 1920);
        assert!(outputs.iter().all(|output| output.width == 1920));
    }

    #[test]
    fn physical_cursor_position_maps_to_logical_workspace() {
        let mut monitors = vec![
            scaled_monitor("primary", 0, 0, 1920, 1080, 1000),
            scaled_monitor("secondary", 1920, 0, 3840, 2160, 2000),
        ];
        sort_monitors(&mut monitors);
        assert_eq!(
            logical_cursor_position(&monitors, 960, 540),
            Some((960, 540))
        );
        assert_eq!(
            logical_cursor_position(&monitors, 3840, 1080),
            Some((2880, 540))
        );
        assert_eq!(logical_cursor_position(&monitors, 2000, 0), Some((1960, 0)));
        assert_eq!(logical_cursor_position(&monitors, 10_000, 500), None);
    }

    #[test]
    fn single_high_dpi_monitor_is_reported_in_logical_pixels() {
        let mut monitors = vec![scaled_monitor("4K", 0, 0, 3840, 2160, 2000)];
        sort_monitors(&mut monitors);
        let outputs = output_announces(&monitors);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].x, 0);
        assert_eq!(outputs[0].y, 0);
        assert_eq!(outputs[0].width, 1920);
        assert_eq!(outputs[0].height, 1080);
        assert_eq!(outputs[0].scale_milli, 2000);
    }

    #[test]
    fn mixed_dpi_secondary_right_uses_primary_logical_edge() {
        let mut monitors = vec![
            scaled_monitor("primary", 0, 0, 1920, 1080, 1000),
            scaled_monitor("secondary", 1920, 0, 3840, 2160, 2000),
        ];
        sort_monitors(&mut monitors);
        let outputs = output_announces(&monitors);
        assert_eq!(outputs.len(), 2);
        assert_eq!(
            (
                outputs[0].x,
                outputs[0].y,
                outputs[0].width,
                outputs[0].height
            ),
            (0, 0, 1920, 1080)
        );
        assert_eq!(
            (
                outputs[1].x,
                outputs[1].y,
                outputs[1].width,
                outputs[1].height
            ),
            (1920, 0, 1920, 1080)
        );
    }

    #[test]
    fn mixed_dpi_secondary_left_uses_propagated_negative_origin() {
        let mut monitors = vec![
            scaled_monitor("primary", 0, 0, 1920, 1080, 1000),
            scaled_monitor("secondary", -3840, 0, 3840, 2160, 2000),
        ];
        sort_monitors(&mut monitors);
        let outputs = output_announces(&monitors);
        assert_eq!(outputs.len(), 2);
        assert_eq!(
            (
                outputs[0].x,
                outputs[0].y,
                outputs[0].width,
                outputs[0].height
            ),
            (-1920, 0, 1920, 1080)
        );
        assert_eq!(
            (
                outputs[1].x,
                outputs[1].y,
                outputs[1].width,
                outputs[1].height
            ),
            (0, 0, 1920, 1080)
        );
    }

    #[test]
    fn mixed_dpi_secondary_above_and_below_use_propagated_vertical_origins() {
        let mut above = vec![
            scaled_monitor("primary", 0, 0, 1920, 1080, 1000),
            scaled_monitor("secondary", 0, -2160, 3840, 2160, 2000),
        ];
        sort_monitors(&mut above);
        let outputs = output_announces(&above);
        assert_eq!(
            (
                outputs[0].x,
                outputs[0].y,
                outputs[0].width,
                outputs[0].height
            ),
            (0, -1080, 1920, 1080)
        );
        assert_eq!(
            (
                outputs[1].x,
                outputs[1].y,
                outputs[1].width,
                outputs[1].height
            ),
            (0, 0, 1920, 1080)
        );

        let mut below = vec![
            scaled_monitor("primary", 0, 0, 1920, 1080, 1000),
            scaled_monitor("secondary", 0, 1080, 3840, 2160, 2000),
        ];
        sort_monitors(&mut below);
        let outputs = output_announces(&below);
        assert_eq!(
            (
                outputs[0].x,
                outputs[0].y,
                outputs[0].width,
                outputs[0].height
            ),
            (0, 0, 1920, 1080)
        );
        assert_eq!(
            (
                outputs[1].x,
                outputs[1].y,
                outputs[1].width,
                outputs[1].height
            ),
            (0, 1080, 1920, 1080)
        );
    }

    #[test]
    fn low_dpi_right_of_high_dpi_meets_at_high_dpi_logical_edge() {
        let mut monitors = vec![
            scaled_monitor("high", 0, 0, 3840, 2160, 2000),
            scaled_monitor("low", 3840, 0, 1920, 1080, 1000),
        ];
        sort_monitors(&mut monitors);
        let outputs = output_announces(&monitors);
        assert_eq!(outputs.len(), 2);
        assert_eq!(
            (
                outputs[0].x,
                outputs[0].y,
                outputs[0].width,
                outputs[0].height
            ),
            (0, 0, 1920, 1080)
        );
        assert_eq!(
            (
                outputs[1].x,
                outputs[1].y,
                outputs[1].width,
                outputs[1].height
            ),
            (1920, 0, 1920, 1080)
        );
        assert_eq!(outputs[1].scale_milli, 1000);
    }

    #[test]
    fn negative_mixed_dpi_neighbour_chain_propagates_each_own_extent() {
        // primary(100%) <- high(200%) <- low(100%) all touching horizontally.
        let mut monitors = vec![
            scaled_monitor("primary", 0, 0, 1920, 1080, 1000),
            scaled_monitor("high", -3840, 0, 3840, 2160, 2000),
            scaled_monitor("low", -5760, 0, 1920, 1080, 1000),
        ];
        sort_monitors(&mut monitors);
        let outputs = output_announces(&monitors);
        assert_eq!(outputs.len(), 3);
        assert_eq!(
            (
                outputs[0].x,
                outputs[0].y,
                outputs[0].width,
                outputs[0].height
            ),
            (-3840, 0, 1920, 1080)
        );
        assert_eq!(
            (
                outputs[1].x,
                outputs[1].y,
                outputs[1].width,
                outputs[1].height
            ),
            (-1920, 0, 1920, 1080)
        );
        assert_eq!(
            (
                outputs[2].x,
                outputs[2].y,
                outputs[2].width,
                outputs[2].height
            ),
            (0, 0, 1920, 1080)
        );
    }

    #[test]
    fn uniform_dpi_layout_keeps_exact_absolute_origins() {
        let mut monitors = vec![
            scaled_monitor("left", -2880, 0, 2880, 1620, 1500),
            scaled_monitor("center", 0, 0, 2880, 1620, 1500),
            scaled_monitor("right", 2880, 0, 2880, 1620, 1500),
        ];
        sort_monitors(&mut monitors);
        let outputs = output_announces(&monitors);
        assert_eq!(
            outputs
                .iter()
                .map(|output| (output.x, output.width, output.height))
                .collect::<Vec<_>>(),
            vec![(-1920, 1920, 1080), (0, 1920, 1080), (1920, 1920, 1080)]
        );
    }

    #[test]
    fn nonuniform_dpi_uses_documented_normalized_scale() {
        assert_eq!(dpi_pair_to_scale_milli(96, 192), 2000);
        assert_eq!(dpi_pair_to_scale_milli(144, 96), 1500);
        assert_eq!(dpi_pair_to_scale_milli(0, 0), 1000);
    }

    #[test]
    fn raw_mouse_desktop_selects_primary_or_virtual_bounds() {
        let primary = VirtualDesktop::new(0, 0, 1920, 1080);
        let all = VirtualDesktop::new(-1920, -200, 3840, 1280);
        assert_eq!(raw_mouse_desktop(false, primary, all), Some(primary));
        assert_eq!(raw_mouse_desktop(true, primary, all), Some(all));
        assert_eq!(
            raw_mouse_desktop(false, VirtualDesktop::new(0, 0, 1, 1080), all),
            None
        );
        assert_eq!(
            raw_mouse_desktop(true, primary, VirtualDesktop::new(0, 0, 1920, 0)),
            None
        );
    }

    #[test]
    fn dpi_and_absolute_coordinates_are_bounded() {
        assert_eq!(dpi_to_scale_milli(96), 1000);
        assert_eq!(dpi_to_scale_milli(192), 2000);
        assert_eq!(dpi_to_scale_milli(0), 1000);
        assert_eq!(
            absolute_normalized(-100, -100, 0, 0, 1920, 1080),
            Some((0, 0))
        );
        assert_eq!(
            absolute_normalized(5000, 5000, 0, 0, 1920, 1080),
            Some((65_535, 65_535))
        );
        assert_eq!(absolute_normalized(0, 0, 10, 10, 10, 10), None);
    }

    #[test]
    fn mouse_keys_are_needed_only_without_a_pointer_device() {
        assert!(!needs_mouse_keys(true));
        assert!(needs_mouse_keys(false));
    }

    #[test]
    fn mouse_keys_layout_matches_windows_sdk() {
        assert_eq!(std::mem::size_of::<MouseKeys>(), 28);
        let keys = MouseKeys::default();
        assert_eq!(keys.cb_size, 28);
        assert_eq!(keys.dw_flags, 0);
        assert_eq!(keys.i_max_speed, 10);
        assert_eq!(keys.i_time_to_max_speed, 100);
        assert_eq!(keys.i_ctrl_speed, 1);
        assert_eq!(keys.dw_reserved1, 0);
        assert_eq!(keys.dw_reserved2, 0);
    }

    #[test]
    fn temporary_mouse_keys_clear_replace_numbers_then_restore_exact_snapshot() {
        let original = MKF_REPLACENUMBERS | 0x3e;
        let TemporaryMouseKeysPlan::Enable {
            saved_flags,
            applied_flags,
        } = plan_temporary_mouse_keys(original)
        else {
            panic!("disabled Mouse Keys must plan a temporary enable");
        };
        assert_eq!(saved_flags, original);
        assert_ne!(applied_flags & MKF_MOUSEKEYSON, 0);
        assert_eq!(applied_flags & MKF_REPLACENUMBERS, 0);
        assert_eq!(
            applied_flags,
            (original | MKF_MOUSEKEYSON) & !MKF_REPLACENUMBERS
        );
        assert_eq!(temporary_mouse_keys_flags(original), applied_flags);
        assert_eq!(
            recovered_mouse_keys_flags(MouseKeysRecovery::RestoreFlags(saved_flags), applied_flags),
            original,
            "restore must write the exact original flags, including REPLACENUMBERS"
        );
    }

    #[test]
    fn user_enabled_mouse_keys_is_a_noop_plan() {
        let user_flags = MKF_MOUSEKEYSON | MKF_REPLACENUMBERS | 0x20;
        assert_eq!(
            plan_temporary_mouse_keys(user_flags),
            TemporaryMouseKeysPlan::AlreadyEnabled
        );
    }

    #[test]
    fn mouse_keys_marker_round_trips_hex() {
        for flags in [0u32, 0x3e, MKF_REPLACENUMBERS, 0xbe, u32::MAX] {
            let encoded = encode_mouse_keys_marker(flags);
            assert_eq!(encoded.len(), 10);
            assert!(encoded.starts_with("0x"));
            assert_eq!(encoded, encoded.to_ascii_lowercase());
            assert_eq!(
                parse_mouse_keys_marker(encoded.as_bytes()),
                MouseKeysMarker::Snapshot(flags)
            );
            assert_eq!(
                parse_mouse_keys_marker(&encoded.as_bytes()[2..]),
                MouseKeysMarker::Snapshot(flags)
            );
            assert_eq!(
                MouseKeysMarker::Snapshot(flags).recovery(),
                MouseKeysRecovery::RestoreFlags(flags)
            );
        }
    }

    #[test]
    fn empty_mouse_keys_marker_clears_only_the_enable_bit() {
        assert_eq!(parse_mouse_keys_marker(b""), MouseKeysMarker::LegacyEmpty);
        assert_eq!(
            MouseKeysMarker::LegacyEmpty.recovery(),
            MouseKeysRecovery::ClearEnableBit
        );
        let current = MKF_MOUSEKEYSON | 0x3e;
        assert_eq!(
            recovered_mouse_keys_flags(MouseKeysMarker::LegacyEmpty.recovery(), current),
            current & !MKF_MOUSEKEYSON
        );
        assert_ne!(
            recovered_mouse_keys_flags(MouseKeysRecovery::ClearEnableBit, current),
            0
        );
    }

    #[test]
    fn malformed_mouse_keys_marker_never_restores_zero_flags() {
        for bytes in [
            b" ".as_slice(),
            b"not-hex".as_slice(),
            b"0x".as_slice(),
            b"0x000000001".as_slice(),
            &[0xff, 0xfe],
        ] {
            assert_eq!(parse_mouse_keys_marker(bytes), MouseKeysMarker::Malformed);
            assert_eq!(
                MouseKeysMarker::Malformed.recovery(),
                MouseKeysRecovery::ClearEnableBit
            );
            let current = MKF_MOUSEKEYSON | 0x20;
            let recovered =
                recovered_mouse_keys_flags(MouseKeysMarker::Malformed.recovery(), current);
            assert_eq!(recovered, 0x20);
            assert_ne!(recovered, 0);
        }
    }

    #[derive(Default)]
    struct FakeCursor {
        position: Option<(i32, i32)>,
        visible: Option<bool>,
        park_point: Option<(i32, i32)>,
        hide_result: bool,
        fail_restore_visibility: bool,
        fail_move: bool,
        fail_next_move: bool,
        hide_calls: u32,
        restore_visibility_calls: u32,
        move_calls: Vec<((i32, i32), bool)>,
    }

    impl CursorControl for FakeCursor {
        fn position(&mut self) -> Option<(i32, i32)> {
            self.position
        }

        fn visible(&mut self) -> Option<bool> {
            self.visible
        }

        fn hide(&mut self) -> bool {
            self.hide_calls += 1;
            self.hide_result
        }

        fn restore_visibility(&mut self) -> bool {
            self.restore_visibility_calls += 1;
            !self.fail_restore_visibility
        }

        fn park_point(&self) -> Option<(i32, i32)> {
            self.park_point
        }

        fn move_to(&mut self, x: i32, y: i32) -> bool {
            let failed = self.fail_move || self.fail_next_move;
            if self.fail_next_move {
                self.fail_next_move = false;
            }
            self.move_calls.push(((x, y), !failed));
            if !failed {
                self.position = Some((x, y));
            }
            !failed
        }
    }

    #[test]
    fn safe_park_point_uses_an_interior_point_of_a_usable_monitor() {
        let monitors = vec![
            monitor("tiny", 0, 0, 2, 2),
            monitor("left", -1920, 0, 1920, 1080),
        ];
        assert_eq!(safe_park_point(&monitors), Some((-960, 540)));
        assert_eq!(safe_park_point(&[monitor("tiny", 0, 0, 2, 2)]), None);
    }

    #[test]
    fn recovery_sentinels_restore_then_delete_and_keep_failed_markers() {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "limina-display-sentinel-{}-{unique}",
            std::process::id()
        ));
        let session = 7u32;
        assert_eq!(
            recovery_marker_path(&dir, session, CURSOR_HIDDEN_PREFIX)
                .file_name()
                .and_then(|name| name.to_str()),
            Some("cursor-hidden.session-7")
        );
        assert_eq!(
            recovery_marker_path(&dir, session, MOUSEKEYS_TEMP_PREFIX)
                .file_name()
                .and_then(|name| name.to_str()),
            Some("mousekeys-temp.session-7")
        );
        write_recovery_marker(&dir, session, CURSOR_HIDDEN_PREFIX).expect("cursor marker");
        let original = MKF_REPLACENUMBERS | 0x3e;
        write_recovery_marker_contents(
            &dir,
            session,
            MOUSEKEYS_TEMP_PREFIX,
            encode_mouse_keys_marker(original).as_bytes(),
        )
        .expect("mousekeys marker");
        write_recovery_marker(&dir, session + 1, CURSOR_HIDDEN_PREFIX).expect("other session");

        let mut seen_mouse_keys = None;
        let recovered = recover_session_sentinels(
            &dir,
            session,
            || true,
            |recovery| {
                seen_mouse_keys = Some(recovery);
                true
            },
        );
        assert_eq!(
            recovered,
            SentinelRecovery {
                cursor: true,
                mouse_keys: true,
            }
        );
        assert_eq!(
            seen_mouse_keys,
            Some(MouseKeysRecovery::RestoreFlags(original))
        );
        assert!(!recovery_marker_present(
            &dir,
            session,
            CURSOR_HIDDEN_PREFIX
        ));
        assert!(!recovery_marker_present(
            &dir,
            session,
            MOUSEKEYS_TEMP_PREFIX
        ));
        assert!(
            recovery_marker_present(&dir, session + 1, CURSOR_HIDDEN_PREFIX),
            "other sessions' markers stay untouched"
        );

        // A failed restore must keep its marker so the next helper retries.
        write_recovery_marker(&dir, session, CURSOR_HIDDEN_PREFIX).expect("cursor marker");
        write_recovery_marker_contents(
            &dir,
            session,
            MOUSEKEYS_TEMP_PREFIX,
            encode_mouse_keys_marker(original).as_bytes(),
        )
        .expect("mousekeys marker");
        let recovered = recover_session_sentinels(&dir, session, || false, |_| false);
        assert_eq!(recovered, SentinelRecovery::default());
        assert!(recovery_marker_present(&dir, session, CURSOR_HIDDEN_PREFIX));
        assert!(recovery_marker_present(
            &dir,
            session,
            MOUSEKEYS_TEMP_PREFIX
        ));

        // An unreadable marker must not report success or guess flags; the
        // marker stays for the next helper startup to retry.
        let blocker = dir.join("blocked");
        write_recovery_marker(&blocker, session, MOUSEKEYS_TEMP_PREFIX).expect("nested marker");
        let nested = blocker.join("mousekeys-temp.session-7");
        let _ = std::fs::remove_file(&nested);
        std::fs::create_dir(&nested).expect("directory in place of marker");
        let mut restored_unreadable = false;
        let recovered = recover_session_sentinels(
            &blocker,
            session,
            || true,
            |_| {
                restored_unreadable = true;
                true
            },
        );
        assert!(!restored_unreadable);
        assert!(!recovered.mouse_keys);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_passes_legacy_and_malformed_mouse_keys_modes() {
        let dir = std::env::temp_dir().join(format!(
            "limina-display-mousekeys-marker-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let session = 9u32;

        write_recovery_marker(&dir, session, MOUSEKEYS_TEMP_PREFIX).expect("legacy marker");
        let mut seen = None;
        let recovered = recover_session_sentinels(
            &dir,
            session,
            || true,
            |recovery| {
                seen = Some(recovery);
                true
            },
        );
        assert!(recovered.mouse_keys);
        assert_eq!(seen, Some(MouseKeysRecovery::ClearEnableBit));
        assert!(!recovery_marker_present(
            &dir,
            session,
            MOUSEKEYS_TEMP_PREFIX
        ));

        write_recovery_marker_contents(
            &dir,
            session,
            MOUSEKEYS_TEMP_PREFIX,
            b"not-a-flags-snapshot",
        )
        .expect("malformed marker");
        let mut seen = None;
        let recovered = recover_session_sentinels(
            &dir,
            session,
            || true,
            |recovery| {
                seen = Some(recovery);
                true
            },
        );
        assert!(recovered.mouse_keys);
        assert_eq!(seen, Some(MouseKeysRecovery::ClearEnableBit));

        // A malformed marker whose recovery fails stays for the next startup.
        write_recovery_marker_contents(&dir, session, MOUSEKEYS_TEMP_PREFIX, &[0xff])
            .expect("malformed marker");
        let recovered = recover_session_sentinels(&dir, session, || true, |_| false);
        assert!(!recovered.mouse_keys);
        assert!(recovery_marker_present(
            &dir,
            session,
            MOUSEKEYS_TEMP_PREFIX
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_park_reports_saved_restore_target_after_restore() {
        let cursor = FakeCursor {
            position: Some((1919, 500)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        assert_eq!(park.restore_target(), Some((1919, 500)));
        assert!(park.restore());
        assert_eq!(
            park.restore_target(),
            Some((1919, 500)),
            "the saved target survives until the next capture begins"
        );
    }

    #[test]
    fn cursor_park_hides_parks_and_restores_once() {
        let cursor = FakeCursor {
            position: Some((100, 200)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        assert!(park.is_active());
        assert_eq!(park.control.hide_calls, 1);
        assert_eq!(park.control.move_calls, vec![((50, 60), true)]);
        assert_eq!(park.control.position, Some((50, 60)));

        // Re-entering must not overwrite the saved original state.
        assert!(park.begin());
        assert_eq!(park.control.hide_calls, 1);
        assert_eq!(park.control.move_calls.len(), 1);

        park.restore();
        assert!(!park.is_active());
        assert_eq!(park.control.position, Some((100, 200)));
        assert_eq!(park.control.restore_visibility_calls, 1);
        assert_eq!(
            park.control.move_calls,
            vec![((50, 60), true), ((100, 200), true)]
        );

        park.restore();
        assert_eq!(park.control.restore_visibility_calls, 1);
        assert_eq!(park.control.move_calls.len(), 2);
    }

    #[test]
    fn cursor_park_preserves_an_already_hidden_cursor() {
        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: Some(false),
            park_point: Some((50, 60)),
            hide_result: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        assert_eq!(park.control.hide_calls, 0);
        assert_eq!(park.control.move_calls, vec![((50, 60), true)]);

        park.restore();
        assert_eq!(park.control.position, Some((10, 20)));
        assert_eq!(park.control.restore_visibility_calls, 0);
    }

    #[test]
    fn cursor_park_skips_visibility_when_it_cannot_be_queried() {
        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: None,
            park_point: Some((50, 60)),
            hide_result: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        assert_eq!(park.control.hide_calls, 0);
        park.restore();
        assert_eq!(park.control.position, Some((10, 20)));
        assert_eq!(park.control.restore_visibility_calls, 0);
    }

    #[test]
    fn cursor_park_handles_unknown_position_and_visibility() {
        let cursor = FakeCursor {
            position: None,
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        assert!(park.control.move_calls.is_empty());
        park.restore();
        assert_eq!(park.control.restore_visibility_calls, 1);
        assert!(park.control.move_calls.is_empty());
        assert!(!park.is_active());

        let cursor = FakeCursor {
            position: None,
            visible: Some(false),
            park_point: Some((50, 60)),
            hide_result: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(!park.begin());
        park.restore();
        assert_eq!(park.control.hide_calls, 0);
        assert!(park.control.move_calls.is_empty());
        assert_eq!(park.control.restore_visibility_calls, 0);
    }

    #[test]
    fn cursor_park_handles_failed_move_and_hide() {
        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: true,
            fail_move: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        assert_eq!(
            park.restore_target(),
            Some((10, 20)),
            "visibility-only capture must retain the queried original position when parking fails"
        );
        assert_eq!(park.control.move_calls, vec![((50, 60), false)]);
        park.restore();
        assert_eq!(park.control.position, Some((10, 20)));
        assert_eq!(park.control.restore_visibility_calls, 1);
        assert_eq!(park.restore_target(), Some((10, 20)));
        assert!(!park.is_active());
        assert_eq!(
            park.control.move_calls,
            vec![((50, 60), false)],
            "a failed park must not trigger a spurious restore move"
        );

        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: false,
            fail_move: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(!park.begin());
        assert!(!park.is_active());
        park.restore();
        assert_eq!(park.control.restore_visibility_calls, 0);
        assert_eq!(park.control.move_calls, vec![((50, 60), false)]);
    }

    #[test]
    fn cursor_park_handles_hide_failure_with_position_park() {
        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: false,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        park.restore();
        assert_eq!(park.control.position, Some((10, 20)));
        assert_eq!(park.control.restore_visibility_calls, 0);
        assert!(!park.is_active());
    }

    #[test]
    fn cursor_park_retries_failed_position_restore_without_rehiding() {
        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        park.control.fail_next_move = true;
        park.restore();
        assert_eq!(park.control.restore_visibility_calls, 1);
        assert_eq!(park.control.position, Some((50, 60)));
        assert!(park.is_active());

        park.restore();
        assert_eq!(park.control.position, Some((10, 20)));
        assert_eq!(park.control.restore_visibility_calls, 1);
        assert!(!park.is_active());
    }

    #[test]
    fn cursor_park_retries_failed_visibility_restore() {
        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: true,
            fail_restore_visibility: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        park.restore();
        assert_eq!(park.control.position, Some((10, 20)));
        assert_eq!(park.control.restore_visibility_calls, 1);
        assert!(park.is_active());

        park.control.fail_restore_visibility = false;
        park.restore();
        assert_eq!(park.control.restore_visibility_calls, 2);
        assert_eq!(park.control.move_calls.len(), 2);
        assert!(!park.is_active());
    }

    #[test]
    fn cursor_park_begin_handles_a_failed_position_restore() {
        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        park.control.fail_next_move = true;
        park.restore();
        assert!(park.is_active());

        // begin retries the restore first; the one-shot failure is gone, so
        // it completes that restore and starts a fresh parked capture.
        assert!(park.begin());
        assert!(park.is_active());
        assert_eq!(park.control.position, Some((50, 60)));
        assert_eq!(park.control.hide_calls, 2);
        assert_eq!(park.control.restore_visibility_calls, 1);
    }

    #[test]
    fn cursor_park_begin_rearms_during_persistent_restore_failure() {
        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        park.control.fail_move = true;
        park.restore();
        assert!(park.is_active());

        assert!(park.begin());
        assert!(park.is_active());
        assert_eq!(park.control.hide_calls, 2);
        assert_eq!(park.control.restore_visibility_calls, 1);

        park.control.fail_move = false;
        park.restore();
        assert!(!park.is_active());
        assert_eq!(park.control.position, Some((10, 20)));
        assert_eq!(park.control.restore_visibility_calls, 2);
    }

    #[test]
    fn cursor_park_begin_reparks_after_visibility_restore_failure() {
        let cursor = FakeCursor {
            position: Some((10, 20)),
            visible: Some(true),
            park_point: Some((50, 60)),
            hide_result: true,
            fail_restore_visibility: true,
            ..FakeCursor::default()
        };
        let mut park = CursorPark::new(cursor);
        assert!(park.begin());
        park.restore();
        assert!(park.is_active());

        assert!(park.begin());
        assert!(park.is_active());
        assert_eq!(park.control.position, Some((50, 60)));
        assert_eq!(park.control.hide_calls, 1);
        assert_eq!(park.control.restore_visibility_calls, 2);

        park.control.fail_restore_visibility = false;
        park.restore();
        assert!(!park.is_active());
        assert_eq!(park.control.position, Some((10, 20)));
        assert_eq!(park.control.restore_visibility_calls, 3);
    }
}
