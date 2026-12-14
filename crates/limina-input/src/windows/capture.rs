use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PostMessageW, PostThreadMessageW, WM_CLOSE, WM_QUIT,
};

use super::hook::{EVENT_CHANNEL_CAPACITY, Shared, WindowsMonitorEvent, run_hook_thread};
use crate::InputCapture;
use limina_proto::InputEvent as WireEvent;

pub struct Capture {
    events: Option<tokio::sync::mpsc::Receiver<WireEvent>>,
    local_events: Option<tokio::sync::mpsc::Receiver<WindowsMonitorEvent>>,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    paused: bool,
}

impl Capture {
    pub fn start() -> io::Result<Self> {
        let (sender, events) = tokio::sync::mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let (local_sender, local_events) = tokio::sync::mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let shared = Arc::new(Shared::new());
        let (ready_sender, ready) = std::sync::mpsc::sync_channel(1);
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("limina-win-input".to_owned())
            .spawn(move || run_hook_thread(thread_shared, sender, local_sender, ready_sender))?;
        match ready.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                events: Some(events),
                local_events: Some(local_events),
                shared,
                thread: Some(thread),
                paused: false,
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                shared.stop.store(true, Ordering::Release);
                let thread_id = shared.thread_id.load(Ordering::Acquire);
                if thread_id != 0 {
                    // SAFETY: posting WM_QUIT to a live thread is safe.
                    unsafe {
                        PostThreadMessageW(thread_id, WM_QUIT, 0, 0);
                    }
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Windows input hook thread did not start",
                ))
            }
        }
    }

    pub async fn next_event(&mut self) -> Option<WireEvent> {
        match self.events.as_mut() {
            Some(events) => events.recv().await,
            None => None,
        }
    }

    pub fn take_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<WireEvent>> {
        self.events.take()
    }

    pub fn take_local_activity(
        &mut self,
    ) -> Option<tokio::sync::mpsc::Receiver<WindowsMonitorEvent>> {
        self.local_events.take()
    }

    /// Consume a WM_DISPLAYCHANGE notification. The helper re-enumerates
    /// monitors and republishes outputs when this returns true.
    pub fn take_display_change(&self) -> bool {
        self.shared.display_changed.swap(false, Ordering::AcqRel)
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub async fn pause(&mut self) -> io::Result<()> {
        self.paused = true;
        self.shared.paused.store(true, Ordering::Release);
        Ok(())
    }

    pub async fn resume(&mut self) -> io::Result<()> {
        self.paused = false;
        self.shared.paused.store(false, Ordering::Release);
        Ok(())
    }

    pub fn stop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.shared.paused.store(true, Ordering::Release);
        self.shared.stop.store(true, Ordering::Release);
        let thread_id = self.shared.thread_id.load(Ordering::Acquire);
        if thread_id != 0 {
            // SAFETY: posting WM_QUIT to the hook thread is safe.
            let posted = unsafe { PostThreadMessageW(thread_id, WM_QUIT, 0, 0) };
            if posted == 0 {
                let hwnd = self.shared.hwnd.load(Ordering::Acquire) as HWND;
                if !hwnd.is_null() {
                    // SAFETY: the captured window handle is valid until the
                    // hook thread tears it down.
                    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                }
            }
        }
        let _ = thread.join();
        self.events.take();
    }

    pub async fn stop_and_drain(&mut self) {
        self.stop();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

impl InputCapture for Capture {
    async fn next_event(&mut self) -> Option<WireEvent> {
        Capture::next_event(self).await
    }

    fn take_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<WireEvent>> {
        Capture::take_events(self)
    }

    fn is_paused(&self) -> bool {
        Capture::is_paused(self)
    }

    async fn pause(&mut self) -> io::Result<()> {
        Capture::pause(self).await
    }

    async fn resume(&mut self) -> io::Result<()> {
        Capture::resume(self).await
    }

    fn stop(&mut self) {
        Capture::stop(self);
    }

    async fn stop_and_drain(&mut self) {
        Capture::stop_and_drain(self).await;
    }
}
