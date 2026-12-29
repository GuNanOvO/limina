//! Windows notification-area icon and close-to-tray lifecycle.
//!
//! A dedicated thread owns a hidden window and its Win32 message loop, so the
//! tray never blocks the egui UI thread. Menu actions travel through the
//! same [`Action`] channel as the Linux tray; the model worker remains the only
//! code that mutates [`Model`].

use std::cell::RefCell;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, HICON, ICONINFO,
    IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LoadIconW, LoadImageW, MF_DISABLED, MF_GRAYED,
    MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WM_APP, WM_CANCELMODE, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_ENDSESSION,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_QUERYENDSESSION, WM_RBUTTONUP, WNDCLASSW,
    WS_EX_TOOLWINDOW,
};

use crate::i18n::{Key, t};
use crate::model::{
    Action, Model, TrayAction, TrayIconState, TrayNetwork, clipboard_transfer_label,
    service_online, tray_attention, tray_can_toggle_presence, tray_icon_state,
    tray_inactive_networks, tray_presence_away, tray_status_text, tray_tooltip_text,
};
use crate::tray::icons;

/// Callback message sent by the shell to the hidden window.
const TRAY_CALLBACK_MESSAGE: u32 = WM_APP + 1;
/// Internal request to stop and destroy the hidden tray window.
const STOP_MESSAGE: u32 = WM_APP + 2;
/// Internal request to apply a changed tooltip or tray icon state.
const UPDATE_MESSAGE: u32 = WM_APP + 3;
/// Shell notification icon id; the window only owns one icon.
const TRAY_ICON_ID: u32 = 1;
/// Resource id of the application icon embedded by build.rs.
const TRAY_ICON_RESOURCE: usize = 1;
/// Tooltip text shown when the pointer rests on the notification icon.
const TOOLTIP: &str = "Limina";
/// How long shutdown waits for the tray thread before detaching it.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);
/// Shell broadcast message sent after Explorer (re)starts.
const TASKBAR_CREATED_NAME: &str = "TaskbarCreated";

const SHOW_ID: usize = 1;
const CAPTURE_ID: usize = 2;
const PAIR_ID: usize = 3;
const LAYOUT_ID: usize = 4;
const QUIT_ID: usize = 5;
const DISCOVER_ID: usize = 6;
const RECONNECT_ID: usize = 7;
const NETWORK_TOGGLE_ID: usize = 8;
const TAKE_FOCUS_ID: usize = 9;
const PENDING_ACCEPT_ID: usize = 10;
const PENDING_DECLINE_ID: usize = 11;
const TRANSFER_CANCEL_ID: usize = 12;
const GAME_MODE_ID: usize = 13;
const NETWORK_SWITCH_BASE_ID: usize = 100;

/// Platform-neutral handle used by the model worker to refresh the menu.
pub(crate) struct TrayHandle {
    window: isize,
    model: Arc<Mutex<Model>>,
    last: Mutex<Option<TraySnapshot>>,
    pending: Arc<Mutex<Option<TraySnapshot>>>,
    // Mutex keeps the handle Sync: the worker holds `&TrayHandle` across the
    // `update` await, while only Drop touches the receiver.
    done: Mutex<mpsc::Receiver<()>>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TraySnapshot {
    tooltip: String,
    icon_state: TrayIconState,
    attention: bool,
}

fn tray_snapshot(model: &Model) -> TraySnapshot {
    TraySnapshot {
        tooltip: tray_tooltip(model),
        icon_state: tray_icon_state(model),
        attention: tray_attention(model),
    }
}

fn snapshot_icon(icons: &[isize; 6], snapshot: &TraySnapshot) -> HICON {
    let index = snapshot.icon_state.index() * 2 + usize::from(snapshot.attention);
    icons[index] as HICON
}

impl TrayHandle {
    /// Refresh the notification-area tooltip and state icon on the tray
    /// thread only when the visible state actually changed.
    pub(crate) async fn update(&self) {
        let Ok(snapshot) = self.model.lock().map(|model| tray_snapshot(&model)) else {
            return;
        };
        let changed = match self.last.lock() {
            Ok(mut last) => {
                if last.as_ref() == Some(&snapshot) {
                    false
                } else {
                    *last = Some(snapshot.clone());
                    true
                }
            }
            Err(_) => true,
        };
        if changed {
            if let Ok(mut pending) = self.pending.lock() {
                *pending = Some(snapshot);
            }
            // SAFETY: window is the live tray window for the process lifetime.
            unsafe {
                PostMessageW(self.window as HWND, UPDATE_MESSAGE, 0, 0);
            }
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        // Remove the icon from the worker thread before asking the tray
        // thread to stop, so quitting does not depend on the message loop
        // being responsive.
        remove_icon(self.window as HWND);
        // SAFETY: `window` was returned by a successful CreateWindowExW call
        // and the tray thread keeps it alive until it processes these
        // messages. Cancelling menu mode first lets a right-click menu that is
        // still open release TrackPopupMenu; STOP_MESSAGE then destroys the
        // window and runs the thread's normal shutdown path.
        unsafe {
            PostMessageW(self.window as HWND, WM_CANCELMODE, 0, 0);
            PostMessageW(self.window as HWND, STOP_MESSAGE, 0, 0);
        }
        let finished = match self.done.lock() {
            Ok(done) => matches!(
                done.recv_timeout(STOP_TIMEOUT),
                Ok(()) | Err(RecvTimeoutError::Disconnected)
            ),
            Err(_) => false,
        };
        if finished {
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        } else {
            // A menu loop or a blocked shell call owns the thread; do not
            // hold process exit hostage, but leave a diagnostic behind.
            tracing::warn!("Windows tray thread did not stop in time; detaching");
        }
    }
}

/// Start the notification-area thread and wait until the icon is installed.
///
/// Returns `None` when the thread cannot be started, window/icon creation
/// fails, or setup does not report back. The caller then leaves the window
/// visible instead of hiding it with no way to restore it.
pub(crate) async fn spawn(
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
) -> Option<TrayHandle> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let handle_model = Arc::clone(&model);
    let pending = Arc::new(Mutex::new(None));
    let thread_pending = Arc::clone(&pending);
    let thread = match thread::Builder::new()
        .name("limina-tray".to_owned())
        .spawn(move || run(model, actions, thread_pending, ready_tx, done_tx))
    {
        Ok(thread) => thread,
        Err(err) => {
            tracing::warn!(%err, "failed to start the Windows tray thread");
            return None;
        }
    };
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok((window, initial))) => Some(TrayHandle {
            window,
            model: handle_model,
            last: Mutex::new(Some(initial)),
            pending,
            done: Mutex::new(done_rx),
            thread: Some(thread),
        }),
        Ok(Err(err)) => {
            tracing::warn!(%err, "Windows tray setup failed");
            None
        }
        Err(err) => {
            tracing::warn!(%err, "Windows tray setup did not complete");
            None
        }
    }
}

