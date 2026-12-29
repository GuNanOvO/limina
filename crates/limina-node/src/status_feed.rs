//! Shared status storage and debounced watch-based change feed.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LockResult, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use limina_ipc::Status;
use limina_node::focus::FocusStatus;
use tokio::sync::{Notify, watch};

/// Coalesce bursts of status mutations before notifying subscribers.
pub(crate) const STATUS_DEBOUNCE: Duration = Duration::from_millis(50);

pub(crate) struct StatusFeed {
    inner: Mutex<Status>,
    watch: watch::Sender<Status>,
    dirty: AtomicBool,
    wake: Notify,
    visual_sequence: AtomicU64,
    #[cfg(test)]
    snapshots: AtomicU64,
}

/// Guard returned by [`StatusFeed::lock`]. Read-only access through `Deref`
/// leaves the feed clean; the first `DerefMut` schedules a debounced publish
/// when the guard drops.
pub(crate) struct StatusGuard<'a> {
    guard: MutexGuard<'a, Status>,
    feed: &'a StatusFeed,
    dirty: bool,
}

impl Deref for StatusGuard<'_> {
    type Target = Status;

    fn deref(&self) -> &Status {
        &self.guard
    }
}

impl DerefMut for StatusGuard<'_> {
    fn deref_mut(&mut self) -> &mut Status {
        self.dirty = true;
        &mut self.guard
    }
}

impl Drop for StatusGuard<'_> {
    fn drop(&mut self) {
        if self.dirty {
            self.feed.mark_dirty();
        }
    }
}

impl StatusFeed {
    pub(crate) fn new(status: Status) -> Self {
        let (watch, _) = watch::channel(status.clone());
        Self {
            inner: Mutex::new(status),
            watch,
            dirty: AtomicBool::new(false),
            wake: Notify::new(),
            visual_sequence: AtomicU64::new(0),
            #[cfg(test)]
            snapshots: AtomicU64::new(0),
        }
    }

    /// Allocate a monotonically increasing visual-cue sequence. Expiring a
    /// cue clears only `status.visual_cue`, never this counter.
    pub(crate) fn next_visual_cue_sequence(&self) -> u64 {
        self.visual_sequence.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Same `LockResult` ergonomics as the old shared `Arc<Mutex<Status>>`,
    /// while automatically marking the status dirty when it is mutated.
    pub(crate) fn lock(&self) -> LockResult<StatusGuard<'_>> {
        match self.inner.lock() {
            Ok(guard) => Ok(StatusGuard {
                guard,
                feed: self,
                dirty: false,
            }),
            Err(poisoned) => Err(PoisonError::new(StatusGuard {
                guard: poisoned.into_inner(),
                feed: self,
                dirty: false,
            })),
        }
    }

