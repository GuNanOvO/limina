//! Cancellable Windows clipboard progress balloon on a dedicated hidden window thread.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::cell::RefCell;
use std::mem::size_of;
use std::ptr;
use std::sync::LazyLock;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_INFO, NIF_MESSAGE, NIIF_INFO, NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_DELETE,
    NIN_BALLOONHIDE, NIN_BALLOONTIMEOUT, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer, MSG,
    PostQuitMessage, RegisterClassW, SetTimer, TranslateMessage, WM_APP, WM_DESTROY, WM_TIMER,
    WNDCLASSW,
};

const NOTICE_CALLBACK_MESSAGE: u32 = WM_APP + 1;
const NOTICE_ICON_ID: u32 = 1;
const NOTICE_TIMER_ID: usize = 1;
const NOTICE_TIMER_MS: u32 = 25;
const NOTICE_CLASS_NAME: &str = "LiminaClipboardProgressNotice";

struct NoticeState {
    stop: Receiver<()>,
    on_click: Option<Box<dyn FnOnce() + Send>>,
    on_timeout: Option<Box<dyn FnOnce() + Send>>,
    deadline: Option<Instant>,
}

thread_local! {
    static NOTICE_STATE: RefCell<Option<NoticeState>> = const { RefCell::new(None) };
}