/// Tray-thread entry point.
fn run(
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
    pending: Arc<Mutex<Option<TraySnapshot>>>,
    ready: Sender<Result<(isize, TraySnapshot), String>>,
    done: Sender<()>,
) {
    let result = setup(model, actions, pending);
    match result {
        Ok((window, initial)) => {
            if ready.send(Ok((window as isize, initial))).is_err() {
                // The caller timed out before the icon was ready; tear the
                // window down instead of leaving a detached message loop.
                remove_icon(window);
                // SAFETY: `window` was created by `setup` on this thread.
                unsafe {
                    DestroyWindow(window);
                }
            } else {
                message_loop();
                remove_icon(window);
            }
        }
        Err(err) => {
            tracing::warn!(%err, "Windows tray setup failed");
            let _ = ready.send(Err(err));
        }
    }
    CONTEXT.with(|slot| {
        let _ = slot.borrow_mut().take();
    });
    // Wake a bounded TrayHandle drop even when setup failed or the caller
    // timed out; the receiver is disconnected in those cases.
    let _ = done.send(());
}

/// Per-window data reachable from the window procedure on the tray thread.
struct TrayContext {
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
    icons: [isize; 6],
    owns_icons: bool,
    last: Mutex<TraySnapshot>,
    pending: Arc<Mutex<Option<TraySnapshot>>>,
    taskbar_created_message: u32,
}

impl Drop for TrayContext {
    fn drop(&mut self) {
        if self.owns_icons {
            for (index, icon) in self.icons.into_iter().enumerate() {
                if icon != 0 && !self.icons[..index].contains(&icon) {
                    // SAFETY: owned icons came from CreateIconIndirect or
                    // LoadImage without sharing; repeated fallback slots are
                    // destroyed once via the unique-handle check above.
                    unsafe {
                        DestroyIcon(icon as HICON);
                    }
                }
            }
        }
    }
}

thread_local! {
    /// The tray window procedure only runs on this thread, so a thread-local
    /// avoids passing pointers through `GWLP_USERDATA`.
    static CONTEXT: RefCell<Option<Arc<TrayContext>>> = const { RefCell::new(None) };
}

fn current_context() -> Option<Arc<TrayContext>> {
    CONTEXT.with(|slot| slot.borrow().clone())
}

fn send_action(action: Action) {
    if let Some(context) = current_context() {
        let _ = context.actions.send(action);
    }
}

fn send_action_checked(action: Action) -> bool {
    current_context().is_some_and(|context| context.actions.send(action).is_ok())
}

fn request_clean_quit(window: HWND) {
    if !send_action_checked(Action::Quit { force: true }) {
        remove_icon(window);
        // SAFETY: `window` is the live tray window that received the close
        // or session-end message on this thread.
        unsafe {
            DestroyWindow(window);
        }
    }
}

