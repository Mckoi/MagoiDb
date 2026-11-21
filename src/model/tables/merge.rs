//! The merge function of the type `"tables"` (`docs/table-model-plan.md`, section 10).
//!
//! 1. **The stamp.** A proposal whose stamp is not its base's index was not made
//!    through the handle: a violation with no detail.
//! 2. **On the head**, it is accepted: the client's checks ran against the same tree.
//! 3. **The log is replayed** on the merged tree, in order, and kept as it is:
//!    - `Lease`: the table's schema must be on the merged tree; the sequence there
//!      gets `n` more.
//!    - `Create`: the catalog and the table ids must be as in the base; both are taken
//!      from the proposal, with the new table's schema and sequence.
//!    - `Drop`: the same, and the table's schema and rows record must be as in the
//!      base; the catalog and the table ids are taken, and every key of the table is
//!      removed.
//!    - `Table`: the table's schema must be as in the base.
//!    - `Row` and `Large`: gathered by table. Each must follow its table's `Table`
//!      entry, or the log does not read.
//! 4. **Each table with row entries**: if the head left its rows record as in the base
//!    (the whole-table path), its rows record, every index of its schema and every
//!    `Large` key are taken from the proposal, and no row is read. Otherwise four
//!    passes over the table's row entries:
//!    1. *Check.* Each row on the merged tree must have the version the transaction
//!       saw, or be absent for an insert, or it is a serialization failure of the row.
//!    2. *Take out.* Each row that was there, and whose values in an index change or
//!       which goes, is taken out of that index, while the rows still hold their old
//!       values.
//!    3. *Write.* Each row is read from the proposal and put in the merged rows
//!       record, or removed; each `Large` key is taken.
//!    4. *Put in.* Each row that is there now is put in each index it left, or is new
//!       to. A unique index that holds another row with the same key is a constraint
//!       violation of the index and the row.
//!
//!    Uniqueness is so checked on the final state: every old entry is out before any
//!    new one goes in, so a swap of two unique values in one transaction passes.
//! 5. **The stamp** is taken, and the answer is `Merge`.
//!
//! Every change to the catalog conflicts with every other: two creates at once take
//! the same table id from their base, so the rule also keeps table ids unique.
//!
//! The merge reads a row from the proposal, and the values of indexed columns, large
//! ones included, from the proposal and the merged tree; it trusts the types and
//! NULLs the handle checked. A collation an index uses that the function's set does
//! not have is a violation with no detail.
//!
//! **A rejection's detail** begins with its kind: 1 for a serialization failure,
//! followed by `[table u32][row u64]` (row 0 for the table itself, table 0 for the
//! catalog), and 2 for a constraint violation, followed by
//! `[table u32][index u16][row u64]`, the numbers big-endian. An empty detail means the
//! commit was not made through the handle, or its log does not read.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;

use super::handle::LogEntry;
use super::index::{Ix, Probes};
use super::schema::Collations;
use super::store::{Shape, Stored};
use super::value::Cell;
use super::{
    CATALOG, KIND, LOG, STAMP, TABLE_IDS, Value, catalog, index_key, large_key, rows_key,
    schema_key, sequence_key, table_keys,
};
use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError, RecordKey};
use crate::collections::Sequence;
use crate::magoi::{self, Edit, Snapshot};
use crate::model::{Merge, Model, Replayed, Stop, replay};
use crate::partition::CommitRejection;
use crate::partition::merge::{Decision, MergeFunction, Proposal, Registry};

/// The kind byte of a serialization failure's detail.
pub(crate) const SERIALIZATION: u8 = 1;

/// The detail of a serialization failure of `row` of `table`.
pub(crate) fn serialization(table: u32, row: u64) -> Stop {
    let mut detail = vec![SERIALIZATION];
    detail.extend_from_slice(&table.to_be_bytes());
    detail.extend_from_slice(&row.to_be_bytes());
    Stop::Violation(detail)
}

/// The kind byte of a constraint violation's detail.
pub(crate) const CONSTRAINT: u8 = 2;

/// The detail of a constraint violation of `index` of `table` by `row`.
fn constraint(table: u32, index: u16, row: u64) -> Stop {
    let mut detail = vec![CONSTRAINT];
    detail.extend_from_slice(&table.to_be_bytes());
    detail.extend_from_slice(&index.to_be_bytes());
    detail.extend_from_slice(&row.to_be_bytes());
    Stop::Violation(detail)
}

