//! Windows notification-area icon and close-to-tray lifecycle.
//!
//! A dedicated thread owns a hidden window and its Win32 message loop, so the
//! tray never blocks the eframe UI thread. Menu actions travel through the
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
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, HICON, IDI_APPLICATION, IMAGE_ICON,
    LR_DEFAULTSIZE, LoadIconW, LoadImageW, MF_DISABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CANCELMODE,
    WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL,
    WM_QUERYENDSESSION, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW,
};

use crate::i18n::{Key, t};
use crate::model::{Action, Model, TrayAction, service_online, tray_status_text};

/// Callback message sent by the shell to the hidden window.
const TRAY_CALLBACK_MESSAGE: u32 = WM_APP + 1;
/// Internal request to stop and destroy the hidden tray window.
const STOP_MESSAGE: u32 = WM_APP + 2;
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

/// Platform-neutral handle used by the model worker to refresh the menu.
pub(crate) struct TrayHandle {
    window: isize,
    model: Arc<Mutex<Model>>,
    // Mutex keeps the handle Sync: the worker holds `&TrayHandle` across the
    // `update` await, while only Drop touches the receiver.
    done: Mutex<mpsc::Receiver<()>>,
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    /// Refresh the notification-area tooltip without blocking the tray thread.
    pub(crate) async fn update(&self) {
        let tooltip = self
            .model
            .lock()
            .map(|model| tray_tooltip(&model))
            .unwrap_or_else(|_| TOOLTIP.to_owned());
        update_tooltip(self.window as HWND, &tooltip);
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
    let thread = match thread::Builder::new()
        .name("limina-tray".to_owned())
        .spawn(move || run(model, actions, ready_tx, done_tx))
    {
        Ok(thread) => thread,
        Err(err) => {
            tracing::warn!(%err, "failed to start the Windows tray thread");
            return None;
        }
    };
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(window)) => Some(TrayHandle {
            window,
            model: handle_model,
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
    ready: Sender<Result<isize, String>>,
    done: Sender<()>,
) {
    let result = setup(model, actions);
    match result {
        Ok(window) => {
            if ready.send(Ok(window as isize)).is_err() {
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
    icon: isize,
    taskbar_created_message: u32,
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
    if !send_action_checked(Action::Quit) {
        remove_icon(window);
        // SAFETY: `window` is the live tray window that received the close
        // or session-end message on this thread.
        unsafe {
            DestroyWindow(window);
        }
    }
}

fn tray_state() -> (bool, bool) {
    current_context()
        .and_then(|context| {
            context
                .model
                .lock()
                .ok()
                .map(|model| (model.status.capture == "on", service_online(&model)))
        })
        .unwrap_or((false, false))
}

/// Create the hidden window and install the notification icon.
fn setup(model: Arc<Mutex<Model>>, actions: UnboundedSender<Action>) -> Result<HWND, String> {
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
    // Load the icon embedded by build.rs as resource id 1 (MAKEINTRESOURCE).
    // A stripped or resource-less build falls back to the shared system icon
    // so the tray still works instead of failing.
    // SAFETY: the module handle is live and a small integer resource id is
    // the documented MAKEINTRESOURCE encoding. LoadImage handles the ICO's
    // PNG-compressed 256px entry and chooses the default tray size.
    let mut icon = unsafe {
        LoadImageW(
            module,
            TRAY_ICON_RESOURCE as *const u16,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE,
        )
    };
    if icon.is_null() {
        // SAFETY: a null instance requests the shared system application icon.
        icon = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
    }
    if icon.is_null() {
        return Err(format!(
            "LoadIconW failed: {}",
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
    let tooltip = model
        .lock()
        .map(|model| tray_tooltip(&model))
        .unwrap_or_else(|_| TOOLTIP.to_owned());
    CONTEXT.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(TrayContext {
            model,
            actions,
            icon: icon as isize,
            taskbar_created_message,
        }));
    });

    let data = notify_icon_data(window, icon, &tooltip);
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
    Ok(window)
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
            if let Some(command) = command_for_id(wparam & 0xffff) {
                let (capture_enabled, online) = tray_state();
                if command_enabled(command, online) {
                    dispatch_command(command, capture_enabled);
                }
            }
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
        PAIR_ID => Some(MenuCommand::Pair),
        DISCOVER_ID => Some(MenuCommand::Discover),
        RECONNECT_ID => Some(MenuCommand::Reconnect),
        LAYOUT_ID => Some(MenuCommand::ShowLayout),
        QUIT_ID => Some(MenuCommand::Quit),
        _ => None,
    }
}

fn command_tray_action(command: MenuCommand) -> TrayAction {
    match command {
        MenuCommand::Show => TrayAction::Show,
        MenuCommand::ToggleCapture => TrayAction::ToggleCapture,
        MenuCommand::Pair => TrayAction::AddDevice,
        MenuCommand::Discover => TrayAction::Discover,
        MenuCommand::Reconnect => TrayAction::Reconnect,
        MenuCommand::ShowLayout => TrayAction::Layout,
        MenuCommand::Quit => TrayAction::Quit,
    }
}

fn command_enabled(command: MenuCommand, online: bool) -> bool {
    command_tray_action(command).enabled(online)
}

fn capture_label(capture_enabled: bool) -> Key {
    if capture_enabled {
        Key::TrayStopCapture
    } else {
        Key::TrayResumeCapture
    }
}

fn action_for(command: MenuCommand, capture_enabled: bool) -> Action {
    command_tray_action(command).action(capture_enabled)
}

fn dispatch_command(command: MenuCommand, capture_enabled: bool) {
    send_action(action_for(command, capture_enabled));
}

/// Build and show the context menu at the pointer, then dispatch its command.
fn show_menu(window: HWND) {
    let Some(context) = current_context() else {
        return;
    };
    let (summary, capture_enabled, online, control_backend) = context
        .model
        .lock()
        .map(|model| {
            (
                tray_status_text(&model),
                model.status.capture == "on",
                service_online(&model),
                model.control_backend,
            )
        })
        .unwrap_or_else(|_| (t(Key::TrayUnavailable).to_owned(), false, false, None));
    // SAFETY: creating an empty popup menu has no preconditions.
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }
    append_item_state(menu, 0, &summary, false);
    // SAFETY: `menu` is live and a separator takes no text.
    unsafe {
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
    }
    for (id, action) in [
        (SHOW_ID, TrayAction::Show),
        (CAPTURE_ID, TrayAction::ToggleCapture),
        (PAIR_ID, TrayAction::AddDevice),
        (DISCOVER_ID, TrayAction::Discover),
        (RECONNECT_ID, TrayAction::Reconnect),
        (LAYOUT_ID, TrayAction::Layout),
    ] {
        let label = if action == TrayAction::ToggleCapture {
            t(capture_label(capture_enabled))
        } else {
            action.label_for(capture_enabled, control_backend)
        };
        append_item_state(menu, id, label, action.enabled(online));
    }
    // SAFETY: `menu` is live and a separator takes no text.
    unsafe {
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
    }
    append_item_state(
        menu,
        QUIT_ID,
        TrayAction::Quit.label_for(capture_enabled, control_backend),
        true,
    );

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
    if let Some(command) = command_for_id(selected as usize) {
        if command_enabled(command, online) {
            dispatch_command(command, capture_enabled);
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
    let tooltip = tray_status_text(model);
    if tooltip.trim().is_empty() {
        TOOLTIP.to_owned()
    } else {
        tooltip
    }
}

fn update_tooltip(window: HWND, tooltip: &str) {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: TRAY_ICON_ID,
        uFlags: NIF_TIP,
        ..NOTIFYICONDATAW::default()
    };
    copy_tooltip(&mut data.szTip, tooltip);
    // SAFETY: `data` identifies the live tray icon and the shell reads it
    // synchronously during the call.
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &data);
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
    let tooltip = context
        .model
        .lock()
        .map(|model| tray_tooltip(&model))
        .unwrap_or_else(|_| TOOLTIP.to_owned());
    let data = notify_icon_data(window, context.icon as HICON, &tooltip);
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
    for (slot, unit) in tip.iter_mut().take(127).zip(tooltip.encode_utf16()) {
        *slot = unit;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_commands_map_to_worker_actions() {
        assert_eq!(command_for_id(SHOW_ID), Some(MenuCommand::Show));
        assert_eq!(command_for_id(CAPTURE_ID), Some(MenuCommand::ToggleCapture));
        assert_eq!(command_for_id(PAIR_ID), Some(MenuCommand::Pair));
        assert_eq!(command_for_id(DISCOVER_ID), Some(MenuCommand::Discover));
        assert_eq!(command_for_id(RECONNECT_ID), Some(MenuCommand::Reconnect));
        assert_eq!(command_for_id(LAYOUT_ID), Some(MenuCommand::ShowLayout));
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
            action_for(MenuCommand::Quit, false),
            Action::RequestQuit
        ));
    }

    #[test]
    fn command_enabled_gates_service_actions_while_offline() {
        for command in [
            MenuCommand::ToggleCapture,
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
            status: limina_ipc::Status {
                role: "local".to_owned(),
                local_name: Some("Studio".to_owned()),
                capture: "on".to_owned(),
                ..Default::default()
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
}
