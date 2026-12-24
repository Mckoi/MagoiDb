//! The merge function of the type `"tables"` (`docs/table-model-plan.md`, section 10).
//!
//! 1. **The stamp.** A proposal whose stamp is not its base's index was not made
//!    through the handle: a violation with no detail.
//! 2. **On the head**, it is accepted: the client's checks ran against the same tree.
//! 3. **The log is replayed** on the merged tree, in order, and kept as it is:
//!    - `Lease`: the table's schema must be on the merged tree; the sequence there
//!      gets `n` more.
//!    - `Create`: the catalog, the table ids and the schema count must be as in the
//!      base; all three are taken from the proposal, with the record of index names,
//!      the new table's schema and sequence.
//!    - `Drop`: the table's schema and every chunk of its rows must be as in the base, then the
//!      same as `Create`; the three are taken, and every key of the table is removed.
//!    - `Alter` (`docs/schema-change-plan.md`, section 7): the schema count must be as
//!      in the base, so no other commit changed a schema since, and it is taken, with
//!      the record of index names. The
//!      proposal's schema must follow from the base's by the handle's changes, or the
//!      log does not read; it is taken. Each index it dropped loses its record; each it
//!      added is taken from the proposal if the head left the table's rows as in the
//!      base (every chunk of them, `Merge::unchanged_range`), and is otherwise caught up (below).
//!    - `Stats` (`docs/sql-statistics-plan.md`, section 5): where the merged tree has no
//!      schema for the table, the entries before it replayed, the head dropped it, and
//!      the entry is dropped from the stored log; where the head left the table's
//!      statistics record as in the base, the proposal's is taken; where it changed it
//!      (another analysis), the head's stays and the entry is dropped. It never
//!      refuses, and it must come before the first `Table`, as `Alter` must.
//!    - `Table`: the table's schema must be as in the base. A table an `Alter` of the
//!      same log built an index on has none, or the log does not read: its rows must be
//!      the base's for the index to be right.
//!    - `Row` and `Large`: gathered by table. Each must follow its table's `Table`
//!      entry, or the log does not read.
//! 4. **Each table with row entries**: if the head left every chunk of its rows as in the
//!    base (the whole-table path), each chunk the proposal changed, every index of its
//!    schema and every `Large` key are taken from the proposal, and no row is read. Two
//!    commits may have cut the chunks differently; the merge works by rows, and relies on
//!    the chunks' fences alone (`store.rs`). Otherwise four
//!    passes over the table's row entries:
//!    1. *Check.* Each row on the merged tree must have the version the transaction
//!       saw, or be absent for an insert, or it is a serialization failure of the row.
//!    2. *Take out.* Each row that was there, and whose values in an index change or
//!       which goes, is taken out of that index, while the rows still hold their old
//!       values.
//!    3. *Write.* Each row is read from the proposal and put in the merged tree's
//!       chunks, or removed; each `Large` key is taken.
//!    4. *Put in.* Each row that is there now is put in each index it left, or is new
//!       to. A unique index that holds another row with the same key is a constraint
//!       violation of the index and the row.
//!
//!    Uniqueness is so checked on the final state: every old entry is out before any
//!    new one goes in, so a swap of two unique values in one transaction passes.
//! 5. **The stamp** is taken, and the answer is `Merge`.
//!
//! Every change to the catalog conflicts with every other: two creates at once take
//! the same table id from their base, so the rule also keeps table ids unique. Every
//! change of schema, a create, a drop or an alter, conflicts with every other, on any
//! table, through the schema count. The record of index names is written only by a
//! change of schema, so when the count is as in the base the head's record is the
//! base's, and the proposal's is taken with the count: an index's name checked on the
//! base holds on the head. It is not checked against the schemas, as the catalog is
//! not.
//!
//! The merge reads a row from the proposal, and the values of indexed columns, large
//! ones included, from the proposal and the merged tree; it trusts the types and
//! NULLs the handle checked. A collation an index uses that the function's set does
//! not have is a violation with no detail.
//!
//! **The catch-up** (`docs/schema-change-plan.md`, section 8). A new index's record in
//! the proposal is in the order of the base's rows; the merged tree has the head's.
//!
//! 1. *The changed rows*: the row ids of the table's `Row` entries in the log of each
//!    entry between and of the head ([`Merge::between`]), each once, read once a merge
//!    for every table. A job with no roots, logs longer than the function reads, or
//!    more changed rows than the merge's budget has left, is a serialization failure of
//!    the table, before the table's catch-up edits anything. The budget is the whole
//!    merge's: each index caught up spends its changed rows over its form's limit.
//! 2. Each changed row is read from the proposal, as the build saw it, and from the
//!    merged tree, and its key in the index worked out on each side. A row whose key is
//!    the same on both sides, or that is on neither, needs nothing.
//! 3. *Out*: each row the proposal has, and whose key changed or which went, is found
//!    by a search of the proposal's index that reads the proposal's rows, where the
//!    index and the rows agree.
//! 4. The index's record is taken, and those slots removed by position, the highest
//!    first.
//! 5. *In*: each row the merged tree has, and whose key changed or which is new, is put
//!    in with its key there; a unique index that holds the key for another row is a
//!    constraint violation of the index and the row.
//!
//! **A rejection's detail** begins with its kind: 1 for a serialization failure,
//! followed by `[table u32][row u64]` (row 0 for the table itself, table 0 for the
//! catalog), and 2 for a constraint violation, followed by
//! `[table u32][index u16][row u64]`, the numbers big-endian. An empty detail means the
//! commit was not made through the handle, or its log does not read.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::sync::Arc;

