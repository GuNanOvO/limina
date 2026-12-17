//! Shared status storage and debounced watch-based change feed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LockResult, Mutex, MutexGuard};
use std::time::Duration;

use limina_ipc::Status;
use limina_node::focus::FocusStatus;
use tokio::sync::{Notify, watch};

/// Coalesce bursts of status mutations before notifying subscribers.
pub(crate) const STATUS_DEBOUNCE: Duration = Duration::from_millis(50);

pub(crate) struct StatusFeed {
    inner: Mutex<Status>,
    watch: watch::Sender<Status>,
    dirty: Notify,
    scheduled: Mutex<Status>,
    visual_sequence: AtomicU64,
}

impl StatusFeed {
    pub(crate) fn new(status: Status) -> Self {
        let (watch, _) = watch::channel(status.clone());
        Self {
            inner: Mutex::new(status.clone()),
            watch,
            dirty: Notify::new(),
            scheduled: Mutex::new(status),
            visual_sequence: AtomicU64::new(0),
        }
    }

    /// Allocate a monotonically increasing visual-cue sequence. Expiring a
    /// cue clears only `status.visual_cue`, never this counter.
    pub(crate) fn next_visual_cue_sequence(&self) -> u64 {
        self.visual_sequence.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Same `LockResult<MutexGuard<Status>>` ergonomics as the old shared
    /// `Arc<Mutex<Status>>`, so existing status projections keep working.
    pub(crate) fn lock(&self) -> LockResult<MutexGuard<'_, Status>> {
        self.inner.lock()
    }

    pub(crate) fn snapshot(&self) -> Status {
        self.inner
            .lock()
            .map(|status| status.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Status> {
        self.watch.subscribe()
    }

    /// Request a debounced republish when the shared status actually changed.
    /// Unchanged idle refreshes do not wake the publisher task.
    pub(crate) fn mark_dirty(&self) {
        let current = self.snapshot();
        let Ok(mut scheduled) = self.scheduled.lock() else {
            return;
        };
        if *scheduled == current {
            return;
        }
        *scheduled = current;
        self.dirty.notify_one();
    }

    pub(crate) async fn run(self: Arc<Self>) {
        loop {
            self.dirty.notified().await;
            tokio::time::sleep(STATUS_DEBOUNCE).await;
            let current = self.snapshot();
            let _ = self.watch.send_if_modified(|published| {
                if *published == current {
                    false
                } else {
                    *published = current;
                    true
                }
            });
        }
    }
}

impl FocusStatus for StatusFeed {
    fn update_focus_status(&self, update: impl FnOnce(&mut Status)) {
        if let Ok(mut status) = self.lock() {
            update(&mut status);
        }
    }
}
