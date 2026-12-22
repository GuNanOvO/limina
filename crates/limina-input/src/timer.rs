//! Scoped high-resolution multimedia timer for paced input paths.
//!
//! Windows timer resolution defaults to coarse steps that can stretch a 1 ms
//! sleep into 4 ms or more. Holding this guard raises the process timer
//! resolution until the active outbound lease or helper capture ends.

#[cfg(target_os = "windows")]
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(test)]
static ACTIVE_GUARDS: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
fn active_guards() -> usize {
    ACTIVE_GUARDS.load(Ordering::Acquire)
}

/// RAII guard holding the 1 ms Windows multimedia timer resolution.
#[derive(Debug)]
pub struct HighResTimerGuard;

impl HighResTimerGuard {
    /// Acquire the 1 ms timer resolution for this process.
    pub fn acquire() -> Self {
        #[cfg(target_os = "windows")]
        {
            // SAFETY: `timeBeginPeriod` is a thread-safe Win32 multimedia API
            // that increments a process-wide timer-resolution reference count.
            // Every call is paired with `timeEndPeriod(1)` in `Drop`.
            unsafe {
                timeBeginPeriod(1);
            }
        }
        #[cfg(test)]
        ACTIVE_GUARDS.fetch_add(1, Ordering::AcqRel);
        Self
    }

    /// Keep a guard present exactly while `active` is true.
    pub fn sync(slot: &mut Option<Self>, active: bool) {
        if active {
            if slot.is_none() {
                *slot = Some(Self::acquire());
            }
        } else {
            *slot = None;
        }
    }
}

#[cfg(any(target_os = "windows", test))]
impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            // SAFETY: `timeEndPeriod` matches the successful
            // `timeBeginPeriod(1)` call made in `acquire` for this guard.
            unsafe {
                timeEndPeriod(1);
            }
        }
        #[cfg(test)]
        ACTIVE_GUARDS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_res_guard_lifecycle_releases_on_drop() {
        let before = active_guards();
        let mut slot: Option<HighResTimerGuard> = None;
        HighResTimerGuard::sync(&mut slot, true);
        assert!(slot.is_some());
        assert_eq!(active_guards(), before + 1);
        HighResTimerGuard::sync(&mut slot, true);
        assert_eq!(active_guards(), before + 1, "active sync is idempotent");
        HighResTimerGuard::sync(&mut slot, false);
        assert!(slot.is_none());
        assert_eq!(active_guards(), before);
        {
            let _guard = HighResTimerGuard::acquire();
            assert_eq!(active_guards(), before + 1);
        }
        assert_eq!(active_guards(), before);
    }
}