pub(super) struct ProgressNotice {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for ProgressNotice {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn spawn(
    title: &str,
    body: &str,
    on_click: impl FnOnce() + Send + 'static,
) -> ProgressNotice {
    spawn_with(title, body, on_click, None, None)
}

pub(super) fn spawn_offer(
    title: &str,
    body: &str,
    on_click: impl FnOnce() + Send + 'static,
    on_timeout: impl FnOnce() + Send + 'static,
) -> ProgressNotice {
    spawn_with(title, body, on_click, Some(Box::new(on_timeout)), None)
}

pub(super) fn spawn_ready(title: &str, body: &str) {
    let _ = thread::Builder::new()
        .name("limina-clipboard-ready".to_owned())
        .spawn({
            let title = title.to_owned();
            let body = body.to_owned();
            move || {
                let (_stop_tx, stop_rx) = mpsc::channel();
                run_notice(
                    stop_rx,
                    &title,
                    &body,
                    Some(Box::new(|| {})),
                    None,
                    Some(Instant::now() + Duration::from_secs(6)),
                );
            }
        });
}

fn spawn_with(
    title: &str,
    body: &str,
    on_click: impl FnOnce() + Send + 'static,
    on_timeout: Option<Box<dyn FnOnce() + Send>>,
    deadline: Option<Instant>,
) -> ProgressNotice {
    let (stop_tx, stop_rx) = mpsc::channel();
    let title = title.to_owned();
    let body = body.to_owned();
    let thread = thread::Builder::new()
        .name("limina-clipboard-notice".to_owned())
        .spawn(move || {
            run_notice(
                stop_rx,
                &title,
                &body,
                Some(Box::new(on_click)),
                on_timeout,
                deadline,
            )
        })
        .ok();
    if thread.is_some() {
        ProgressNotice {
            stop: Some(stop_tx),
            thread,
        }
    } else {
        ProgressNotice {
            stop: None,
            thread: None,
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

static NOTICE_CLASS: LazyLock<Result<Vec<u16>, String>> = LazyLock::new(|| {
    let class_name = wide(NOTICE_CLASS_NAME);
    // SAFETY: requesting the current module handle has no preconditions.
    let module = unsafe { GetModuleHandleW(ptr::null()) };
    if module.is_null() {
        return Err("GetModuleHandleW failed".to_owned());
    }
    let class = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(notice_window_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: module,
        hIcon: ptr::null_mut(),
        hCursor: ptr::null_mut(),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    // SAFETY: class is fully initialized and class_name is stored in the same
    // static value for the lifetime of the process.
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err("RegisterClassW failed".to_owned());
    }
    Ok(class_name)
});

fn notice_class_name() -> Result<&'static [u16], String> {
    match &*NOTICE_CLASS {
        Ok(name) => Ok(name.as_slice()),
        Err(err) => Err(err.clone()),
    }
}

fn copy_text(target: &mut [u16], text: &str) {
    target.fill(0);
    let max_units = target.len().saturating_sub(1);
    let mut written = 0usize;
    for ch in text.chars() {
        let mut units = [0u16; 2];
        let encoded = ch.encode_utf16(&mut units);
        if written.saturating_add(encoded.len()) > max_units {
            break;
        }
        if let Some(slot) = target.get_mut(written..written + encoded.len()) {
            slot.copy_from_slice(encoded);
        }
        written = written.saturating_add(encoded.len());
    }
}

fn notice_icon_data(hwnd: HWND, title: &str, body: &str) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: NOTICE_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_INFO,
        uCallbackMessage: NOTICE_CALLBACK_MESSAGE,
        dwInfoFlags: NIIF_INFO | NIIF_RESPECT_QUIET_TIME,
        ..NOTIFYICONDATAW::default()
    };
    copy_text(&mut data.szInfoTitle, title);
    copy_text(&mut data.szInfo, body);
    data
}

unsafe extern "system" fn notice_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        NOTICE_CALLBACK_MESSAGE => {
            let clicked = isize::try_from(NIN_BALLOONUSERCLICK).ok() == Some(lparam);
            let timed_out = isize::try_from(NIN_BALLOONTIMEOUT).ok() == Some(lparam)
                || isize::try_from(NIN_BALLOONHIDE).ok() == Some(lparam);
            if clicked || timed_out {
                let callback = NOTICE_STATE.with(|cell| {
                    cell.borrow_mut().as_mut().and_then(|state| {
                        if clicked {
                            state.on_click.take()
                        } else {
                            state.on_timeout.take()
                        }
                    })
                });
                if let Some(callback) = callback {
                    callback();
                }
                // SAFETY: PostQuitMessage posts to the current notice thread queue.
                unsafe { PostQuitMessage(0) };
            }
            0
        }
        WM_TIMER => {
            let action = NOTICE_STATE.with(|cell| {
                cell.borrow_mut().as_mut().and_then(|state| {
                    if state.stop.try_recv().is_ok() {
                        return Some(None);
                    }
                    if state
                        .deadline
                        .is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        return Some(state.on_timeout.take());
                    }
                    None
                })
            });
            if let Some(callback) = action {
                if let Some(callback) = callback {
                    callback();
                }
                // SAFETY: PostQuitMessage posts to the current notice thread queue.
                unsafe { PostQuitMessage(0) };
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: PostQuitMessage posts to the current notice thread queue.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: DefWindowProcW handles all remaining messages for this window.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn run_notice(
    stop: Receiver<()>,
    title: &str,
    body: &str,
    on_click: Option<Box<dyn FnOnce() + Send>>,
    on_timeout: Option<Box<dyn FnOnce() + Send>>,
    deadline: Option<Instant>,
) {
    let Ok(class_name) = notice_class_name() else {
        return;
    };
    // SAFETY: requesting the current module handle has no preconditions.
    let module = unsafe { GetModuleHandleW(ptr::null()) };
    if module.is_null() {
        return;
    }
    let window_title = wide("Limina clipboard notification");
    // SAFETY: the class and window names are NUL-terminated and outlive the call;
    // the window is a hidden top-level window with no parent or menu.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            module,
            ptr::null(),
        )
    };
    if hwnd.is_null() {
        return;
    }
    NOTICE_STATE.with(|cell| {
        *cell.borrow_mut() = Some(NoticeState {
            stop,
            on_click,
            on_timeout,
            deadline,
        });
    });
    // SAFETY: hwnd is a live window owned by this thread and the timer id is unique.
    if unsafe { SetTimer(hwnd, NOTICE_TIMER_ID, NOTICE_TIMER_MS, None) } == 0 {
        NOTICE_STATE.with(|cell| {
            *cell.borrow_mut() = None;
        });
        // SAFETY: hwnd was created above on this thread.
        let _ = unsafe { DestroyWindow(hwnd) };
        return;
    }
    let data = notice_icon_data(hwnd, title, body);
    // SAFETY: data describes a live icon for hwnd and is read during the call.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
    if added == 0 {
        // SAFETY: hwnd was created above on this thread; window destruction clears its timer.
        let _ = unsafe { KillTimer(hwnd, NOTICE_TIMER_ID) };
        NOTICE_STATE.with(|cell| {
            *cell.borrow_mut() = None;
        });
        // SAFETY: hwnd was created above on this thread.
        let _ = unsafe { DestroyWindow(hwnd) };
        return;
    }
    // SAFETY: MSG is plain data and zero-initialization is valid.
    let mut message: MSG = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: the message buffer is valid for the call and this thread owns the queue.
        let result = unsafe { GetMessageW(&mut message, ptr::null_mut(), 0, 0) };
        if result <= 0 {
            break;
        }
        // SAFETY: GetMessageW returned a message for this thread.
        let _ = unsafe { TranslateMessage(&message) };
        // SAFETY: GetMessageW returned a message for this thread.
        let _ = unsafe { DispatchMessageW(&message) };
    }
    let remove = NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: NOTICE_ICON_ID,
        ..NOTIFYICONDATAW::default()
    };
    // SAFETY: remove identifies the live icon added above for hwnd.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &remove) };
    // SAFETY: hwnd was created above on this thread.
    let _ = unsafe { KillTimer(hwnd, NOTICE_TIMER_ID) };
    // SAFETY: hwnd was created above on this thread.
    let _ = unsafe { DestroyWindow(hwnd) };
    NOTICE_STATE.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_data_sets_balloon_fields_and_truncates_text() {
        let data = notice_icon_data(ptr::null_mut(), "Receiving files", &"x".repeat(1024));
        assert_eq!(data.uFlags, NIF_MESSAGE | NIF_INFO);
        assert_eq!(data.uCallbackMessage, NOTICE_CALLBACK_MESSAGE);
        assert_ne!(data.dwInfoFlags & NIIF_INFO, 0);
        assert_eq!(data.szInfoTitle.first(), Some(&(b'R' as u16)));
        assert_eq!(data.szInfoTitle.last(), Some(&0));
        assert_eq!(data.szInfo.last(), Some(&0));
    }
}
