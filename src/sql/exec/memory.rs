//! What a statement's rows take in memory, counted against its limits
//! (`docs/sql-stop-plan.md`, section 6).
//!
//! Every holder of rows has a [`Charge`]: it counts the bytes of the rows it takes, as a held
//! table's are counted ([`held_bytes`]), and gives them back when it is dropped. A count past
//! the limit fails nothing itself: it sets the statement's flag, and the next look at the
//! flag stops the statement, so no holder has an error of its own. With no limit nothing is
//! measured.
//!
//! **Rows handed on** (a sort's, a grouping's) are counted no more by the holder that gives
//! them, and by the next as it takes each: whoever takes them lets go of each as it goes, so
//! that they are never all held twice. What is left of them meanwhile is not counted.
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