/// Create the hidden window and install the notification icon.
fn setup(
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
    pending: Arc<Mutex<Option<TraySnapshot>>>,
) -> Result<(HWND, TraySnapshot), String> {
    // SAFETY: requesting the current module handle has no preconditions.
    let module = unsafe { GetModuleHandleW(null()) };
    if module.is_null() {
        return Err(format!(
            "GetModuleHandleW failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // The process id keeps the class unique without embedding machine data.
    let class_name = wide(&format!("LiminaAgentTrayWindow{}", std::process::id()));
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: module,
        lpszClassName: class_name.as_ptr(),
        ..WNDCLASSW::default()
    };
    // SAFETY: `class` is fully initialized and `class_name` outlives the call
    // and the window that uses the class.
    let atom = unsafe { RegisterClassW(&class) };
    if atom == 0 {
        return Err(format!(
            "RegisterClassW failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let taskbar_created_message = register_taskbar_created_message()?;
    let title = wide(TOOLTIP);
    // SAFETY: the class name and title are NUL-terminated and live for the
    // call; the window is a hidden tool window with no parent or menu.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            module,
            null(),
        )
    };
    if window.is_null() {
        return Err(format!(
            "CreateWindowExW failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let (icons, owns_icons) = match create_tray_icons(module) {
        Ok(value) => value,
        Err(error) => {
            // SAFETY: window was created above on this tray thread.
            unsafe {
                DestroyWindow(window);
            }
            return Err(error);
        }
    };
    let initial = model
        .lock()
        .map(|model| tray_snapshot(&model))
        .unwrap_or(TraySnapshot {
            tooltip: TOOLTIP.to_owned(),
            icon_state: TrayIconState::Offline,
            attention: false,
        });
    CONTEXT.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(TrayContext {
            model,
            actions,
            icons,
            owns_icons,
            last: Mutex::new(initial.clone()),
            pending,
            taskbar_created_message,
        }));
    });

    let data = notify_icon_data(window, snapshot_icon(&icons, &initial), &initial.tooltip);
    // SAFETY: `data` is a fully initialized NOTIFYICONDATAW for this window
    // and the shell only reads it during the call.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
    if added == 0 {
        // SAFETY: `window` is a live window created above on this thread.
        unsafe {
            DestroyWindow(window);
        }
        return Err(format!(
            "Shell_NotifyIconW(NIM_ADD) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok((window, initial))
}

fn trace_icon_error(message: &str, error: std::io::Error) {
    tracing::warn!(%error, "{message}");
}

fn load_fallback_tray_icon(module: windows_sys::Win32::Foundation::HMODULE) -> (HICON, bool) {
    // SAFETY: the module handle is live and a small integer resource id is
    // the documented MAKEINTRESOURCE encoding.
    let icon = unsafe {
        LoadImageW(
            module,
            TRAY_ICON_RESOURCE as *const u16,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE,
        )
    };
    if !icon.is_null() {
        return (icon, true);
    }
    // SAFETY: a null instance requests the shared system application icon,
    // which Windows owns and callers must not destroy.
    let icon = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
    (icon, false)
}

fn create_state_icon(rgba: &[u8]) -> Result<HICON, std::io::Error> {
    const SIZE: i32 = icons::ICON_SIZE as i32;
    let bitmap_info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = null_mut();
    // SAFETY: bitmap_info is a valid 32-bit top-down DIB description and
    // bits is a writable out pointer.
    let color = unsafe {
        CreateDIBSection(
            null_mut(),
            &bitmap_info,
            DIB_RGB_COLORS,
            &mut bits,
            null_mut(),
            0,
        )
    };
    if color.is_null() || bits.is_null() {
        let error = std::io::Error::last_os_error();
        if !color.is_null() {
            // SAFETY: color is a live bitmap handle just created by GDI.
            unsafe { DeleteObject(color) };
        }
        return Err(error);
    }
    let mut bgra = Vec::with_capacity(rgba.len());
    for pixel in rgba.as_chunks::<4>().0 {
        bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    // SAFETY: the DIBSection provides a writable buffer of rgba.len() bytes
    // for the top-down 32bpp bitmap created above.
    unsafe {
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len());
    }
    let mask_bits = [0u8; (SIZE as usize) * 4];
    // SAFETY: width/height and bit planes are valid; the mask bits are a
    // zeroed 1bpp buffer with one padded row per scanline.
    let mask = unsafe { CreateBitmap(SIZE, SIZE, 1, 1, mask_bits.as_ptr().cast()) };
    if mask.is_null() {
        let error = std::io::Error::last_os_error();
        // SAFETY: color is a live bitmap handle owned by this function.
        unsafe { DeleteObject(color) };
        return Err(error);
    }
    let icon_info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    // SAFETY: icon_info references live color and mask bitmaps.
    let icon = unsafe { CreateIconIndirect(&icon_info) };
    let error = std::io::Error::last_os_error();
    // SAFETY: these bitmaps were created above and are no longer needed
    // after CreateIconIndirect copies the icon image.
    unsafe {
        DeleteObject(color);
        DeleteObject(mask);
    }
    if icon.is_null() { Err(error) } else { Ok(icon) }
}

fn create_tray_icons(
    module: windows_sys::Win32::Foundation::HMODULE,
) -> Result<([isize; 6], bool), String> {
    let states = [
        TrayIconState::Sharing,
        TrayIconState::Paused,
        TrayIconState::Offline,
    ];
    let mut icons = [0isize; 6];
    let mut index = 0usize;
    for state in states {
        for attention in [false, true] {
            match create_state_icon(icons::rgba_with_attention(state, attention)) {
                Ok(icon) => icons[index] = icon as isize,
                Err(error) => {
                    trace_icon_error("creating a Windows tray state icon failed", error);
                    for icon in icons {
                        if icon != 0 {
                            // SAFETY: earlier loop iterations created this HICON.
                            unsafe {
                                DestroyIcon(icon as HICON);
                            }
                        }
                    }
                    let (fallback, fallback_owned) = load_fallback_tray_icon(module);
                    if fallback.is_null() {
                        return Err(format!(
                            "LoadIconW failed: {}",
                            std::io::Error::last_os_error()
                        ));
                    }
                    return Ok(([fallback as isize; 6], fallback_owned));
                }
            }
            index += 1;
        }
    }
    Ok((icons, true))
}

fn update_tray_from_model(window: HWND) {
    let Some(context) = current_context() else {
        return;
    };
    let snapshot = match context.pending.lock() {
        Ok(mut pending) => match pending.take() {
            Some(snapshot) => snapshot,
            None => return,
        },
        Err(_) => return,
    };
    let changed = match context.last.lock() {
        Ok(mut last) => {
            if *last == snapshot {
                false
            } else {
                *last = snapshot.clone();
                true
            }
        }
        Err(_) => true,
    };
    if !changed {
        return;
    }
    let data = notify_icon_data(
        window,
        snapshot_icon(&context.icons, &snapshot),
        &snapshot.tooltip,
    );
    // SAFETY: data identifies the live notification icon for this window.
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

fn message_loop() {
    let mut message = MSG::default();
    loop {
        // SAFETY: the message structure is valid for the duration of the call
        // and this thread owns the queue being read.
        let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
        if result <= 0 {
            break;
        }
        // SAFETY: GetMessageW returned a message for this thread.
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// Remove the notification icon; safe to call when it was already removed.
fn remove_icon(window: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: TRAY_ICON_ID,
        ..NOTIFYICONDATAW::default()
    };
    // SAFETY: `data` identifies this window's icon and is only read during
    // the call.
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

/// Window procedure for the hidden tray window.
///
/// # Safety
///
/// Windows calls this with a live `HWND` owned by the tray thread; the pointer
/// arguments are interpreted according to the documented message contract.
unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        TRAY_CALLBACK_MESSAGE => {
            match lparam as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => send_action(Action::Show),
                WM_RBUTTONUP => show_menu(window),
                _ => {}
            }
            0
        }
        UPDATE_MESSAGE => {
            update_tray_from_model(window);
            0
        }
        message
            if is_taskbar_created_message(
                message,
                current_context()
                    .map(|context| context.taskbar_created_message)
                    .unwrap_or(0),
            ) =>
        {
            re_add_icon(window);
            0
        }
        WM_COMMAND => {
            dispatch_current_menu_id(wparam & 0xffff);
            0
        }
        STOP_MESSAGE => {
            remove_icon(window);
            // SAFETY: `window` is the live window that received the internal
            // stop message on this thread; destroying it triggers WM_DESTROY.
            unsafe {
                DestroyWindow(window);
            }
            0
        }
        WM_CLOSE => {
            // An external close for the hidden tray window comes from session
            // shutdown or an installer/Restart Manager, never from the user
            // clicking the UI close button. Exit the whole agent process.
            request_clean_quit(window);
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                request_clean_quit(window);
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: this thread owns the message queue being ended.
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => {
            // SAFETY: defer unhandled messages to the default window
            // procedure with the arguments Windows supplied.
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuCommand {
    Show,
    ToggleCapture,
    ToggleNetwork,
    TakeFocus,
    Pair,
    Discover,
    Reconnect,
    ShowLayout,
    Quit,
}

fn command_for_id(id: usize) -> Option<MenuCommand> {
    match id {
        SHOW_ID => Some(MenuCommand::Show),
        CAPTURE_ID => Some(MenuCommand::ToggleCapture),
        NETWORK_TOGGLE_ID => Some(MenuCommand::ToggleNetwork),
        PAIR_ID => Some(MenuCommand::Pair),
        DISCOVER_ID => Some(MenuCommand::Discover),
        RECONNECT_ID => Some(MenuCommand::Reconnect),
        LAYOUT_ID => Some(MenuCommand::ShowLayout),
        TAKE_FOCUS_ID => Some(MenuCommand::TakeFocus),
        QUIT_ID => Some(MenuCommand::Quit),
        _ => None,
    }
}

fn command_tray_action(command: MenuCommand) -> Option<TrayAction> {
    match command {
        MenuCommand::Show => Some(TrayAction::Show),
        MenuCommand::ToggleCapture => Some(TrayAction::ToggleCapture),
        MenuCommand::ToggleNetwork => None,
        MenuCommand::TakeFocus => Some(TrayAction::TakeFocus),
        MenuCommand::Pair => Some(TrayAction::AddDevice),
        MenuCommand::Discover => Some(TrayAction::Discover),
        MenuCommand::Reconnect => Some(TrayAction::Reconnect),
        MenuCommand::ShowLayout => Some(TrayAction::Layout),
        MenuCommand::Quit => Some(TrayAction::Quit),
    }
}

fn command_enabled(command: MenuCommand, online: bool) -> bool {
    match command_tray_action(command) {
        Some(action) => action.enabled(online),
        None => online,
    }
}

fn capture_label(capture_enabled: bool) -> Key {
    if capture_enabled {
        Key::TrayStopCapture
    } else {
        Key::TrayResumeCapture
    }
}

fn action_for(command: MenuCommand, capture_enabled: bool) -> Action {
    command_tray_action(command)
        .map(|action| action.action(capture_enabled))
        .unwrap_or(Action::Away)
}

fn dispatch_command(command: MenuCommand, capture_enabled: bool, presence_away: bool) {
    let action = if command == MenuCommand::ToggleNetwork {
        if presence_away {
            Action::ResumeNetwork
        } else {
            Action::Away
        }
    } else {
        action_for(command, capture_enabled)
    };
    send_action(action);
}

fn dispatch_menu_selection(
    id: usize,
    online: bool,
    capture_enabled: bool,
    presence_away: bool,
    networks: &[TrayNetwork],
) {
    if id >= NETWORK_SWITCH_BASE_ID {
        if online && let Some(network) = networks.get(id - NETWORK_SWITCH_BASE_ID) {
            send_action(Action::NetworkActivate(network.id.clone()));
        }
        return;
    }
    if let Some(command) = command_for_id(id)
        && command_enabled(command, online)
    {
        dispatch_command(command, capture_enabled, presence_away);
    }
}

fn dispatch_clipboard_menu_id(id: usize) -> bool {
    if !matches!(
        id,
        PENDING_ACCEPT_ID | PENDING_DECLINE_ID | TRANSFER_CANCEL_ID
    ) {
        return false;
    }
    let Some(context) = current_context() else {
        return true;
    };
    let Ok(model) = context.model.lock() else {
        return true;
    };
    match id {
        PENDING_ACCEPT_ID => {
            if let Some(offer) = model.server.status.clipboard_pending_offer.as_ref() {
                send_action(Action::ClipboardAcceptOffer(offer.offer_id));
            }
        }
        PENDING_DECLINE_ID => {
            if let Some(offer) = model.server.status.clipboard_pending_offer.as_ref() {
                send_action(Action::ClipboardDeclineOffer(offer.offer_id));
            }
        }
        TRANSFER_CANCEL_ID => {
            if let Some(transfer) = model
                .server
                .status
                .clipboard_transfer
                .as_ref()
                .filter(|transfer| transfer.error.is_none() && transfer.cancellable)
            {
                send_action(Action::ClipboardCancelTransfer(transfer.transfer_id));
            }
        }
        _ => {}
    }
    true
}

fn dispatch_game_mode_menu_id(id: usize) -> bool {
    if id != GAME_MODE_ID {
        return false;
    }
    let Some(context) = current_context() else {
        return true;
    };
    let Ok(model) = context.model.lock() else {
        return true;
    };
    let active = model.server.status.game_mode_active;
    if service_online(&model) && (active || model.server.status.outbound.is_some()) {
        send_action(Action::SetGameMode(!active));
    }
    true
}

fn dispatch_current_menu_id(id: usize) {
    if dispatch_clipboard_menu_id(id) {
        return;
    }
    if dispatch_game_mode_menu_id(id) {
        return;
    }
    let Some(context) = current_context() else {
        return;
    };
    let snapshot = context
        .model
        .lock()
        .map(|model| {
            (
                service_online(&model),
                model.server.status.capture == "on",
                tray_presence_away(&model),
                tray_inactive_networks(&model),
            )
        })
        .unwrap_or((false, false, false, Vec::new()));
    dispatch_menu_selection(id, snapshot.0, snapshot.1, snapshot.2, &snapshot.3);
}

/// Build and show the context menu at the pointer, then dispatch its command.
fn show_menu(window: HWND) {
    let Some(context) = current_context() else {
        return;
    };
    let (
        summary,
        capture_enabled,
        online,
        presence_away,
        can_toggle_presence,
        networks,
        pending_offer,
        transfer,
        game_mode_active,
        can_toggle_game_mode,
    ) = context
        .model
        .lock()
        .map(|model| {
            (
                tray_status_text(&model),
                model.server.status.capture == "on",
                service_online(&model),
                tray_presence_away(&model),
                tray_can_toggle_presence(&model),
                tray_inactive_networks(&model),
                model.server.status.clipboard_pending_offer.clone(),
                model
                    .server
                    .status
                    .clipboard_transfer
                    .clone()
                    .filter(|transfer| transfer.error.is_none() && !transfer.completed),
                model.server.status.game_mode_active,
                service_online(&model)
                    && (model.server.status.game_mode_active
                        || model.server.status.outbound.is_some()),
            )
        })
        .unwrap_or_else(|_| {
            (
                t(Key::TrayUnavailable).to_owned(),
                false,
                false,
                false,
                false,
                Vec::new(),
                None,
                None,
                false,
                false,
            )
        });
    // SAFETY: creating an empty popup menu has no preconditions.
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }
    append_item_state(menu, 0, &summary, false);
    if pending_offer.is_some() || transfer.is_some() {
        if let Some(offer) = pending_offer.as_ref() {
            let size = crate::model::clipboard_size_label(offer.total_bytes);
            let label = crate::i18n::format(
                Key::TrayClipboardOffer,
                &[
                    ("peer", &offer.peer_name),
                    ("size", &size),
                    ("entries", &offer.entries.to_string()),
                ],
            );
            append_item_state(menu, PENDING_ACCEPT_ID, &label, true);
            append_item_state(menu, PENDING_DECLINE_ID, t(Key::TrayClipboardDecline), true);
        }
        if let Some(transfer) = transfer.as_ref() {
            let label = clipboard_transfer_label(transfer);
            append_item_state(menu, 0, &label, false);
            if transfer.cancellable {
                append_item_state(menu, TRANSFER_CANCEL_ID, t(Key::TrayClipboardCancel), true);
            }
        }
    }
    // SAFETY: `menu` is live and a separator takes no text.
    unsafe {
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
    }
    for (id, action) in [
        (SHOW_ID, TrayAction::Show),
        (CAPTURE_ID, TrayAction::ToggleCapture),
        (TAKE_FOCUS_ID, TrayAction::TakeFocus),
    ] {
        let label = if action == TrayAction::ToggleCapture {
            t(capture_label(capture_enabled))
        } else {
            action.label(capture_enabled)
        };
        append_item_state(menu, id, label, action.enabled(online));
    }
    append_item_state(
        menu,
        GAME_MODE_ID,
        t(if game_mode_active {
            Key::TrayGameModeDisable
        } else {
            Key::TrayGameModeEnable
        }),
        can_toggle_game_mode,
    );
    append_item_state(
        menu,
        NETWORK_TOGGLE_ID,
        t(if presence_away {
            Key::TrayResumeNetwork
        } else {
            Key::TrayPauseNetwork
        }),
        can_toggle_presence,
    );
    append_network_submenu(menu, online, &networks);
    for (id, action) in [
        (PAIR_ID, TrayAction::AddDevice),
        (DISCOVER_ID, TrayAction::Discover),
        (RECONNECT_ID, TrayAction::Reconnect),
        (LAYOUT_ID, TrayAction::Layout),
    ] {
        append_item_state(
            menu,
            id,
            action.label(capture_enabled),
            action.enabled(online),
        );
    }
    // SAFETY: `menu` is live and a separator takes no text.
    unsafe {
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
    }
    append_item_state(menu, QUIT_ID, TrayAction::Quit.label(capture_enabled), true);

    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: `point` is writable for the duration of the call.
    let positioned = unsafe { GetCursorPos(&mut point) };
    if positioned == 0 {
        point.x = 0;
        point.y = 0;
    }
    // SAFETY: `window` is the live owner window receiving the menu messages.
    unsafe {
        SetForegroundWindow(window);
    }
    // SAFETY: `menu` is live, `window` owns the popup, and the requested flags
    // are the documented combination for a tray context menu.
    let selected = unsafe {
        TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            0,
            window,
            null(),
        )
    };
    // SAFETY: posting WM_NULL is the documented way to dismiss the menu
    // cleanly; `menu` is no longer used after this point.
    unsafe {
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }
    if !dispatch_clipboard_menu_id(selected as usize)
        && !dispatch_game_mode_menu_id(selected as usize)
    {
        dispatch_menu_selection(
            selected as usize,
            online,
            capture_enabled,
            presence_away,
            &networks,
        );
    }
}

fn append_network_submenu(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    online: bool,
    networks: &[TrayNetwork],
) {
    // SAFETY: creating an empty popup menu has no preconditions.
    let submenu = unsafe { CreatePopupMenu() };
    if submenu.is_null() {
        return;
    }
    if networks.is_empty() {
        append_item_state(submenu, 0, t(Key::TrayNoOtherNetworks), false);
    } else {
        for (index, network) in networks.iter().enumerate() {
            append_item_state(
                submenu,
                NETWORK_SWITCH_BASE_ID + index,
                &network.name,
                online,
            );
        }
    }
    append_submenu_state(
        menu,
        t(Key::TraySwitchNetwork),
        online && !networks.is_empty(),
        submenu,
    );
}

fn append_submenu_state(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    label: &str,
    enabled: bool,
    submenu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
) {
    let text = wide(label);
    let flags = if enabled {
        MF_POPUP
    } else {
        MF_POPUP | MF_GRAYED | MF_DISABLED
    };
    // SAFETY: menu and submenu are live popup menus and text is NUL-terminated.
    let appended = unsafe { AppendMenuW(menu, flags, submenu as usize, text.as_ptr()) };
    if appended == 0 {
        // SAFETY: the submenu was not attached, so this function owns it.
        unsafe {
            DestroyMenu(submenu);
        }
    }
}

/// Append one localized string item; the menu copies the text immediately.
fn append_item_state(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    id: usize,
    label: &str,
    enabled: bool,
) {
    let text = wide(label);
    let flags = if enabled {
        MF_STRING
    } else {
        MF_STRING | MF_GRAYED | MF_DISABLED
    };
    // SAFETY: `menu` is live, `text` is NUL-terminated for the call, and
    // AppendMenuW copies the string into the menu.
    unsafe {
        AppendMenuW(menu, flags, id, text.as_ptr());
    }
}

/// Encode a Rust string as a NUL-terminated UTF-16 buffer.
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn tray_tooltip(model: &Model) -> String {
    let tooltip = tray_tooltip_text(model);
    if tooltip.trim().is_empty() {
        TOOLTIP.to_owned()
    } else {
        tooltip
    }
}

fn register_taskbar_created_message() -> Result<u32, String> {
    let name = wide(TASKBAR_CREATED_NAME);
    // SAFETY: `name` is a NUL-terminated UTF-16 string for the duration of
    // the call.
    let message = unsafe { RegisterWindowMessageW(name.as_ptr()) };
    if message == 0 {
        Err(format!(
            "RegisterWindowMessageW({TASKBAR_CREATED_NAME}) failed: {}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(message)
    }
}

fn is_taskbar_created_message(message: u32, registered: u32) -> bool {
    registered != 0 && message == registered
}

fn notify_icon_data(window: HWND, icon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: TRAY_CALLBACK_MESSAGE,
        hIcon: icon,
        ..NOTIFYICONDATAW::default()
    };
    copy_tooltip(&mut data.szTip, tooltip);
    data
}

fn re_add_icon(window: HWND) {
    let Some(context) = current_context() else {
        return;
    };
    let snapshot = context
        .last
        .lock()
        .map(|last| last.clone())
        .unwrap_or(TraySnapshot {
            tooltip: TOOLTIP.to_owned(),
            icon_state: TrayIconState::Offline,
            attention: false,
        });
    let data = notify_icon_data(
        window,
        snapshot_icon(&context.icons, &snapshot),
        &snapshot.tooltip,
    );
    // SAFETY: `data` identifies the live tray window and the shell reads it
    // synchronously during the broadcast.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
    if added == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "failed to re-add the Windows tray icon after TaskbarCreated"
        );
    }
}

/// Copy text into the fixed-size notification tooltip, leaving a NUL
/// terminator from the zero-initialized array.
fn copy_tooltip(tip: &mut [u16; 128], tooltip: &str) {
    tip.fill(0);
    let max_units = tip.len().saturating_sub(1);
    let mut written = 0;
    for ch in tooltip.chars() {
        let mut units = [0u16; 2];
        let encoded = ch.encode_utf16(&mut units);
        if written + encoded.len() > max_units {
            break;
        }
        tip[written..written + encoded.len()].copy_from_slice(encoded);
        written += encoded.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ServerState;

    #[test]
    fn snapshot_icon_selects_badged_variant_when_attention_is_set() {
        let icons = [1, 2, 3, 4, 5, 6];
        let snapshot = |icon_state, attention| TraySnapshot {
            tooltip: String::new(),
            icon_state,
            attention,
        };
        assert_eq!(
            snapshot_icon(&icons, &snapshot(TrayIconState::Sharing, false)) as isize,
            1
        );
        assert_eq!(
            snapshot_icon(&icons, &snapshot(TrayIconState::Sharing, true)) as isize,
            2
        );
        assert_eq!(
            snapshot_icon(&icons, &snapshot(TrayIconState::Paused, false)) as isize,
            3
        );
        assert_eq!(
            snapshot_icon(&icons, &snapshot(TrayIconState::Paused, true)) as isize,
            4
        );
        assert_eq!(
            snapshot_icon(&icons, &snapshot(TrayIconState::Offline, false)) as isize,
            5
        );
        assert_eq!(
            snapshot_icon(&icons, &snapshot(TrayIconState::Offline, true)) as isize,
            6
        );
    }

    #[test]
    fn menu_commands_map_to_worker_actions() {
        assert_eq!(command_for_id(SHOW_ID), Some(MenuCommand::Show));
        assert_eq!(command_for_id(CAPTURE_ID), Some(MenuCommand::ToggleCapture));
        assert_eq!(
            command_for_id(NETWORK_TOGGLE_ID),
            Some(MenuCommand::ToggleNetwork)
        );
        assert_eq!(command_for_id(PAIR_ID), Some(MenuCommand::Pair));
        assert_eq!(command_for_id(DISCOVER_ID), Some(MenuCommand::Discover));
        assert_eq!(command_for_id(RECONNECT_ID), Some(MenuCommand::Reconnect));
        assert_eq!(command_for_id(LAYOUT_ID), Some(MenuCommand::ShowLayout));
        assert_eq!(command_for_id(TAKE_FOCUS_ID), Some(MenuCommand::TakeFocus));
        assert_eq!(command_for_id(QUIT_ID), Some(MenuCommand::Quit));
        assert_eq!(command_for_id(0), None);
        assert_eq!(command_for_id(99), None);

        assert!(matches!(action_for(MenuCommand::Show, false), Action::Show));
        assert!(matches!(
            action_for(MenuCommand::ToggleCapture, true),
            Action::Suspend
        ));
        assert!(matches!(
            action_for(MenuCommand::ToggleCapture, false),
            Action::Resume
        ));
        assert!(matches!(action_for(MenuCommand::Pair, false), Action::Pair));
        assert!(matches!(
            action_for(MenuCommand::Discover, false),
            Action::Discover
        ));
        assert!(matches!(
            action_for(MenuCommand::Reconnect, false),
            Action::Reconnect
        ));
        assert!(matches!(
            action_for(MenuCommand::ShowLayout, false),
            Action::ShowLayout
        ));
        assert!(matches!(
            action_for(MenuCommand::TakeFocus, false),
            Action::TakeFocus
        ));
        assert!(matches!(
            action_for(MenuCommand::Quit, false),
            Action::RequestExit
        ));
    }

    #[test]
    fn command_enabled_gates_service_actions_while_offline() {
        for command in [
            MenuCommand::ToggleCapture,
            MenuCommand::ToggleNetwork,
            MenuCommand::TakeFocus,
            MenuCommand::Pair,
            MenuCommand::Reconnect,
        ] {
            assert!(!command_enabled(command, false), "{command:?} offline");
            assert!(command_enabled(command, true), "{command:?} online");
        }
        for command in [
            MenuCommand::Show,
            MenuCommand::Discover,
            MenuCommand::ShowLayout,
            MenuCommand::Quit,
        ] {
            assert!(command_enabled(command, false), "{command:?} offline");
            assert!(command_enabled(command, true), "{command:?} online");
        }
    }

    #[test]
    fn capture_label_follows_worker_status() {
        assert_eq!(capture_label(true), Key::TrayStopCapture);
        assert_eq!(capture_label(false), Key::TrayResumeCapture);
    }

    #[test]
    fn tooltip_uses_localized_status_summary() {
        let model = Model {
            server: ServerState {
                status: limina_ipc::Status {
                    local_peer_id: "01".repeat(16),
                    local_name: Some("Studio".to_owned()),
                    capture: "on".to_owned(),
                    ..Default::default()
                },
            },
            ..Default::default()
        };
        let tooltip = tray_tooltip(&model);
        assert!(tooltip.contains("Studio"));
        assert_eq!(tooltip, tray_status_text(&model));
    }

    #[test]
    fn taskbar_created_matches_only_the_registered_shell_message() {
        assert!(is_taskbar_created_message(0xCAFE, 0xCAFE));
        assert!(!is_taskbar_created_message(0xCAFE, 0));
        assert!(!is_taskbar_created_message(TRAY_CALLBACK_MESSAGE, 0xCAFE));
    }

    #[test]
    fn taskbar_created_message_registers_with_windows() {
        let message = register_taskbar_created_message().expect("register TaskbarCreated");
        assert_ne!(message, 0);
    }

    #[test]
    fn notification_icon_data_carries_callback_icon_and_tooltip() {
        let data = notify_icon_data(null_mut(), 7 as HICON, "Limina · ready");
        assert_eq!(data.cbSize, size_of::<NOTIFYICONDATAW>() as u32);
        assert_eq!(data.uID, TRAY_ICON_ID);
        assert_eq!(data.uFlags, NIF_MESSAGE | NIF_ICON | NIF_TIP);
        assert_eq!(data.uCallbackMessage, TRAY_CALLBACK_MESSAGE);
        assert_eq!(data.hIcon, 7 as HICON);
        let tip: String = data
            .szTip
            .iter()
            .take_while(|unit| **unit != 0)
            .map(|unit| char::from_u32(u32::from(*unit)).unwrap())
            .collect();
        assert_eq!(tip, "Limina · ready");
    }

    #[test]
    fn notification_tooltip_truncation_keeps_valid_utf16() {
        let mut tip = [0u16; 128];
        let long = format!("{}😀tail", "a".repeat(126));
        copy_tooltip(&mut tip, &long);
        assert_eq!(tip[126], 0);
        assert!(String::from_utf16(&tip[..126]).is_ok());
        assert_eq!(
            String::from_utf16(&tip[..126]).expect("valid utf16"),
            "a".repeat(126)
        );
        let mut emoji_tip = [0u16; 128];
        let emojis = "😀".repeat(70);
        copy_tooltip(&mut emoji_tip, &emojis);
        let units = emoji_tip.iter().take_while(|unit| **unit != 0).count();
        assert!(units <= 127);
        assert_eq!(units % 2, 0);
        assert!(String::from_utf16(&emoji_tip[..units]).is_ok());
    }

    #[test]
    fn state_icons_create_valid_hicons_from_embedded_pixels() {
        for state in [
            TrayIconState::Sharing,
            TrayIconState::Paused,
            TrayIconState::Offline,
        ] {
            let icon = create_state_icon(icons::rgba(state)).expect("create HICON");
            assert!(!icon.is_null());
            // SAFETY: this test owns the HICON returned above.
            unsafe {
                DestroyIcon(icon);
            }
        }
    }

    #[test]
    fn menu_selection_dispatches_presence_and_network_actions() {
        let (actions, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let context = Arc::new(TrayContext {
            model: Arc::new(Mutex::new(Model::default())),
            actions,
            icons: [0; 6],
            owns_icons: false,
            last: Mutex::new(TraySnapshot {
                tooltip: TOOLTIP.to_owned(),
                icon_state: TrayIconState::Sharing,
                attention: false,
            }),
            pending: Arc::new(Mutex::new(None)),
            taskbar_created_message: 0,
        });
        CONTEXT.with(|slot| *slot.borrow_mut() = Some(context));
        dispatch_menu_selection(NETWORK_TOGGLE_ID, true, true, false, &[]);
        assert!(matches!(receiver.try_recv(), Ok(Action::Away)));
        let networks = vec![TrayNetwork {
            id: "net-2".to_owned(),
            name: "Studio".to_owned(),
        }];
        dispatch_menu_selection(NETWORK_SWITCH_BASE_ID, true, true, false, &networks);
        match receiver.try_recv() {
            Ok(Action::NetworkActivate(id)) => assert_eq!(id, "net-2"),
            other => panic!("unexpected action: {other:?}"),
        }
        dispatch_menu_selection(NETWORK_TOGGLE_ID, true, true, true, &networks);
        assert!(matches!(receiver.try_recv(), Ok(Action::ResumeNetwork)));
        dispatch_menu_selection(TAKE_FOCUS_ID, true, true, false, &networks);
        assert!(matches!(receiver.try_recv(), Ok(Action::TakeFocus)));
        CONTEXT.with(|slot| {
            let _ = slot.borrow_mut().take();
        });
    }
}
