use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PostMessageW, PostThreadMessageW, WM_CLOSE, WM_QUIT,
};

use super::display::{CursorPark, SystemCursor};
use super::hook::{
    EVENT_CHANNEL_CAPACITY, Shared, WindowsMonitorEvent, action_side_button_mask, await_resume,
    clear_preheld, clear_raw_absolute_state, request_resume, reset_conflict_state, run_hook_thread,
};
use crate::InputCapture;
use limina_proto::InputEvent as WireEvent;

pub struct Capture {
    events: Option<tokio::sync::mpsc::Receiver<WireEvent>>,
    local_events: Option<tokio::sync::mpsc::Receiver<WindowsMonitorEvent>>,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    paused: bool,
    cursor: CursorPark<SystemCursor>,
}

fn signal_stop(shared: &Shared) {
    shared.paused.store(true, Ordering::Release);
    shared.stop.store(true, Ordering::SeqCst);
    let hwnd = shared.hwnd.load(Ordering::SeqCst) as HWND;
    let thread_id = shared.thread_id.load(Ordering::SeqCst);
    let mut posted = 0;
    if thread_id != 0 {
        // SAFETY: posting WM_QUIT to a live thread is safe.
        posted = unsafe { PostThreadMessageW(thread_id, WM_QUIT, 0, 0) };
    }
    if posted == 0 && !hwnd.is_null() {
        // SAFETY: the captured window handle is valid until the hook thread
        // tears it down; WM_CLOSE posts a quit message.
        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
    }
}

fn abort_start(shared: &Shared, thread: std::thread::JoinHandle<()>) -> io::Error {
    signal_stop(shared);
    // Reclaim the thread handle even when the hook installation is racing a
    // timeout. The thread checks `stop` after installation and posts quit.
    let _ = thread.join();
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Windows input hook thread did not start",
    )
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
                paused: true,
                cursor: CursorPark::new(SystemCursor),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => Err(abort_start(&shared, thread)),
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

    /// Arm or disarm post-edge relative displacement reporting and return the
    /// left/right/middle buttons currently held. The daemon drains already
    /// queued local events before arming, so the first sample is fresh.
    pub fn push_available(&self) -> bool {
        self.shared.raw_relative_seen.load(Ordering::Acquire)
    }

    pub fn set_push_tracking(&self, enabled: bool) -> u8 {
        self.shared.push_track.store(enabled, Ordering::Release);
        self.shared.buttons.load(Ordering::Acquire)
    }

    /// Arm or disarm raw relative displacement for shake detection.
    pub fn set_shake_tracking(&self, enabled: bool) {
        self.shared.shake_track.store(enabled, Ordering::Release);
    }

    /// Swallow configured mouse side buttons while input stays local.
    pub fn set_action_side_buttons(&self, mouse_back: bool, mouse_forward: bool) {
        self.shared.action_side_buttons.store(
            action_side_button_mask(mouse_back, mouse_forward),
            Ordering::Release,
        );
    }

    /// Enable or disable strict isolation of third-party injected input while
    /// capture is active. Disabled by default so remappers keep working.
    pub fn set_ignore_third_party_injected(&self, enabled: bool) {
        self.shared
            .ignore_third_party_injected
            .store(enabled, Ordering::Release);
    }

    /// Left/right/middle buttons currently held by physical mouse events.
    pub fn buttons(&self) -> u8 {
        self.shared.buttons.load(Ordering::Acquire)
    }

    /// True once the low-level hook thread detected a silently removed hook.
    pub fn hook_lost(&self) -> bool {
        self.shared.hook_lost.load(Ordering::Acquire)
    }

    /// True when the hook thread has exited on its own (for example after
    /// detecting a lost hook). The helper treats this as capture loss.
    pub fn hook_thread_exited(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub async fn pause(&mut self) -> io::Result<()> {
        self.shared.paused.store(true, Ordering::Release);
        self.paused = true;
        clear_preheld(&self.shared);
        clear_raw_absolute_state(&self.shared);
        self.cursor.restore();
        Ok(())
    }

    pub async fn resume(&mut self) -> io::Result<()> {
        let conflict_active = self.shared.conflict_active.load(Ordering::Acquire);
        if !self.paused && !conflict_active {
            return Ok(());
        }
        // Resuming clears any tripped loop guard so capture starts clean.
        reset_conflict_state(&self.shared);
        if !self.paused {
            // Conflict acted as forced local ownership without a pause
            // handshake, so drop local tracking gathered during it.
            clear_preheld(&self.shared);
            clear_raw_absolute_state(&self.shared);
            return Ok(());
        }
        // Park while hooks are still paused so synthetic parking motion cannot
        // be treated as capture. The hook thread snapshots held keys and
        // clears paused atomically in one message, closing the resume race.
        let _ = self.cursor.begin();
        let generation = match request_resume(&self.shared) {
            Ok(generation) => generation,
            Err(err) => {
                self.cursor.restore();
                return Err(err);
            }
        };
        if let Err(err) = await_resume(&self.shared, generation).await {
            self.cursor.restore();
            return Err(err);
        }
        self.paused = false;
        Ok(())
    }

    /// Restore the cursor without changing capture state. Used by release_all
    /// and error/teardown paths that must not leave the pointer hidden or
    /// parked on an edge.
    pub fn restore_cursor(&mut self) -> bool {
        self.cursor.restore()
    }

    /// Saved restore target for the most recent cursor restore. The helper
    /// derives the restored edge from this point instead of racing an
    /// asynchronous `GetCursorPos` against the pending cursor move.
    pub fn cursor_restore_position(&self) -> Option<(i32, i32)> {
        self.cursor.restore_target()
    }

    pub fn cursor_managed(&self) -> bool {
        self.cursor.is_active()
    }

    pub fn cursor_restore_pending(&self) -> bool {
        self.cursor.restore_pending()
    }

    pub fn stop(&mut self) {
        self.shared.paused.store(true, Ordering::Release);
        self.paused = true;
        clear_preheld(&self.shared);
        clear_raw_absolute_state(&self.shared);
        self.cursor.restore();
        let Some(thread) = self.thread.take() else {
            return;
        };
        signal_stop(&self.shared);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn capture_starts_paused_until_resumed() {
        let shared = Shared::new();
        assert!(shared.paused.load(Ordering::Acquire));
    }

    #[test]
    fn start_timeout_reclaims_and_joins_thread_handle() {
        let shared = Arc::new(Shared::new());
        let observed = Arc::clone(&shared);
        let finished = Arc::new(AtomicBool::new(false));
        let finished_thread = Arc::clone(&finished);
        let thread = std::thread::spawn(move || {
            while !observed.stop.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            finished_thread.store(true, Ordering::Release);
        });
        let error = abort_start(&shared, thread);
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(finished.load(Ordering::Acquire));
        assert!(shared.stop.load(Ordering::Acquire));
    }

    #[test]
    fn stop_joins_thread_and_clears_handle() {
        let shared = Arc::new(Shared::new());
        let observed = Arc::clone(&shared);
        let thread = std::thread::spawn(move || {
            while !observed.stop.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
        });
        let mut capture = Capture {
            events: None,
            local_events: None,
            shared,
            thread: Some(thread),
            paused: false,
            cursor: CursorPark::new(SystemCursor),
        };
        capture.stop();
        assert!(capture.thread.is_none());
        assert!(capture.paused);
        capture.stop();
    }
}