/// Why the merge refused a commit, read from the rejection's detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// Another commit wrote what this one relied on: a row it updated or deleted, or
    /// one it inserted (`row`); the table's schema, or the table itself (`row` 0); the
    /// catalog (`table` 0). Running the transaction again on the new head can cure it.
    Serialization { table: u32, row: u64 },
    /// A unique index of `table` holds, on the head, the key this commit wrote for
    /// `row`, for another row. Running it again gives it again.
    Constraint { table: u32, index: u16, row: u64 },
}

impl Rejection {
    /// The rejection a conflict's detail holds: `None` for an empty detail (a commit
    /// not made through the handle, or whose log does not read) or one of another
    /// form.
    pub fn decode(detail: &[u8]) -> Option<Self> {
        let (&kind, rest) = detail.split_first()?;
        let table = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
        let rest = &rest[4..];
        match (kind, rest.len()) {
            (SERIALIZATION, 8) => Some(Rejection::Serialization {
                table,
                row: u64::from_be_bytes(rest.try_into().ok()?),
            }),
            (CONSTRAINT, 10) => Some(Rejection::Constraint {
                table,
                index: u16::from_be_bytes(rest[..2].try_into().ok()?),
                row: u64::from_be_bytes(rest[2..].try_into().ok()?),
            }),
            _ => None,
        }
    }

    /// The rejection inside `err`, if it is a commit refused by the merge with a
    /// detail that reads.
    pub fn of(err: &magoi::Error) -> Option<Self> {
        match err {
            magoi::Error::Rejected {
                reason: CommitRejection::Conflict(detail),
                ..
            } => Self::decode(detail),
            _ => None,
        }
    }
}

/// Whether a rejected commit of this model is worth running again from the new head:
/// a serialization failure, `BaseTooOld` and `Stale` are; a constraint violation, a
/// conflict whose detail does not read, and the rest are not. The model library's
/// [`worth_another_attempt`](crate::model::worth_another_attempt) takes every
/// conflict as worth it, so a commit loop on this model uses this one.
pub fn worth_another_attempt(reason: &CommitRejection) -> bool {
    match reason {
        CommitRejection::Stale | CommitRejection::BaseTooOld => true,
        CommitRejection::Conflict(detail) => matches!(
            Rejection::decode(detail),
            Some(Rejection::Serialization { .. })
        ),
        _ => false,
    }
}

/// The model, and its merge function, with the collations its indexes are kept in.
#[derive(Debug, Clone)]
pub struct Tables {
    collations: Collations,
    /// Whether a table the head left alone is taken whole. Always, but in the test
    /// that compares the two paths.
    whole_table: bool,
    /// Whether each merge keeps a cache of the rows its index searches read.
    probe_cache: bool,
    /// How often each path was taken, for the tests.
    #[cfg(test)]
    paths: Option<Arc<Paths>>,
}

/// How many tables a test's merges took whole and by the four passes.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct Paths {
    pub(crate) whole: std::sync::atomic::AtomicU64,
    pub(crate) passes: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
impl Paths {
    pub(crate) fn whole(&self) -> u64 {
        self.whole.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn passes(&self) -> u64 {
        self.passes.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Default for Tables {
    fn default() -> Self {
        Self::new(Collations::new())
    }
}

impl Tables {
    pub fn new(collations: Collations) -> Self {
        Self {
            collations,
            whole_table: true,
            probe_cache: false,
            #[cfg(test)]
            paths: None,
        }
    }

    /// The same function, counting in `paths` the tables it takes whole and by the
    /// passes, for the tests.
    #[cfg(test)]
    pub(crate) fn counting(self, paths: Arc<Paths>) -> Self {
        Self {
            paths: Some(paths),
            ..self
        }
    }

    /// The same function, whose merges keep a cache of the rows their index searches
    /// read (`docs/table-model-plan.md`, section 8), or not (the default). Each merge
    /// has a cache of its own, and forgets each row it writes.
    pub fn with_probe_cache(self, on: bool) -> Self {
        Self {
            probe_cache: on,
            ..self
        }
    }

    /// Registers this function under the type, in place of any there: each partition
    /// server's worker gets a copy.
    pub fn register<S: BlockStore + 'static>(self, registry: &mut Registry<S>) {
        registry.register(KIND, move || Box::new(self.clone()));
    }

    /// The function with the whole-table path turned off, so that every table goes by
    /// the four passes: for the test that the two give the same tree.
    #[cfg(test)]
    pub(crate) fn without_whole_table_path(collations: Collations) -> Self {
        Self {
            collations,
            whole_table: false,
            probe_cache: false,
            #[cfg(test)]
            paths: None,
        }
    }

    pub fn collations(&self) -> &Collations {
        &self.collations
    }
}

impl Model for Tables {
    const KIND: &'static str = KIND;

    /// The function with the library's collations.
    fn merge_function<S: BlockStore + 'static>() -> Box<dyn MergeFunction<S>> {
        Box::new(Tables::default())
    }
}

impl<S: BlockStore> MergeFunction<S> for Tables {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        Stop::into_decision(merge(&mut Merge::new(job, tree), self))
    }
}

