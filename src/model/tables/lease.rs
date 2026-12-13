//! Row ids: the cache of a [`Db`](super::Db) and the lease commit that fills it.
//!
//! Each table has a `Sequence` at its sequence key: the last row id leased. A lease is
//! a commit of its own, whose log holds one entry, `Lease(table, n)`: add `n` to the
//! sequence. The client reads its run from the head its commit returned: the sequence
//! there holds `v`, and the run is `v - n + 1` to `v`. A lease that loses to another
//! commit, or ends in doubt, is made again, up to [`Backoff`]'s attempts: at worst a
//! run is wasted.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use super::handle::LogEntry;
use super::worth_another_attempt;
use super::{Error, LOG, STAMP, Table, catalog, sequence_key, stored};
use crate::collections::Sequence;
use crate::engine::{self, Connector, Partition};
use crate::model::{Backoff, Log};

/// How many row ids a lease takes unless asked for another number.
pub const LEASE_IDS: u64 = 256;

/// The row ids a handle holds, by table: runs of ids, first to last, oldest first.
#[derive(Debug, Default)]
pub(crate) struct Cache {
    runs: Mutex<HashMap<u32, VecDeque<(u64, u64)>>>,
}

impl Cache {
    fn lock(&self) -> MutexGuard<'_, HashMap<u32, VecDeque<(u64, u64)>>> {
        self.runs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next id of `table`, if the cache holds one.
    pub(crate) fn take(&self, table: u32) -> Option<u64> {
        let mut runs = self.lock();
        let queue = runs.get_mut(&table)?;
        let (first, last) = queue.front_mut()?;
        let id = *first;
        if first == last {
            queue.pop_front();
        } else {
            *first += 1;
        }
        Some(id)
    }

    /// Adds the run `first..=last` of `table`.
    pub(crate) fn add(&self, table: u32, first: u64, last: u64) {
        self.lock()
            .entry(table)
            .or_default()
            .push_back((first, last));
    }

    /// Gives `ids` of `table`, taken from the cache in this order, back to its front, so
    /// that they are the next taken: a call that took them failed before using them.
    pub(crate) fn give_back(&self, table: u32, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let mut runs = self.lock();
        let queue = runs.entry(table).or_default();
        for &id in ids.iter().rev() {
            match queue.front_mut() {
                Some((first, _)) if *first == id + 1 => *first = id,
                _ => queue.push_front((id, id)),
            }
        }
    }

    /// How many ids of `table` the cache holds.
    #[cfg(test)]
    pub(crate) fn held(&self, table: u32) -> u64 {
        self.lock()
            .get(&table)
            .map_or(0, |q| q.iter().map(|(a, b)| b - a + 1).sum())
    }
}

/// A lease made up to its commit: a tree transaction on the head that adds `n` to the
/// table's sequence, with its log and stamp written. [`finish`] commits it.
pub(crate) struct Prepared<C: Connector> {
    tx: engine::Tx<C>,
    table: u32,
    n: u64,
}

impl<C: Connector> std::fmt::Debug for Prepared<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("table", &self.table)
            .field("n", &self.n)
            .finish_non_exhaustive()
    }
}

/// Prepares a lease of `n` ids of `table` on the head of `partition`. The table must be
/// on the head, under `table`'s name, or it is [`Error::NoTable`]: its schema there may
/// differ from the handle's, which a transaction that changed it holds.
pub(crate) fn prepare<C: Connector>(
    partition: &Partition<C>,
    table: &Table,
    n: u64,
) -> Result<Prepared<C>, engine::Error> {
    let mut tx = partition.begin()?;
    if catalog::schema(&tx, table.id)?.is_none_or(|schema| schema.name != table.name()) {
        return Err(Error::NoTable(table.name().to_string()).into());
    }
    let sequence = Sequence::at(sequence_key(table.id));
    let last = sequence.current(&tx).map_err(stored)?;
    let last = last
        .checked_add(n)
        .ok_or_else(|| stored(crate::collections::Error::Overflow))?;
    tx.put(sequence.key(), &last.to_be_bytes())?;
    let mut log = Log::new(LOG);
    log.push(&mut tx, &LogEntry::Lease { table: table.id, n })?;
    log.finish(&mut tx)?;
    let base = tx.base().index;
    tx.put(STAMP, &base.to_le_bytes())?;
    Ok(Prepared {
        tx,
        table: table.id,
        n,
    })
}

/// Commits a prepared lease, and returns its run, read from the head the commit
/// returned.
pub(crate) fn finish<C: Connector>(prepared: Prepared<C>) -> Result<(u64, u64), engine::Error> {
    let Prepared { tx, table, n } = prepared;
    let partition = tx.partition().clone();
    let head = tx.commit()?;
    let view = partition.view_at(head.index)?;
    let last = Sequence::at(sequence_key(table))
        .current(&view)
        .map_err(stored)?;
    Ok((last - n + 1, last))
}

/// Leases `n` ids of `table` and adds them to `cache`, making the lease again while it
/// loses to other commits or ends in doubt, within `backoff`'s attempts.
pub(crate) fn lease<C: Connector>(
    partition: &Partition<C>,
    cache: &Cache,
    table: &Table,
    n: u64,
) -> Result<(), engine::Error> {
    if n == 0 {
        return Ok(());
    }
    let backoff = Backoff::default();
    let mut attempt = 0;
    loop {
        attempt += 1;
        match prepare(partition, table, n).and_then(finish) {
            Ok((first, last)) => {
                cache.add(table.id, first, last);
                return Ok(());
            }
            Err(engine::Error::Rejected { reason, .. })
                if backoff.another_after(attempt) && worth_another_attempt(&reason) =>
            {
                backoff.wait(partition, attempt);
            }
            // Left as it is: a lease made twice wastes a run, and nothing more.
            Err(engine::Error::InDoubt(_)) if backoff.another_after(attempt) => {}
            // The caller's own commit was never sent: its pending commit must not reach
            // a caller who would resume it and take the transaction as committed.
            Err(engine::Error::InDoubt(_)) => return Err(Error::LeaseInDoubt.into()),
            Err(err) => return Err(err),
        }
    }
}