    pub(crate) fn snapshot(&self) -> Status {
        #[cfg(test)]
        self.snapshots.fetch_add(1, Ordering::Relaxed);
        self.inner
            .lock()
            .map(|status| status.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Status> {
        self.watch.subscribe()
    }

    /// Compare snapshots while ignoring lease/notice countdown fields, which
    /// change on every refresh and must not by themselves trigger a JSON push.
    fn changed_for_publish(published: &Status, current: &Status) -> bool {
        if published == current {
            return false;
        }
        let mut published = published.clone();
        let mut current = current.clone();
        for status in [&mut published, &mut current] {
            if let Some(lease) = status.outbound.as_mut() {
                lease.remaining_ms = 0;
            }
            for lease in &mut status.inbounds {
                lease.remaining_ms = 0;
            }
            if let Some(notice) = status.edge_suppress_notice.as_mut() {
                notice.remaining_ms = 0;
            }
            if let Some(metrics) = status.helper_metrics.as_mut() {
                metrics.collected_at_ms = 0;
            }
        }
        published != current
    }

    /// Request a debounced republish. This is O(1) and never inspects or
    /// clones the status; unchanged publishes are suppressed by `run`.
    pub(crate) fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn snapshot_count(&self) -> u64 {
        self.snapshots.load(Ordering::Acquire)
    }

    pub(crate) async fn run(self: Arc<Self>) {
        loop {
            while !self.dirty.swap(false, Ordering::AcqRel) {
                self.wake.notified().await;
            }
            tokio::time::sleep(STATUS_DEBOUNCE).await;
            // Clear after the debounce window and before snapshotting: a
            // mutation after this point sets the flag again and is published
            // on the next cycle, so debounced changes cannot be lost.
            self.dirty.store(false, Ordering::Release);
            let current = self.snapshot();
            let _ = self.watch.send_if_modified(|published| {
                if Self::changed_for_publish(published, &current) {
                    *published = current;
                    true
                } else {
                    false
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn mark_dirty_is_o1_and_never_snapshots() {
        let feed = StatusFeed::new(Status::default());
        assert_eq!(feed.snapshot_count(), 0);
        for _ in 0..1000 {
            feed.mark_dirty();
        }
        assert_eq!(feed.snapshot_count(), 0);
    }

    #[test]
    fn read_only_lock_does_not_mark_dirty() {
        let feed = StatusFeed::new(Status::default());
        {
            let guard = feed.lock().expect("status lock");
            assert!(!guard.connected);
        }
        assert!(!feed.dirty.load(Ordering::Acquire));
    }

    #[test]
    fn helper_metrics_timestamp_only_change_does_not_publish() {
        let published = Status {
            helper_metrics: Some(limina_ipc::HelperMetrics {
                open_fds: Some(3),
                open_handles: None,
                collected_at_ms: 100,
            }),
            ..Status::default()
        };
        let mut current = published.clone();
        current
            .helper_metrics
            .as_mut()
            .expect("metrics")
            .collected_at_ms = 200;
        assert!(!StatusFeed::changed_for_publish(&published, &current));
        current.helper_metrics.as_mut().expect("metrics").open_fds = Some(4);
        assert!(StatusFeed::changed_for_publish(&published, &current));
    }

    #[test]
    fn mutating_lock_marks_dirty_on_deref_mut() {
        let feed = StatusFeed::new(Status::default());
        {
            let mut guard = feed.lock().expect("status lock");
            guard.connected = true;
        }
        assert!(feed.dirty.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn read_only_lock_does_not_publish() {
        let feed = Arc::new(StatusFeed::new(Status::default()));
        let mut rx = feed.subscribe();
        let publisher = tokio::spawn(feed.clone().run());
        {
            let guard = feed.lock().expect("status lock");
            assert!(!guard.connected);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(120), rx.changed())
                .await
                .is_err(),
            "read-only lock must not publish status"
        );
        assert_eq!(feed.snapshot_count(), 0);
        publisher.abort();
    }

    #[tokio::test]
    async fn mutating_lock_publishes_after_debounce() {
        let feed = Arc::new(StatusFeed::new(Status::default()));
        let mut rx = feed.subscribe();
        let publisher = tokio::spawn(feed.clone().run());
        {
            let mut guard = feed.lock().expect("status lock");
            guard.connected = true;
        }
        tokio::time::timeout(Duration::from_millis(500), rx.changed())
            .await
            .expect("status publish must arrive after debounce")
            .expect("watch channel open");
        assert!(rx.borrow_and_update().connected);
        assert_eq!(feed.snapshot_count(), 1);
        publisher.abort();
    }

    #[tokio::test]
    async fn mutations_during_debounce_are_not_lost() {
        let feed = Arc::new(StatusFeed::new(Status::default()));
        let mut rx = feed.subscribe();
        let publisher = tokio::spawn(feed.clone().run());
        {
            let mut guard = feed.lock().expect("status lock");
            guard.connected = true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        {
            let mut guard = feed.lock().expect("status lock");
            guard.local_name = Some("after-debounce".to_owned());
        }
        loop {
            tokio::time::timeout(Duration::from_millis(500), rx.changed())
                .await
                .expect("status publish must arrive")
                .expect("watch channel open");
            let published = rx.borrow_and_update();
            if published.connected && published.local_name.as_deref() == Some("after-debounce") {
                break;
            }
        }
        publisher.abort();
    }

    #[tokio::test]
    async fn countdown_only_changes_do_not_publish_status() {
        use limina_ipc::{EdgeSuppressNotice, LeaseView};

        let lease = |remaining_ms| LeaseView {
            target: "02".repeat(16),
            source: "01".repeat(16),
            epoch: 1,
            remaining_ms,
            policy: "local_priority".to_owned(),
            state: "active".to_owned(),
        };
        let status = Status {
            outbound: Some(lease(5_000)),
            inbounds: vec![lease(4_000)],
            edge_suppress_notice: Some(EdgeSuppressNotice {
                sequence: 1,
                enabled: true,
                remaining_ms: 2_000,
                remote: false,
            }),
            ..Status::default()
        };
        let feed = Arc::new(StatusFeed::new(status));
        let mut rx = feed.subscribe();
        let publisher = tokio::spawn(feed.clone().run());
        {
            let mut guard = feed.lock().expect("status lock");
            guard.outbound.as_mut().expect("outbound").remaining_ms = 4_999;
            guard.inbounds[0].remaining_ms = 3_999;
            guard
                .edge_suppress_notice
                .as_mut()
                .expect("suppress notice")
                .remaining_ms = 1_999;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(150), rx.changed())
                .await
                .is_err(),
            "countdown-only refresh must not publish a new status snapshot"
        );
        {
            let mut guard = feed.lock().expect("status lock");
            guard.outbound.as_mut().expect("outbound").state = "provisional".to_owned();
        }
        tokio::time::timeout(Duration::from_millis(500), rx.changed())
            .await
            .expect("a real status change must still publish")
            .expect("watch channel open");
        let published = rx.borrow_and_update();
        assert_eq!(
            published.outbound.as_ref().expect("outbound").state,
            "provisional"
        );
        assert_eq!(
            published.outbound.as_ref().expect("outbound").remaining_ms,
            4_999
        );
        publisher.abort();
    }
}
