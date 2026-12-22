//! What a statement's rows take in memory, counted against its limits
//! (`docs/sql-stop-plan.md`, section 6).
//!
//! Every holder of rows has a [`Charge`]: it counts the bytes of the rows it takes, as a held
//! table's are counted ([`held_bytes`]), and gives them back when it is dropped. A count past
//! the limit fails nothing itself: it sets the statement's flag, and the next look at the
//! flag stops the statement, so no holder has an error of its own. With no limit nothing is
//! measured.
//!
//! **Rows handed on** (a sort's, a grouping's) are counted until they are taken: [`Handed`]
//! holds them and lets go of each as it gives it, and the next holder counts it as it takes
//! it, so that they are never counted twice (`docs/sql-from-rows-plan.md`, section 2). The
//! group rows a grouping hands its own sort are the ones not counted meanwhile.
//!
//! **Not counted**: a join's held tables and the tree's edits, which have budgets of their
//! own; row ids gathered from an index; and what `tables` copies of a write's rows, of an
//! index's keys and of the columns `ANALYZE` reads.

use std::cell::Cell;

use super::join::held_bytes;
use crate::engine::{StopFlag, StopReason};
use crate::model::tables::Value;
use crate::sql::expr::eval::Env;

/// The most bytes a statement's rows may take at a time, and a query's result:
/// `sql::Limits` without its flag.
#[derive(Debug, Clone, Copy)]
pub(in crate::sql) struct Most {
    pub(in crate::sql) memory: u64,
    pub(in crate::sql) result: u64,
}

impl Most {
    /// No limit.
    pub(in crate::sql) const ANY: Most = Most {
        memory: u64::MAX,
        result: u64::MAX,
    };
}

/// A count of bytes, and the most it may come to.
pub(in crate::sql) struct Memory<'t> {
    held: Cell<u64>,
    most: u64,
    stop: &'t StopFlag,
    /// Why the statement is stopped past the most.
    why: StopReason,
}

impl<'t> Memory<'t> {
    /// A count that sets `stop`, for `why`, past `most`: `None`, and nothing counted, for no
    /// limit or no flag to set.
    pub(super) fn of(stop: Option<&'t StopFlag>, most: u64, why: StopReason) -> Option<Self> {
        let stop = stop.filter(|_| most < u64::MAX)?;
        Some(Self {
            held: Cell::new(0),
            most,
            stop,
            why,
        })
    }

    /// Counts `bytes` more.
    pub(super) fn take(&self, bytes: u64) {
        let held = self.held.get().saturating_add(bytes);
        self.held.set(held);
        #[cfg(test)]
        peak::met(held);
        if held > self.most {
            self.stop.stop(self.why);
        }
    }
}

/// The bytes a holder of rows has counted among its statement's, given back when it is
/// dropped.
pub(super) struct Charge<'a> {
    on: Option<&'a Memory<'a>>,
    bytes: u64,
}

impl<'a> Charge<'a> {
    /// A charge of nothing yet, on the statement `env` is of.
    pub(super) fn new(env: &Env<'a>) -> Self {
        Self {
            on: env.subqueries.memory(),
            bytes: 0,
        }
    }

    /// Counts `bytes` more, worked out only where bytes are counted.
    pub(super) fn take(&mut self, bytes: impl FnOnce() -> u64) {
        if let Some(memory) = self.on {
            let bytes = bytes();
            self.bytes += bytes;
            memory.take(bytes);
        }
    }

    /// Counts `row`.
    pub(super) fn take_row(&mut self, row: &[Value]) {
        self.take(|| held_bytes(row));
    }

    /// Gives back `bytes` of those counted.
    pub(super) fn give(&mut self, bytes: impl FnOnce() -> u64) {
        if let Some(memory) = self.on {
            let bytes = bytes();
            self.bytes -= bytes;
            memory.held.set(memory.held.get() - bytes);
        }
    }
}

impl Drop for Charge<'_> {
    fn drop(&mut self) {
        let all = self.bytes;
        self.give(|| all);
    }
}

/// Rows held to be handed on one at a time: what is left of them is counted, each let go of
/// as it is given (`docs/sql-from-rows-plan.md`, section 2).
pub(super) struct Handed<'a, T> {
    rows: std::vec::IntoIter<T>,
    charge: Charge<'a>,
}

impl<'a, T: Row> Handed<'a, T> {
    /// `rows`, which whoever made them in `env` counts no more.
    pub(super) fn new(rows: Vec<T>, env: &Env<'a>) -> Self {
        let mut charge = Charge::new(env);
        charge.take(|| rows.iter().map(Row::bytes).sum());
        Handed {
            rows: rows.into_iter(),
            charge,
        }
    }
}

impl<T: Row> Iterator for Handed<'_, T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        let row = self.rows.next()?;
        self.charge.give(|| row.bytes());
        Some(row)
    }
}

/// A row held, whose bytes are counted.
pub(super) trait Row {
    fn bytes(&self) -> u64;
}

impl Row for Vec<Value> {
    fn bytes(&self) -> u64 {
        held_bytes(self)
    }
}

/// A row with its id.
impl Row for (Option<u64>, Vec<Value>) {
    fn bytes(&self) -> u64 {
        held_bytes(&self.1)
    }
}

/// The most bytes counted at a time on a thread, for the measurement
/// (`docs/sql-from-rows-plan.md`, section 7).
#[cfg(test)]
pub(in crate::sql) mod peak {
    use std::cell::Cell;

    thread_local! {
        static PEAK: Cell<u64> = const { Cell::new(0) };
    }

    pub(super) fn met(held: u64) {
        PEAK.set(PEAK.get().max(held));
    }

    /// The most since the last call.
    pub(in crate::sql) fn take() -> u64 {
        PEAK.replace(0)
    }
}