use super::handle::LogEntry;
use super::index::{Ix, Probes};
use super::schema::{Collations, Schema};
use super::store::{DEFAULT_CHUNK_MAX, Shape, Stored};
use super::value::Cell;
use super::{
    CATALOG, Error, INDEX_NAMES, KIND, LOG, SCHEMA_CHANGES, STAMP, TABLE_IDS, Value, catalog,
    index_key, large_key, rows_keys, schema_key, sequence_key, stats_key, table_keys,
};
use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError, RecordKey};
use crate::collections::Sequence;
use crate::engine::{self, Edit, Snapshot};
use crate::model::{Merge, Model, Replayed, Stop, read_log, replay};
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
    pub fn of(err: &engine::Error) -> Option<Self> {
        match err {
            engine::Error::Rejected {
                reason: CommitRejection::Conflict(detail),
                ..
            } => Self::decode(detail),
            _ => None,
        }
    }
}

/// Whether a rejected commit of this model is worth running again from the new head:
/// a serialization failure, `BaseTooOld`, `Expired` and `Stale` are; a constraint violation, a
/// conflict whose detail does not read, and the rest are not. The model library's
/// [`worth_another_attempt`](crate::model::worth_another_attempt) takes every
/// conflict as worth it, so a commit loop on this model uses this one.
pub fn worth_another_attempt(reason: &CommitRejection) -> bool {
    match reason {
        CommitRejection::Stale | CommitRejection::BaseTooOld | CommitRejection::Expired => true,
        CommitRejection::Conflict(detail) => matches!(
            Rejection::decode(detail),
            Some(Rejection::Serialization { .. })
        ),
        _ => false,
    }
}

/// The most changed rows a catch-up fixes in an index with a prefix in its slots: on
/// the second machine at a million rows, about 8.5 ms of the worker's time each, so
/// about 4.4 seconds in all (`docs/schema-change-plan.md`, step 1).
pub const CATCH_UP_ROWS: usize = 512;

/// The most changed rows a catch-up fixes in an index without a prefix, whose
/// searches read a row at each comparison: about 145 ms each there, so about 4.6
/// seconds in all.
pub const CATCH_UP_ROWS_PLAIN: usize = 32;

/// The most bytes of logs a merge reads to find the changed rows: as many as 4,096
/// logs of a leaf each. A commit between that wrote many rows has a long log, which
/// the catch-up reads whole whatever table it wrote.
pub const CATCH_UP_LOG_BYTES: u64 = 16 << 20;

