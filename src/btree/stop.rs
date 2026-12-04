//! Stopping work on a tree from another thread (`docs/sql-stop-plan.md`, section 3): the
//! flag, and why it was set.
//!
//! A tree that has been given a flag looks at it at every block it reads, at every edit,
//! and at each call of a read that may reach no block
//! ([`BTree::set_stop`](super::BTree::set_stop)), and fails with
//! [`BTreeError::Stopped`](super::BTreeError::Stopped) once it is set. Nothing is ever
//! interrupted between two looks, so nothing is left half done that a failed read of a
//! block could not leave so.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

/// Why work was told to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Whoever asked for the work no longer wants it.
    Cancelled,
    /// It ran longer than it was given.
    TimedOut,
    /// Whoever runs it is closing.
    Closing,
    /// It held more memory than it was given.
    Memory,
    /// Its result is longer than it was given.
    ResultTooLong,
}

impl StopReason {
    const ALL: [StopReason; 5] = [
        StopReason::Cancelled,
        StopReason::TimedOut,
        StopReason::Closing,
        StopReason::Memory,
        StopReason::ResultTooLong,
    ];
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StopReason::Cancelled => "cancelled",
            StopReason::TimedOut => "it ran too long",
            StopReason::Closing => "closing",
            StopReason::Memory => "it held too much memory",
            StopReason::ResultTooLong => "its result is too long",
        })
    }
}

/// Tells work on another thread to stop. Clones are one flag, and it is never cleared:
/// each piece of work that may be stopped alone has a flag of its own.
#[derive(Debug, Clone, Default)]
pub struct StopFlag {
    /// 0, or a reason's place in [`StopReason::ALL`] and 1.
    set: Arc<AtomicU8>,
    /// The looks left before the flag sets itself, for the tests ([`StopFlag::after`]).
    #[cfg(test)]
    left: Option<Arc<std::sync::atomic::AtomicU64>>,
}

impl StopFlag {
    /// A flag that is not set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the flag, from any thread. The first reason given is kept.
    pub fn stop(&self, reason: StopReason) {
        let set = StopReason::ALL.iter().position(|r| *r == reason);
        let set = set.expect("every reason is listed") as u8 + 1;
        let _ = (self.set).compare_exchange(0, set, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Why the flag was set, `None` while it is not.
    #[inline]
    pub fn reason(&self) -> Option<StopReason> {
        #[cfg(test)]
        self.looked();
        match self.set.load(Ordering::Relaxed) {
            0 => None,
            set => Some(StopReason::ALL[usize::from(set) - 1]),
        }
    }

    /// A flag that is set, `Cancelled`, by the `n`th look at it, from 1: for the tests that
    /// stop a piece of work at each of its checks.
    #[cfg(test)]
    pub(crate) fn after(n: u64) -> Self {
        assert!(n > 0, "the first look is 1");
        Self {
            set: Arc::default(),
            left: Some(Arc::new(std::sync::atomic::AtomicU64::new(n))),
        }
    }

    /// How many more looks a flag made by [`StopFlag::after`] takes before it is set: what a
    /// piece of work took of a number it never reaches.
    #[cfg(test)]
    pub(crate) fn left(&self) -> u64 {
        (self.left.as_ref()).map_or(0, |left| left.load(Ordering::Relaxed))
    }

    /// Counts a look at a flag made by [`StopFlag::after`].
    #[cfg(test)]
    fn looked(&self) {
        let one_less = |left: u64| left.checked_sub(1);
        if let Some(left) = &self.left
            && left.try_update(Ordering::Relaxed, Ordering::Relaxed, one_less) == Ok(1)
        {
            self.stop(StopReason::Cancelled);
        }
    }
}