/// What the log says a commit did to one table's rows.
#[derive(Debug, Default)]
struct Rows {
    /// Each row touched, with the version the transaction read (`None` for an
    /// insert), in row id order.
    rows: Vec<(u64, Option<u32>)>,
    /// The large values' records written or removed: column, row.
    large: Vec<(u16, u64)>,
}

/// The log does not read as the handle writes it.
fn unreadable() -> Stop {
    Stop::Violation(Vec::new())
}

fn merge<S: BlockStore>(merge: &mut Merge<'_, S>, function: &Tables) -> Result<Decision, Stop> {
    // A commit made through the handle carries its base's index. One without it was
    // made with a bare tree transaction, whose metadata is its base's.
    let mut stamp = Vec::new();
    merge.proposal().record(STAMP)?.read_to_end(&mut stamp)?;
    if stamp != merge.job().base.0.to_le_bytes() {
        return Err(unreadable());
    }
    if merge.job().base_is_head() {
        return Ok(Decision::Accept);
    }
    let mut tables: BTreeMap<u32, Rows> = BTreeMap::new();
    let mut current = None;
    replay(merge, LOG, |merge, entry: LogEntry| {
        match entry {
            LogEntry::Lease { table, n } => {
                if catalog::schema(&*merge, table)?.is_none() {
                    return Err(serialization(table, 0));
                }
                let sequence = Sequence::at(sequence_key(table));
                let last = sequence.current(&*merge)?;
                let last = last.checked_add(n).ok_or_else(unreadable)?;
                merge.put(sequence.key(), &last.to_be_bytes())?;
            }
            LogEntry::Create { table, .. } => {
                take_catalog(merge)?;
                merge.take(schema_key(table))?;
                merge.take(sequence_key(table))?;
            }
            LogEntry::Drop { table, .. } => {
                if !merge.unchanged(schema_key(table))? || !merge.unchanged(rows_key(table))? {
                    return Err(serialization(table, 0));
                }
                take_catalog(merge)?;
                let keys: Vec<RecordKey> =
                    merge.keys(table_keys(table)).collect::<Result<_, _>>()?;
                for key in keys {
                    merge.put(key, &[])?;
                }
            }
            LogEntry::Table { table } => {
                if !merge.unchanged(schema_key(table))? {
                    return Err(serialization(table, 0));
                }
                if tables.insert(table, Rows::default()).is_some() {
                    return Err(unreadable());
                }
                current = Some(table);
            }
            LogEntry::Row { table, row, seen } => {
                if current != Some(table) {
                    return Err(unreadable());
                }
                tables
                    .get_mut(&table)
                    .expect("its Table entry came first")
                    .rows
                    .push((row, seen));
            }
            LogEntry::Large { table, column, row } => {
                if current != Some(table) {
                    return Err(unreadable());
                }
                tables
                    .get_mut(&table)
                    .expect("its Table entry came first")
                    .large
                    .push((column, row));
            }
        }
        Ok(Replayed::Keep)
    })?;
    for (table, rows) in tables {
        merge_table(merge, function, table, &rows)?;
    }
    merge.take(STAMP)?;
    Ok(Decision::Merge)
}

/// Takes the catalog and the table ids from the proposal, if the head left both as in
/// the base: every change to the catalog conflicts with every other.
fn take_catalog<S: BlockStore>(merge: &mut Merge<'_, S>) -> Result<(), Stop> {
    if !merge.unchanged(CATALOG)? || !merge.unchanged(TABLE_IDS)? {
        return Err(serialization(0, 0));
    }
    merge.take(CATALOG)?;
    merge.take(TABLE_IDS)?;
    Ok(())
}

