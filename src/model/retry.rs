//! What a commit loop is made of, for a model that runs one: nothing below the models
//! runs a transaction again (`docs/data-model-plan.md`, section 11).

use std::time::Duration;

use crate::engine::{Connector, Partition};
use crate::wire::CommitRejection;

/// Waits between the attempts of a commit loop: a random time up to a bound that
/// starts at `first` and doubles with each attempt, up to `max`, for at most
/// `max_attempts` attempts in all.
///
/// A loop with it runs a transaction, commits it, and on a rejection
/// [`worth_another_attempt`] waits and runs it again from the new head while
/// [`another_after`](Self::another_after) allows. It never runs the transaction again
/// while a commit is in doubt: that commit is resumed
/// ([`Partition::resume`]), and if the resume answers a rejection, the commit was not
/// added and is handled as any other rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// How many attempts a loop makes at most.
    pub max_attempts: u32,
    /// The bound of the first wait. It doubles with each attempt.
    pub first: Duration,
    /// The most the bound grows to.
    pub max: Duration,
}

impl Default for Backoff {
    /// 10 attempts, with waits bounded from 2 ms to 250 ms.
    fn default() -> Self {
        Self {
            max_attempts: 10,
            first: Duration::from_millis(2),
            max: Duration::from_millis(250),
        }
    }
}

impl Backoff {
    /// Whether attempt `attempt`, counted from 1, may be followed by another.
    pub fn another_after(&self, attempt: u32) -> bool {
        attempt < self.max_attempts.max(1)
    }

    /// The bound of the wait after attempt `attempt`, counted from 1: `first` doubled
    /// `attempt - 1` times, and at most `max`.
    pub fn bound(&self, attempt: u32) -> Duration {
        let doublings = attempt.saturating_sub(1).min(31);
        self.first.saturating_mul(1 << doublings).min(self.max)
    }

    /// Waits after attempt `attempt`: a random time up to [`bound`](Self::bound), made
    /// through [`Partition::pause_up_to`], so in simulated time under the simulator.
    /// Returns the wait.
    pub fn wait<C: Connector>(&self, partition: &Partition<C>, attempt: u32) -> Duration {
        partition.pause_up_to(self.bound(attempt))
    }
}

/// Whether a commit rejected for `reason` is worth running again from the new head:
/// [`Stale`](CommitRejection::Stale), [`Conflict`](CommitRejection::Conflict),
/// [`BaseTooOld`](CommitRejection::BaseTooOld) and [`Expired`](CommitRejection::Expired). The
/// others would be rejected again.
pub fn worth_another_attempt(reason: &CommitRejection) -> bool {
    matches!(
        reason,
        CommitRejection::Stale
            | CommitRejection::Conflict(_)
            | CommitRejection::BaseTooOld
            | CommitRejection::Expired
    )
}