/// The model, and its merge function, with the collations its indexes are kept in.
#[derive(Debug, Clone)]
pub struct Tables {
    collations: Collations,
    /// Whether a table the head left alone is taken whole. Always, but in the test
    /// that compares the two paths.
    whole_table: bool,
    /// Whether each merge keeps a cache of the rows its index searches read.
    probe_cache: bool,
    /// The most bytes of a chunk of rows a merge leaves with more than one row.
    chunk_max: usize,
    /// The most changed rows a catch-up fixes in an index with a prefix in its slots,
    /// and in one without.
    catch_up: (usize, usize),
    /// The most bytes of logs a merge reads to find the changed rows.
    catch_up_log_bytes: u64,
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
            chunk_max: DEFAULT_CHUNK_MAX,
            catch_up: (CATCH_UP_ROWS, CATCH_UP_ROWS_PLAIN),
            catch_up_log_bytes: CATCH_UP_LOG_BYTES,
            #[cfg(test)]
            paths: None,
        }
    }

    /// The same function, whose catch-up reads at most `bytes` of the logs of the
    /// entries between to find the changed rows, and is otherwise a serialization
    /// failure. The default is [`CATCH_UP_LOG_BYTES`].
    pub fn with_catch_up_log_bytes(self, bytes: u64) -> Self {
        Self {
            catch_up_log_bytes: bytes,
            ..self
        }
    }

    /// The same function, whose catch-up of an index built beside other writers fixes
    /// at most `prefixed` changed rows in an index with a prefix in its slots and
    /// `plain` in one without, and is otherwise a serialization failure
    /// (`docs/schema-change-plan.md`, section 8). The limits are of one merge's work,
    /// however many indexes and tables it builds: each index caught up spends its
    /// changed rows over its form's limit, and the merge may spend one whole. The
    /// defaults are [`CATCH_UP_ROWS`] and [`CATCH_UP_ROWS_PLAIN`]. Each must be at
    /// least 1.
    pub fn with_catch_up_limits(self, prefixed: usize, plain: usize) -> Self {
        assert!(prefixed > 0 && plain > 0, "a limit of at least one row");
        Self {
            catch_up: (prefixed, plain),
            ..self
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

    /// The same function, whose merges cut a chunk of rows of more than `bytes`, for the
    /// tests.
    #[cfg(test)]
    pub(crate) fn with_chunk_max(self, bytes: usize) -> Self {
        Self {
            chunk_max: bytes,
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
            whole_table: false,
            ..Self::new(collations)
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
    // The tables an `Alter` built an index on, which the log writes no rows of.
    let mut built: BTreeSet<u32> = BTreeSet::new();
    let mut budget = Budget::default();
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
                if !merge.unchanged(schema_key(table))?
                    || !merge.unchanged_range(rows_keys(table))?
                {
                    return Err(serialization(table, 0));
                }
                take_catalog(merge)?;
                let keys: Vec<RecordKey> =
                    merge.keys(table_keys(table)).collect::<Result<_, _>>()?;
                for key in keys {
                    merge.put(key, &[])?;
                }
            }
            LogEntry::Alter { table } => {
                // The handle writes every `Alter` before the first `Table`.
                if current.is_some() {
                    return Err(unreadable());
                }
                if replay_alter(merge, function, &mut budget, table)? {
                    built.insert(table);
                }
            }
            LogEntry::Stats { table } => {
                // The handle writes every `Stats` before the first `Table`.
                if current.is_some() {
                    return Err(unreadable());
                }
                return replay_stats(merge, table);
            }
            LogEntry::Table { table } => {
                if built.contains(&table) {
                    return Err(unreadable());
                }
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

/// Replays `Stats(table)`, as the module's documentation gives it. The table is looked
/// for on the merged tree, not the head: one created and analysed in one transaction is
/// in neither the base nor the head, and its `Create` was replayed before.
fn replay_stats<S: BlockStore>(
    merge: &mut Merge<'_, S>,
    table: u32,
) -> Result<Replayed<LogEntry>, Stop> {
    if catalog::schema(&*merge, table)?.is_none() {
        return Ok(Replayed::Drop);
    }
    let key = stats_key(table);
    if !merge.unchanged(key)? {
        return Ok(Replayed::Drop);
    }
    merge.take(key)?;
    Ok(Replayed::Keep)
}

/// Takes the catalog, the table ids and the schema count from the proposal, if the
/// head left all three as in the base: every change to the catalog conflicts with
/// every other, and every change of schema with every other.
fn take_catalog<S: BlockStore>(merge: &mut Merge<'_, S>) -> Result<(), Stop> {
    if !merge.unchanged(CATALOG)? || !merge.unchanged(TABLE_IDS)? {
        return Err(serialization(0, 0));
    }
    take_schema_count(merge)?;
    merge.take(CATALOG)?;
    merge.take(TABLE_IDS)?;
    Ok(())
}

/// Takes the schema count from the proposal, if the head left it as in the base: no
/// other commit changed a schema since. Otherwise a serialization failure with table 0,
/// as a clash on the catalog is. The record of index names is taken with it: only a
/// change of schema writes it, so the head's is the base's.
fn take_schema_count<S: BlockStore>(merge: &mut Merge<'_, S>) -> Result<(), Stop> {
    if !merge.unchanged(SCHEMA_CHANGES)? {
        return Err(serialization(0, 0));
    }
    merge.take(SCHEMA_CHANGES)?;
    merge.take(INDEX_NAMES)?;
    Ok(())
}

/// Replays `Alter(table)`, as the module's documentation gives it, and returns whether
/// it built an index.
fn replay_alter<S: BlockStore>(
    merge: &mut Merge<'_, S>,
    function: &Tables,
    budget: &mut Budget,
    table: u32,
) -> Result<bool, Stop> {
    take_schema_count(merge)?;
    // The count is as in the base, so the head's schema is the base's.
    let old = catalog::schema(&merge.base(), table)?;
    let new = catalog::schema(&merge.proposal(), table)?;
    let (Some(old), Some(new)) = (old, new) else {
        return Err(unreadable());
    };
    if !new.follows_from(&old) {
        return Err(unreadable());
    }
    merge.take(schema_key(table))?;
    for index in &old.indexes {
        if !new.indexes.iter().any(|i| i.id == index.id) {
            merge.put(index_key(table, index.id), &[])?;
        }
    }
    let added: Vec<u16> = new
        .indexes
        .iter()
        .filter(|i| i.id >= old.next_index)
        .map(|i| i.id)
        .collect();
    if added.is_empty() {
        return Ok(false);
    }
    // Each new index ready to use: a collation the function lacks is a violation with
    // no detail, as it would be at the table's next row merge.
    let indexes = added
        .iter()
        .map(|&id| {
            let stored = new
                .indexes
                .iter()
                .find(|i| i.id == id)
                .expect("listed above");
            Ix::of(table, &new, stored, &function.collations).map_err(engine::Error::from)
        })
        .collect::<Result<Vec<_>, _>>()?;
    // The proposal's index is in the order of the base's rows: right as it is if the
    // head left them alone.
    if merge.unchanged_range(rows_keys(table))? {
        for ix in &indexes {
            merge.take(ix.key())?;
        }
        return Ok(true);
    }
    let changed = budget.changed(merge, function, table)?.clone();
    for ix in &indexes {
        budget.spend(function, ix, changed.len(), table)?;
    }
    for ix in &indexes {
        catch_up(merge, &new, table, ix, &changed)?;
    }
    Ok(true)
}

/// What one merge's catch-ups may spend (`docs/schema-change-plan.md`, section 8):
/// the logs of the entries between are read once, for every table, up to the
/// function's bytes; and each index caught up spends its changed rows over its form's
/// limit, the merge one whole at most, however many indexes and tables it builds.
#[derive(Debug, Default)]
struct Budget {
    /// For each table, the rows the `Row` entries of the entries between and the head
    /// name, or `None` once there are more than any limit; `None` until first read.
    changed: Option<BTreeMap<u32, Option<BTreeSet<u64>>>>,
    /// The work spent, in units of which one row of an index with a prefix costs the
    /// limit without one, and one row of an index without the limit with one: so the
    /// merge may spend the product of the two.
    spent: u128,
}

impl Budget {
    /// Step 1 of the catch-up: the rows of `table` that the entries between and the
    /// head wrote, each once. A serialization failure of the table if the job carried
    /// no roots, the logs are longer than the function reads, or the rows are more than
    /// any limit allows.
    fn changed<S: BlockStore>(
        &mut self,
        merge: &Merge<'_, S>,
        function: &Tables,
        table: u32,
    ) -> Result<&BTreeSet<u64>, Stop> {
        if self.changed.is_none() {
            let Some(between) = merge.between() else {
                return Err(serialization(table, 0));
            };
            let most = function.catch_up.0.max(function.catch_up.1);
            let mut changed: BTreeMap<u32, Option<BTreeSet<u64>>> = BTreeMap::new();
            let mut bytes = 0u64;
            for at in &between {
                bytes = bytes.saturating_add(at.len(LOG)?);
                if bytes > function.catch_up_log_bytes {
                    return Err(serialization(table, 0));
                }
                read_log(at, LOG, |entry: LogEntry| {
                    if let LogEntry::Row { table: t, row, .. } = entry {
                        let rows = changed.entry(t).or_insert_with(|| Some(BTreeSet::new()));
                        if let Some(set) = rows
                            && set.insert(row)
                            && set.len() > most
                        {
                            *rows = None;
                        }
                    }
                    Ok(())
                })?;
            }
            self.changed = Some(changed);
        }
        let changed = self.changed.as_ref().expect("read above");
        match changed.get(&table) {
            Some(Some(rows)) => Ok(rows),
            Some(None) => Err(serialization(table, 0)),
            None => Ok(&EMPTY),
        }
    }

    /// Spends the catch-up of `rows` changed rows in `ix`, or refuses with a
    /// serialization failure of the table if the merge has not that much left.
    fn spend(&mut self, function: &Tables, ix: &Ix, rows: usize, table: u32) -> Result<(), Stop> {
        let (prefixed, plain) = (function.catch_up.0 as u128, function.catch_up.1 as u128);
        let each = if ix.prefixed() { plain } else { prefixed };
        let spent = self.spent + rows as u128 * each;
        if spent > prefixed * plain {
            return Err(serialization(table, 0));
        }
        self.spent = spent;
        Ok(())
    }
}

/// No rows.
static EMPTY: BTreeSet<u64> = BTreeSet::new();

/// Steps 2 to 5 of the catch-up of the new index `ix` of `table`, whose schema is
/// `schema`, for the rows `changed`.
fn catch_up<S: BlockStore>(
    merge: &mut Merge<'_, S>,
    schema: &Schema,
    table: u32,
    ix: &Ix,
    changed: &BTreeSet<u64>,
) -> Result<(), Stop> {
    let shape = schema.shape(table);
    // 2. Each changed row's key as the build saw it and as the merged tree has it.
    let mut out = Vec::new();
    let mut put = Vec::new();
    for &row in changed {
        let before = {
            let proposal = merge.proposal();
            key_in(&proposal, &shape, ix, row)?
        };
        let after = key_in(&*merge, &shape, ix, row).map_err(|err| match Error::of(&err) {
            // A value another commit stored that no index holds: the build, run again on the
            // head, is refused for it.
            Some(Error::TooLongToIndex { .. }) => serialization(table, row),
            _ => err.into(),
        })?;
        if before == after {
            continue;
        }
        if let Some(key) = before {
            out.push((row, key));
        }
        if let Some(key) = after {
            put.push((row, key));
        }
    }
    // 3. Each slot to take out, found in the proposal, where the index and the rows
    // agree. A changed row has other values on the merged tree, where the search could
    // miss it.
    let mut positions = Vec::with_capacity(out.len());
    {
        let proposal = merge.proposal();
        for (row, key) in &out {
            match ix.position_of(&proposal, &shape, *row, key)? {
                Some(at) => positions.push(at),
                // The build left out a row its tree had.
                None => return Err(unreadable()),
            }
        }
    }
    // 4. The record, and the slots removed by position, the highest first, so that
    // each removal leaves the positions below it as they were.
    merge.take(ix.key())?;
    positions.sort_unstable();
    for &at in positions.iter().rev() {
        ix.remove_at(merge, at)?;
    }
    // 5. Each row put in with the merged tree's key. Every slot left is a row the head
    // did not change or one already put in, so the index and the rows agree. No cache
    // of probed rows: a changed row has other values here than in the proposal.
    for (row, key) in &put {
        if ix.holder(&*merge, &shape, key, Some(*row))?.is_some() {
            return Err(constraint(table, ix.id, *row));
        }
        ix.put_in(merge, &shape, *row, key)?;
    }
    Ok(())
}

/// The key of `row` in `ix`, each large value read from `s`, or `None` if `s` has no
/// such row.
fn key_in<S: Snapshot>(
    s: &S,
    shape: &Shape,
    ix: &Ix,
    row: u64,
) -> Result<Option<Vec<Value>>, engine::Error> {
    let Some(stored) = shape.get(s, row)? else {
        return Ok(None);
    };
    ix.positions()
        .map(|p| match &stored.cells[p] {
            Cell::Value(value) => Ok(value.clone()),
            Cell::Large => shape.load_key(s, row, p),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Merges one table's rows: by the whole-table path if the head left every chunk of them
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
    let whole = function.whole_table && merge.unchanged_range(rows_keys(table))?;
    #[cfg(test)]
    if let Some(paths) = &function.paths {
        let path = if whole { &paths.whole } else { &paths.passes };
        path.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if !whole {
        let probes = function.probe_cache.then(|| Arc::new(Probes::default()));
        let indexes = Ix::all(table, &schema, &function.collations)
            .map_err(engine::Error::from)?
            .into_iter()
            .map(|ix| ix.with_probes(probes.clone()))
            .collect::<Vec<_>>();
        return replay_rows(
            merge,
            &schema.shape(table).cutting_at(function.chunk_max),
            &indexes,
            probes.as_deref(),
            rows,
        );
    }
    // Every change to a row writes its entry again, and an index or a large value
    // changes only with a row of its table: so the head left them all as in the base.
    merge.take_range(rows_keys(table))?;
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
) -> Result<Vec<Option<Vec<Value>>>, engine::Error> {
    indexes
        .iter()
        .map(|ix| {
            let Some(stored) = stored else {
                return Ok(None);
            };
            ix.positions()
                .map(|p| match &stored.cells[p] {
                    Cell::Value(value) => Ok(value.clone()),
                    Cell::Large => shape.load_key(s, row, p),
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some)
        })
        .collect()
}