/// Merges one table's rows: by the whole-table path if the head left its rows record
/// as in the base, and by the four passes otherwise.
fn merge_table<S: BlockStore>(
    merge: &mut Merge<'_, S>,
    function: &Tables,
    table: u32,
    rows: &Rows,
) -> Result<(), Stop> {
    // The schema on the merged tree: the head's, which the `Table` entry found as the
    // transaction saw it, or the one a `Create` took.
    let Some(schema) = catalog::schema(&*merge, table)? else {
        return Err(serialization(table, 0));
    };
    let whole = function.whole_table && merge.unchanged(rows_key(table))?;
    #[cfg(test)]
    if let Some(paths) = &function.paths {
        let path = if whole { &paths.whole } else { &paths.passes };
        path.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if !whole {
        let probes = function.probe_cache.then(|| Arc::new(Probes::default()));
        let indexes = Ix::all(table, &schema, &function.collations)
            .map_err(magoi::Error::from)?
            .into_iter()
            .map(|ix| ix.with_probes(probes.clone()))
            .collect::<Vec<_>>();
        return replay_rows(
            merge,
            &schema.shape(table),
            &indexes,
            probes.as_deref(),
            rows,
        );
    }
    // Every change to a row writes its entry again, and an index or a large value
    // changes only with a row of its table: so the head left them all as in the base.
    merge.take(rows_key(table))?;
    for index in &schema.indexes {
        merge.take(index_key(table, index.id))?;
    }
    for &(column, row) in &rows.large {
        merge.take(large_key(table, column, row))?;
    }
    Ok(())
}

/// A row touched by the commit: as the merged tree had it, as the proposal has it, and
/// its values in each index, before and after (`None` where the row is not there).
struct Touched {
    row: u64,
    old: Option<Stored>,
    new: Option<Stored>,
    old_keys: Vec<Option<Vec<Value>>>,
    new_keys: Vec<Option<Vec<Value>>>,
}

/// The four passes over a table's row entries, as the module's documentation gives
/// them.
fn replay_rows<S: BlockStore>(
    merge: &mut Merge<'_, S>,
    shape: &Shape,
    indexes: &[Ix],
    probes: Option<&Probes>,
    rows: &Rows,
) -> Result<(), Stop> {
    let table = shape.table();
    // Pass 1, and everything the edits need, read before any edit.
    let mut touched = Vec::with_capacity(rows.rows.len());
    for &(row, seen) in &rows.rows {
        let old = shape.get(&*merge, row)?;
        let fits = match (seen, &old) {
            (None, None) => true,
            (Some(seen), Some(old)) => old.version == seen,
            _ => false,
        };
        if !fits {
            return Err(serialization(table, row));
        }
        let old_keys = keys_of(&*merge, shape, indexes, row, old.as_ref())?;
        let proposal = merge.proposal();
        let new = shape.get(&proposal, row)?;
        let new_keys = keys_of(&proposal, shape, indexes, row, new.as_ref())?;
        touched.push(Touched {
            row,
            old,
            new,
            old_keys,
            new_keys,
        });
    }
    // Pass 2: out of each index it moves in or leaves, while the rows are as they were.
    for t in &touched {
        for (i, ix) in indexes.iter().enumerate() {
            if let Some(old) = &t.old_keys[i]
                && t.new_keys[i].as_ref() != Some(old)
            {
                ix.take_out(merge, shape, t.row, old)?;
            }
        }
    }
    // Pass 3: the rows and their large values, as the proposal has them.
    for t in &touched {
        match &t.new {
            Some(new) => shape.write(merge, t.row, new)?,
            None if t.old.is_some() => {
                shape.erase(merge, t.row)?;
            }
            None => {}
        }
    }
    for &(column, row) in &rows.large {
        merge.take(large_key(table, column, row))?;
    }
    // Pass 2 may have cached a touched row with its old values.
    if let Some(probes) = probes {
        for t in &touched {
            probes.forget_row(table, t.row);
        }
    }
    // Pass 4: into each index it moved in or is new to, if a unique one lets it.
    for t in &touched {
        for (i, ix) in indexes.iter().enumerate() {
            if let Some(new) = &t.new_keys[i]
                && t.old_keys[i].as_ref() != Some(new)
            {
                if ix.holder(&*merge, shape, new, Some(t.row))?.is_some() {
                    return Err(constraint(table, ix.id, t.row));
                }
                ix.put_in(merge, shape, t.row, new)?;
            }
        }
    }
    Ok(())
}

/// A row's values in each index, each large value read from `s`, or `None` for each
/// if the row is not there.
fn keys_of<S: Snapshot>(
    s: &S,
    shape: &Shape,
    indexes: &[Ix],
    row: u64,
    stored: Option<&Stored>,
) -> Result<Vec<Option<Vec<Value>>>, magoi::Error> {
    indexes
        .iter()
        .map(|ix| {
            let Some(stored) = stored else {
                return Ok(None);
            };
            ix.positions()
                .map(|p| match &stored.cells[p] {
                    Cell::Value(value) => Ok(value.clone()),
                    Cell::Large => shape.load(s, row, p),
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some)
        })
        .collect()
}
