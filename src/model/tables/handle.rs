//! The handle: [`Db`], [`Tx`] and [`View`], the log's entries, the commit and its
//! coverage check.
//!
//! **The log** is written at commit from what the transaction kept in memory, in this
//! order: each `Create`, in the order made; each `Drop`; an `Alter` for each table of
//! the base the transaction changed the schema of and did not drop, in table id order;
//! a `Stats` for each table it analysed and did not drop, in table id order; then for
//! each table with a row entry, in table id order, a `Table` assertion, its
//! `Row` entries in row id order and its `Large` entries. A lease commit's log holds one
//! `Lease`. Entries:
//!
//! | Entry | Bytes |
//! | --- | --- |
//! | `Lease` | `[0][table u32][n u64]` |
//! | `Create` | `[1][table u32][name]` |
//! | `Drop` | `[2][table u32][name]` |
//! | `Table` | `[3][table u32]` |
//! | `Row` | `[4][table u32][row u64][seen u32]`, `seen` 0 for a row the transaction inserted |
//! | `Large` | `[5][table u32][column u16][row u64]` |
//! | `Alter` | `[6][table u32]` |
//! | `Stats` | `[7][table u32]` |
//!
//! The numbers are big-endian, and a name is its UTF-8 bytes to the entry's end.
//!
//! **Coverage.** Off the head, the merge handles only the keys the log names. So
//! before it commits, the handle works out the keys its log covers, and refuses
//! ([`Error::Uncovered`]) if the transaction edited any other.
//!
//! **Changes of schema** (`docs/schema-change-plan.md`). The first in a transaction adds
//! 1 to the schema count ([`SCHEMA_CHANGES`]): `create_table`, `load_table`,
//! `drop_table`, and the four calls that alter a table, each of which writes the
//! table's schema and returns its new handle. A table of the base gets one `Alter`
//! entry however many calls changed it; the merge finds what changed by comparing the
//! schemas. A table the transaction created needs none: `Create` takes its schema as it
//! ends.
//!
//! **Index names** are unique in the partition: the record at [`INDEX_NAMES`] has each
//! index's name and its table's id. `create_table`, `load_table` and `create_index`
//! refuse a name it has, before any edit, and add theirs; `drop_index` removes one, and
//! `drop_table` the table's, which it reads from the table's schema. Only a change of
//! schema writes it, so `Create`, `Drop` and `Alter` cover it.
//!
//! **Statistics** (`docs/sql-statistics-plan.md`): [`Tx::analyze`] alone writes a
//! table's statistics record, and the commit carries a `Stats` entry for it, which
//! covers that key alone. No write of rows touches it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::ops::{Bound, RangeInclusive};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::index::{IndexEntries, IndexRows, Ix, Probes};
use super::lease::{self, Cache, LEASE_IDS};
use super::schema::{Collations, Column, Index, Schema, TableDef};
use super::stats::{self, Statistics};
use super::store::{self, DEFAULT_CHUNK_MAX, NO_LARGE, Shape, Stored};
use super::value::{Cell, StoredAt, StoredBlob};
use super::{
    CATALOG, Chosen, Error, INDEX_NAMES, KIND, LOG, MAX_INDEXED, SCHEMA_CHANGES, STAMP, TABLE_IDS,
    Table, Value, catalog, index_key, index_keys, large_key, rows_keys, schema_key, sequence_key,
    stats_key, stored, table_keys,
};

/// The most bytes [`Tx::load_table`] writes in one edit.
const LOAD_PIECE: usize = 1 << 20;
use crate::btree::RecordKey;
use crate::collections::Sequence;
use crate::engine::{
    self, Connector, Head, LocalConnector, Partition, Record, Snapshot, StopFlag, Store, Upload,
};
use crate::model::{Entry, Log};

/// An entry of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LogEntry {
    /// An action: add `n` to the table's row id sequence.
    Lease { table: u32, n: u64 },
    /// An action: the table was created.
    Create { table: u32, name: String },
    /// An action: the table was dropped.
    Drop { table: u32, name: String },
    /// An assertion: the table's schema is as the transaction saw it.
    Table { table: u32 },
    /// An action: the row becomes what the proposal has, or goes. `seen` is the
    /// version the transaction read, `None` for a row it inserted.
    Row {
        table: u32,
        row: u64,
        seen: Option<u32>,
    },
    /// An action: the large value's record becomes what the proposal has.
    Large { table: u32, column: u16, row: u64 },
    /// An action: the table's schema becomes what the proposal has, with its indexes.
    Alter { table: u32 },
    /// An action: the table's statistics become what the proposal has, unless the head
    /// changed them or dropped the table.
    Stats { table: u32 },
}

impl Entry for LogEntry {
    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            LogEntry::Lease { table, n } => {
                out.push(0);
                out.extend_from_slice(&table.to_be_bytes());
                out.extend_from_slice(&n.to_be_bytes());
            }
            LogEntry::Create { table, name } | LogEntry::Drop { table, name } => {
                out.push(if matches!(self, LogEntry::Create { .. }) {
                    1
                } else {
                    2
                });
                out.extend_from_slice(&table.to_be_bytes());
                out.extend_from_slice(name.as_bytes());
            }
            LogEntry::Table { table } => {
                out.push(3);
                out.extend_from_slice(&table.to_be_bytes());
            }
            LogEntry::Row { table, row, seen } => {
                out.push(4);
                out.extend_from_slice(&table.to_be_bytes());
                out.extend_from_slice(&row.to_be_bytes());
                out.extend_from_slice(&seen.unwrap_or(0).to_be_bytes());
            }
            LogEntry::Large { table, column, row } => {
                out.push(5);
                out.extend_from_slice(&table.to_be_bytes());
                out.extend_from_slice(&column.to_be_bytes());
                out.extend_from_slice(&row.to_be_bytes());
            }
            LogEntry::Alter { table } => {
                out.push(6);
                out.extend_from_slice(&table.to_be_bytes());
            }
            LogEntry::Stats { table } => {
                out.push(7);
                out.extend_from_slice(&table.to_be_bytes());
            }
        }
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (&kind, rest) = bytes.split_first()?;
        let table = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
        let rest = &rest[4..];
        let u64_at = |at: usize| -> Option<u64> {
            Some(u64::from_be_bytes(rest.get(at..at + 8)?.try_into().ok()?))
        };
        let exact = |len: usize| rest.len() == len;
        Some(match kind {
            0 if exact(8) => LogEntry::Lease {
                table,
                n: u64_at(0)?,
            },
            1 | 2 => {
                let name = String::from_utf8(rest.to_vec()).ok()?;
                if kind == 1 {
                    LogEntry::Create { table, name }
                } else {
                    LogEntry::Drop { table, name }
                }
            }
            3 if exact(0) => LogEntry::Table { table },
            4 if exact(12) => {
                let seen = u32::from_be_bytes(rest[8..12].try_into().ok()?);
                LogEntry::Row {
                    table,
                    row: u64_at(0)?,
                    seen: (seen != 0).then_some(seen),
                }
            }
            5 if exact(10) => LogEntry::Large {
                table,
                column: u16::from_be_bytes(rest[..2].try_into().ok()?),
                row: u64::from_be_bytes(rest[2..10].try_into().ok()?),
            },
            6 if exact(0) => LogEntry::Alter { table },
            7 if exact(0) => LogEntry::Stats { table },
            _ => return None,
        })
    }
}

/// The keys a log covers: some one by one, and whole ranges: a dropped table's keys, a
/// table's indexes, and the chunks of a table with a row's entry.
#[derive(Debug, Default)]
pub(crate) struct Covered {
    keys: BTreeSet<RecordKey>,
    ranges: Vec<RangeInclusive<RecordKey>>,
}

impl Covered {
    /// The keys `entries` cover, with the stamp and the log, which every commit writes.
    pub(crate) fn of(entries: &[LogEntry]) -> Self {
        let mut covered = Covered::default();
        covered.keys.extend([STAMP, LOG]);
        // The tables with a row's entry: one range each, however many rows it has.
        let mut rows = BTreeSet::new();
        for entry in entries {
            match *entry {
                LogEntry::Lease { table, .. } => {
                    covered.keys.insert(sequence_key(table));
                }
                LogEntry::Create { table, .. } => {
                    covered.keys.extend([
                        CATALOG,
                        TABLE_IDS,
                        SCHEMA_CHANGES,
                        INDEX_NAMES,
                        schema_key(table),
                        sequence_key(table),
                    ]);
                }
                LogEntry::Drop { table, .. } => {
                    covered
                        .keys
                        .extend([CATALOG, TABLE_IDS, SCHEMA_CHANGES, INDEX_NAMES]);
                    covered.ranges.push(table_keys(table));
                }
                // The schema, and the indexes it adds and drops, with their names.
                LogEntry::Alter { table } => {
                    covered
                        .keys
                        .extend([SCHEMA_CHANGES, INDEX_NAMES, schema_key(table)]);
                    covered.ranges.push(index_keys(table));
                }
                // Each table with row entries has one: its rows change the table's
                // indexes.
                LogEntry::Table { table } => {
                    covered.ranges.push(index_keys(table));
                }
                LogEntry::Row { table, .. } => {
                    if rows.insert(table) {
                        covered.ranges.push(rows_keys(table));
                    }
                }
                LogEntry::Large { table, column, row } => {
                    covered.keys.insert(large_key(table, column, row));
                }
                LogEntry::Stats { table } => {
                    covered.keys.insert(stats_key(table));
                }
            }
        }
        covered
    }

    pub(crate) fn contains(&self, key: RecordKey) -> bool {
        self.keys.contains(&key) || self.ranges.iter().any(|range| range.contains(&key))
    }
}

/// The schemas a transaction or a view has checked against its tree, by table id, so
/// that the first call on a table reads its schema record and the rest compare
/// pointers. Every call that reads or writes a table checks its handle here.
#[derive(Debug, Default)]
struct Checked(Mutex<HashMap<u32, Arc<Schema>>>);

impl Checked {
    fn lock(&self) -> MutexGuard<'_, HashMap<u32, Arc<Schema>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Refuses a handle whose table is not in `s` ([`Error::NoTable`]), or is there
    /// with another schema ([`Error::TableChanged`]).
    fn check<S: Snapshot>(&self, s: &S, table: &Table) -> Result<(), engine::Error> {
        let mut checked = self.lock();
        if let Some(schema) = checked.get(&table.id) {
            if !Arc::ptr_eq(schema, &table.schema) && **schema != *table.schema {
                return Err(Error::TableChanged(table.name().to_string()).into());
            }
            return Ok(());
        }
        match catalog::schema(s, table.id)? {
            None => return Err(Error::NoTable(table.name().to_string()).into()),
            Some(schema) if schema != *table.schema => {
                return Err(Error::TableChanged(table.name().to_string()).into());
            }
            Some(_) => {}
        }
        checked.insert(table.id, Arc::clone(&table.schema));
        Ok(())
    }

    /// The table's schema is `schema` from now on: the transaction made or changed it.
    fn set(&self, table: u32, schema: Arc<Schema>) {
        self.lock().insert(table, schema);
    }

    /// The table is gone: the transaction dropped it.
    fn remove(&self, table: u32) {
        self.lock().remove(&table);
    }
}

/// Refuses a partition of another type.
fn check_type<C: Connector>(partition: &Partition<C>) -> Result<(), engine::Error> {
    if partition.kind() != KIND {
        return Err(Error::WrongType(partition.kind().to_string()).into());
    }
    Ok(())
}

/// The handle on one `tables` partition. Cheap to clone; clones share the cache of
/// leased row ids.
pub struct Db<C: Connector = LocalConnector> {
    partition: Partition<C>,
    shared: Arc<Shared>,
    lease_size: u64,
    probe_cache: bool,
    /// The most bytes of a chunk of rows its transactions leave with more than one row.
    chunk_max: usize,
}

struct Shared {
    collations: Collations,
    cache: Cache,
}

impl<C: Connector> Clone for Db<C> {
    fn clone(&self) -> Self {
        Self {
            partition: self.partition.clone(),
            shared: Arc::clone(&self.shared),
            lease_size: self.lease_size,
            probe_cache: self.probe_cache,
            chunk_max: self.chunk_max,
        }
    }
}

impl<C: Connector> fmt::Debug for Db<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("tables::Db")
            .field("partition", &self.partition)
            .field("collations", &self.shared.collations)
            .finish_non_exhaustive()
    }
}

impl<C: Connector> Db<C> {
    /// A handle with the library's collations. Refuses a partition of another type
    /// ([`Error::WrongType`]).
    pub fn new(partition: &Partition<C>) -> Result<Self, engine::Error> {
        Self::with_collations(partition, Collations::new())
    }

    /// A handle with the collations `collations`, which must be those the partition
    /// servers registered the type with.
    pub fn with_collations(
        partition: &Partition<C>,
        collations: Collations,
    ) -> Result<Self, engine::Error> {
        check_type(partition)?;
        Ok(Self {
            partition: partition.clone(),
            shared: Arc::new(Shared {
                collations,
                cache: Cache::default(),
            }),
            lease_size: LEASE_IDS,
            probe_cache: false,
            chunk_max: DEFAULT_CHUNK_MAX,
        })
    }

    /// The same handle, whose transactions and views keep a cache of the rows their
    /// index searches read, or not (the default). Each transaction or view has a cache
    /// of its own, of up to 4,096 rows; a transaction forgets a row when it writes it.
    pub fn with_probe_cache(self, on: bool) -> Self {
        Self {
            probe_cache: on,
            ..self
        }
    }

    /// A new cache of probed rows, if this handle keeps them.
    fn probes(&self) -> Option<Arc<Probes>> {
        self.probe_cache.then(|| Arc::new(Probes::default()))
    }

    /// The same handle, leasing `n` ids at a time, for the tests.
    #[cfg(test)]
    pub(crate) fn with_lease_size(self, n: u64) -> Self {
        Self {
            lease_size: n.max(1),
            ..self
        }
    }

    /// The same handle, whose transactions cut a chunk of rows of more than `bytes`, for the
    /// tests: `CHUNK_MAX`, outside them the limit there is, where a test is to have it.
    #[cfg(test)]
    pub(crate) fn with_chunk_max(self, bytes: usize) -> Self {
        Self {
            chunk_max: bytes,
            ..self
        }
    }

    pub fn partition(&self) -> &Partition<C> {
        &self.partition
    }

    pub fn collations(&self) -> &Collations {
        &self.shared.collations
    }

    /// A BLOB to be stored with no transaction open, and none of it held in memory. What it
    /// finishes as is a value ([`Value::upload`]) of any number of rows, for any transaction of
    /// this partition.
    pub fn upload(&self) -> Upload<C> {
        self.partition.upload()
    }

    /// A transaction on the head.
    pub fn begin(&self) -> Result<Tx<C>, engine::Error> {
        Ok(Tx {
            reads: Reads::new(),
            referring: AtomicBool::new(false),
            rewritten: BTreeMap::new(),
            db: self.clone(),
            tx: self.partition.begin()?,
            created: Vec::new(),
            dropped: Vec::new(),
            altered: BTreeSet::new(),
            built: BTreeMap::new(),
            schema_changed: false,
            analysed: BTreeSet::new(),
            opened: Checked::default(),
            touched: BTreeMap::new(),
            large: BTreeSet::new(),
            interrupted: false,
            probes: self.probes(),
            #[cfg(test)]
            forget: None,
            #[cfg(test)]
            forget_large: false,
            #[cfg(test)]
            forget_alter: false,
            #[cfg(test)]
            forget_stats: false,
        })
    }

    /// A view at the head.
    pub fn view(&self) -> Result<View<C>, engine::Error> {
        Ok(View {
            view: self.partition.view()?,
            shared: Arc::clone(&self.shared),
            probes: self.probes(),
            checked: Checked::default(),
            reads: Reads::new(),
        })
    }

    /// A view at the committed entry `index`.
    pub fn view_at(&self, index: u64) -> Result<View<C>, engine::Error> {
        Ok(View {
            view: self.partition.view_at(index)?,
            shared: Arc::clone(&self.shared),
            probes: self.probes(),
            checked: Checked::default(),
            reads: Reads::new(),
        })
    }

    /// Leases `n` row ids of `table` into the cache now, in a commit of its own, so that
    /// a transaction's inserts take ids without a lease of their own, which would move
    /// the head under it. The table must be on the head.
    pub fn reserve_ids(&self, table: &Table, n: u64) -> Result<(), engine::Error> {
        lease::lease(&self.partition, &self.shared.cache, table, n)
    }

    /// The next `n` row ids of `table`. When the cache runs out, a lease of the larger
    /// of the lease size and the ids still lacking fills it, so the call makes one
    /// lease commit at most, unless another user of the cache takes ids meanwhile. If a
    /// lease fails, the ids taken so far go back to the cache: a failed call takes none.
    fn take_ids(&self, table: &Table, n: usize) -> Result<Vec<u64>, engine::Error> {
        let cache = &self.shared.cache;
        let mut ids = Vec::with_capacity(n);
        while ids.len() < n {
            match cache.take(table.id) {
                Some(id) => ids.push(id),
                None => {
                    let lacking = (n - ids.len()) as u64;
                    let size = self.lease_size.max(lacking);
                    if let Err(err) = lease::lease(&self.partition, cache, table, size) {
                        cache.give_back(table.id, &ids);
                        return Err(err);
                    }
                }
            }
        }
        Ok(ids)
    }

    /// The cache, for the tests.
    #[cfg(test)]
    pub(crate) fn cache(&self) -> &Cache {
        &self.shared.cache
    }
}

/// How a transaction's or a view's reads take large values, and which references are its own.
#[derive(Debug, Clone, Copy)]
struct Reads {
    /// The transaction's or the view's number.
    reader: u64,
    /// How many calls have written rows since its first reference.
    writes: u64,
    /// The longest large value read whole.
    most: u64,
}

impl Reads {
    fn new() -> Self {
        static READERS: AtomicU64 = AtomicU64::new(0);
        Self {
            reader: READERS.fetch_add(1, Ordering::Relaxed),
            writes: 0,
            most: u64::MAX,
        }
    }
}

/// A transaction of the table model: a tree transaction whose every edit is made by a
/// call of this handle, so that its log covers it. Dropping it discards it.
///
/// **A call that fails part way through its edits ends the transaction**
/// ([`is_ended`](Self::is_ended)): it may hold part of the call, so every later call on it,
/// its commit among them, is refused ([`Error::Interrupted`]). A block that cannot be read
/// is one cause, and a flag set by another thread ([`stoppable`](Self::stoppable)) another.
/// A call refused, or stopped, before its first edit changes nothing, and the transaction
/// goes on.
pub struct Tx<C: Connector = LocalConnector> {
    db: Db<C>,
    tx: engine::Tx<C>,
    reads: Reads,
    /// Whether a read has given a reference: from then on the rows written are noted.
    referring: AtomicBool,
    /// The rows written since the first reference, each with the count of such calls then.
    rewritten: BTreeMap<(u32, u64), u64>,
    /// The tables created, in the order made.
    created: Vec<(u32, String)>,
    /// The tables dropped, in the order dropped.
    dropped: Vec<(u32, String)>,
    /// The tables of the base whose schema this transaction changed.
    altered: BTreeSet<u32>,
    /// The tables of the base this transaction built an index on, with the ids of the
    /// indexes built and not dropped again: it writes no rows of them.
    built: BTreeMap<u32, BTreeSet<u16>>,
    /// Whether this transaction has added 1 to the schema count.
    schema_changed: bool,
    /// The tables this transaction analysed, created ones among them, and did not drop.
    analysed: BTreeSet<u32>,
    /// The tables whose schema this transaction has checked against its tree, by id.
    opened: Checked,
    /// Each row touched, with the version the transaction read (`None` if it inserted
    /// the row).
    touched: BTreeMap<(u32, u64), Option<u32>>,
    /// Each large value's record written or removed: table, column, row.
    large: BTreeSet<(u32, u16, u64)>,
    /// Whether a call failed part way through its edits: every later call is refused.
    interrupted: bool,
    /// The cache of probed rows, if the handle keeps one.
    probes: Option<Arc<Probes>>,
    /// A row whose entry the log leaves out, for the coverage test.
    #[cfg(test)]
    forget: Option<(u32, u64)>,
    /// Whether the log leaves out every `Large` entry, for the coverage test.
    #[cfg(test)]
    forget_large: bool,
    /// Whether the log leaves out every `Alter` entry, for the coverage test.
    #[cfg(test)]
    forget_alter: bool,
    /// Whether the log leaves out every `Stats` entry, for the coverage test.
    #[cfg(test)]
    forget_stats: bool,
}

impl<C: Connector> Tx<C> {
    /// The entry the transaction started from.
    pub fn base(&self) -> Head {
        self.tx.base()
    }

    pub fn db(&self) -> &Db<C> {
        &self.db
    }

    /// Runs `f` on the transaction, whose reads and edits `flag` stops, from any thread,
    /// while `f` runs (`docs/sql-stop-plan.md`): once it is set, the call in hand fails
    /// with [`BTreeError::Stopped`](engine::BTreeError::Stopped). A write stopped before its
    /// first edit changed nothing and took no row id; one stopped after it has ended the
    /// transaction ([`is_ended`](Self::is_ended)). A lease of row ids is not stopped once it
    /// is begun, nor is a commit.
    pub fn stoppable<T>(&mut self, flag: &StopFlag, f: impl FnOnce(&mut Self) -> T) -> T {
        let around = self.tx.stop_flag().cloned();
        self.tx.set_stop(Some(flag.clone()));
        let result = f(self);
        self.tx.set_stop(around);
        result
    }

    /// The flag that stops the transaction, inside [`stoppable`](Self::stoppable).
    pub fn stop_flag(&self) -> Option<&StopFlag> {
        self.tx.stop_flag()
    }

    /// Whether a call failed, or was stopped, part way through its edits: every later call
    /// is refused ([`Error::Interrupted`]), and the transaction is to be dropped.
    pub fn is_ended(&self) -> bool {
        self.interrupted
    }

    /// Has reads refuse a large value longer than `most` bytes ([`Error::ValueTooLong`]), from its
    /// length alone, in place of loading it. They load any, if not asked otherwise.
    pub fn set_most_loaded(&mut self, most: u64) {
        self.reads.most = most;
    }

    /// Refuses a transaction that has ended ([`is_ended`](Self::is_ended)). Every read and
    /// write asks it: those given a [`Table`] through `open`.
    fn alive(&self) -> Result<(), engine::Error> {
        match self.interrupted {
            true => Err(Error::Interrupted.into()),
            false => Ok(()),
        }
    }

    /// Creates a table, and returns its handle. Refused if the name exists
    /// ([`Error::TableExists`]), an index's name is one any table's index has
    /// ([`Error::IndexExists`]), or the definition is not one
    /// ([`Error::BadDefinition`], [`Error::DuplicateColumn`], [`Error::NoCollation`]).
    pub fn create_table(&mut self, def: &TableDef<'_>) -> Result<Table, engine::Error> {
        self.alive()?;
        let schema = Schema::define(def, &self.db.shared.collations)?;
        if catalog::TABLES.lookup(&self.tx, def.name)?.is_some() {
            return Err(Error::TableExists(def.name.to_string()).into());
        }
        catalog::check_index_names(&self.tx, def.indexes.iter().map(Index::name))?;
        let first = !self.schema_changed;
        let id = self.steps(|tx| {
            let id = catalog::create(tx, &schema)?;
            count_schema_change(tx, first)?;
            Ok(id)
        })?;
        self.schema_changed = true;
        let schema = Arc::new(schema);
        self.created.push((id, def.name.to_string()));
        self.opened.set(id, Arc::clone(&schema));
        Ok(Table { id, schema })
    }

    /// Creates a table and fills it with `rows`, given ids from 1 in order, and returns
    /// its handle: the records that creating the table and inserting each row would
    /// build, written whole, with no search, and the same log. For loading a new table
    /// in bulk, such as the load tool's (inserts one by one into indexes that read rows
    /// cost a read of a row at each comparison). The rows and the index
    /// keys are held in memory until the call ends.
    ///
    /// Everything is checked before anything is edited, and refused as
    /// [`create_table`](Self::create_table) and [`insert`](Self::insert) refuse: a key
    /// a unique index would hold twice is [`Error::Duplicate`], naming the first row.
    pub fn load_table(
        &mut self,
        def: &TableDef<'_>,
        rows: impl IntoIterator<Item = Vec<Value>>,
    ) -> Result<Table, engine::Error> {
        self.alive()?;
        let collations = &self.db.shared.collations;
        let schema = Schema::define(def, collations)?;
        if catalog::TABLES.lookup(&self.tx, def.name)?.is_some() {
            return Err(Error::TableExists(def.name.to_string()).into());
        }
        catalog::check_index_names(&self.tx, def.indexes.iter().map(Index::name))?;
        // The table's id is given out by the first edit; nothing below depends on it.
        let shape = schema.shape(0).cutting_at(self.db.chunk_max);
        let indexes = Ix::all(0, &schema, collations)?;
        let storable = Storable::of(&schema, &self.tx);
        let mut chunks = shape.new_chunks();
        let mut large = Vec::new();
        let mut keys: Vec<Vec<(Vec<Value>, u64)>> = indexes.iter().map(|_| Vec::new()).collect();
        let mut n = 0u64;
        for values in rows {
            n += 1;
            schema.check_row(&values)?;
            let values = schema.expand(&values);
            storable.check(&schema, values.iter().enumerate())?;
            let (entry, went_large) = shape.new_entry(n, &values)?;
            chunks.push(n, &entry);
            large.extend(went_large.into_iter().map(|p| (n, p, values[p].clone())));
            for (ix, keys) in indexes.iter().zip(&mut keys) {
                keys.push((ix.key_of(&values), n));
            }
        }
        let records = indexes
            .iter()
            .zip(keys)
            .map(|(ix, keys)| Ok((ix.id, ix.record_of(keys)?)))
            .collect::<Result<Vec<_>, Error>>()?;
        let first = !self.schema_changed;
        let id = self.steps(|tx| {
            let id = catalog::create(tx, &schema)?;
            count_schema_change(tx, first)?;
            chunks.write(tx, id)?;
            for (row, p, value) in &large {
                put_large(tx, large_key(id, schema.id_of(*p), *row), value)?;
            }
            for (index, record) in &records {
                for piece in record.chunks(LOAD_PIECE) {
                    tx.append(index_key(id, *index), piece)?;
                }
            }
            if n > 0 {
                tx.put(sequence_key(id), &n.to_be_bytes())?;
            }
            Ok(id)
        })?;
        self.schema_changed = true;
        let schema = Arc::new(schema);
        self.created.push((id, def.name.to_string()));
        self.opened.set(id, Arc::clone(&schema));
        self.touched.extend((1..=n).map(|row| ((id, row), None)));
        self.large
            .extend(large.iter().map(|(row, p, _)| (id, schema.id_of(*p), *row)));
        Ok(Table { id, schema })
    }

    /// Drops the table named `name`, with every row and record it has, and its
    /// indexes' names. Refused if there is none ([`Error::NoTable`]).
    pub fn drop_table(&mut self, name: &str) -> Result<(), engine::Error> {
        self.alive()?;
        let Some(id) = catalog::TABLES.lookup(&self.tx, name)? else {
            return Err(Error::NoTable(name.to_string()).into());
        };
        let Some(schema) = catalog::schema(&self.tx, id)? else {
            return Err(Error::malformed(
                schema_key(id),
                "a catalog name without its schema",
            ));
        };
        let first = !self.schema_changed;
        self.steps(|tx| {
            count_schema_change(tx, first)?;
            catalog::TABLES.remove(tx, name)?;
            for index in &schema.indexes {
                catalog::remove_index_name(tx, index.def.name(), id)?;
            }
            let keys: Vec<RecordKey> = tx.keys(table_keys(id)).collect::<Result<_, _>>()?;
            for key in keys {
                tx.put(key, &[])?;
            }
            Ok(())
        })?;
        self.schema_changed = true;
        self.dropped.push((id, name.to_string()));
        self.altered.remove(&id);
        self.analysed.remove(&id);
        self.built.remove(&id);
        self.opened.remove(id);
        if let Some(probes) = &self.probes {
            probes.forget_table(id);
        }
        // The drop covers every key of the table.
        self.touched.retain(|&(table, _), _| table != id);
        self.large.retain(|&(table, _, _)| table != id);
        Ok(())
    }

    /// Adds `column` to the table, in the next slot, and returns the table's new
    /// handle. `fill` is what the column holds in every row written before it, kept in
    /// the schema and never changed: `Value::Null` gives none, and the column reads NULL
    /// there. It is not a default: an insert still gives a value for every column.
    ///
    /// Refused, changing nothing, for a name a column has ([`Error::DuplicateColumn`]),
    /// a fill value of another type than the column's ([`Error::WrongValue`]), NULL as
    /// the fill value of a NOT NULL column ([`Error::NotNull`]), a TEXT or BLOB fill
    /// value over 255 bytes, no slot left (a table has 4,024 over its life, dropped
    /// columns counted) or a smallest row that no longer fits
    /// ([`Error::BadDefinition`]), and a collation as
    /// [`create_table`](Self::create_table) refuses one. No row is written: each says
    /// how many columns it was written with.
    pub fn add_column(
        &mut self,
        table: &Table,
        column: &Column,
        fill: &Value,
    ) -> Result<Table, engine::Error> {
        self.open(table)?;
        let schema = table
            .schema
            .with_column(column, fill, &self.db.shared.collations)?;
        self.alter(table, schema, |_| Ok(()))
    }

    /// Drops the column named `name`, and returns the table's new handle. The column
    /// keeps its place in the stored rows, and its values stay in each row, and its
    /// large values' records with them, until the row is next written: this writes the
    /// schema and nothing of the rows.
    ///
    /// Refused, changing nothing, if there is no such column ([`Error::NoColumn`]), an
    /// index names it ([`Error::ColumnInUse`]; drop the index first), or it is the
    /// table's last column ([`Error::BadDefinition`]).
    pub fn drop_column(&mut self, table: &Table, name: &str) -> Result<Table, engine::Error> {
        self.open(table)?;
        let schema = table.schema.without_column(name)?;
        self.alter(table, schema, |_| Ok(()))
    }

    /// Builds the index `index` from the table's rows, and returns the table's new
    /// handle. The build reads every row of this transaction's tree, holds the keys in
    /// memory and sorts them, so its cost grows with the table; the merge takes the
    /// record whole, and off the head brings it in line with the rows other commits
    /// wrote meanwhile.
    ///
    /// Refused, changing nothing, as [`create_table`](Self::create_table) refuses an
    /// index (a name any table's index has is [`Error::IndexExists`]), for a key a
    /// unique index would hold twice ([`Error::Duplicate`], naming the first row), and,
    /// for a table of the transaction's base, if the transaction has written rows of it
    /// ([`Error::BuildWithRows`]): such a transaction writes no rows of the table,
    /// before the build or after.
    pub fn create_index(&mut self, table: &Table, index: &Index) -> Result<Table, engine::Error> {
        let shape = self.open(table)?;
        catalog::check_index_names(&self.tx, [index.name()])?;
        let collations = &self.db.shared.collations;
        let (schema, id) = table.schema.with_index(index, collations)?;
        let created = self.is_created(table.id);
        if !created
            && self
                .touched
                .range((table.id, 0)..=(table.id, u64::MAX))
                .next()
                .is_some()
        {
            return Err(Error::BuildWithRows(table.name().to_string()).into());
        }
        let stored = schema.index(index.name()).expect("just added");
        let ix = Ix::of(table.id, &schema, stored, collations)?;
        let mut keys = Vec::new();
        for item in shape.scan(&self.tx, 0)? {
            let (row, stored) = item?;
            keys.push((key_at(&self.tx, &shape, row, &stored.cells, &ix)?, row));
        }
        let record = ix.record_of(keys)?;
        let key = index_key(table.id, id);
        let table_id = table.id;
        let table = self.alter(table, schema, |tx| {
            catalog::INDEXES.add(tx, index.name(), table_id)?;
            for (i, piece) in record.chunks(LOAD_PIECE).enumerate() {
                if i == 0 {
                    tx.put(key, piece)?;
                } else {
                    tx.append(key, piece)?;
                }
            }
            Ok(())
        })?;
        if !created {
            self.built.entry(table.id).or_default().insert(id);
        }
        Ok(table)
    }

    /// Drops the index named `name`, its record and its name, and returns the table's
    /// new handle. Refused, changing nothing, if there is none ([`Error::NoIndex`]).
    pub fn drop_index(&mut self, table: &Table, name: &str) -> Result<Table, engine::Error> {
        self.open(table)?;
        let (schema, id) = table.schema.without_index(name)?;
        let key = index_key(table.id, id);
        let table_id = table.id;
        let table = self.alter(table, schema, |tx| {
            catalog::remove_index_name(tx, name, table_id)?;
            tx.put(key, &[])
        })?;
        // An index built and dropped again is no build: the merge finds no new index.
        if let Some(ids) = self.built.get_mut(&table.id) {
            ids.remove(&id);
            if ids.is_empty() {
                self.built.remove(&table.id);
            }
        }
        Ok(table)
    }

    /// Writes `schema` as `table`'s, after `edit`, adding 1 to the schema count if this
    /// is the transaction's first change of schema, and returns the new handle. The old
    /// handle is refused from then on ([`Error::TableChanged`]).
    fn alter(
        &mut self,
        table: &Table,
        schema: Schema,
        edit: impl FnOnce(&mut engine::Tx<C>) -> Result<(), engine::Error>,
    ) -> Result<Table, engine::Error> {
        let first = !self.schema_changed;
        let id = table.id;
        let bytes = schema.encode();
        self.steps(|tx| {
            count_schema_change(tx, first)?;
            edit(tx)?;
            tx.put(schema_key(id), &bytes)?;
            Ok(())
        })?;
        self.schema_changed = true;
        let schema = Arc::new(schema);
        self.opened.set(id, Arc::clone(&schema));
        if !self.is_created(id) {
            self.altered.insert(id);
        }
        if let Some(probes) = &self.probes {
            probes.forget_table(id);
        }
        Ok(Table { id, schema })
    }

    /// Refuses a write to a table of the base this transaction built an index on.
    fn check_not_built(&self, table: &Table) -> Result<(), engine::Error> {
        if self.built.contains_key(&table.id) {
            return Err(Error::BuildWithRows(table.name().to_string()).into());
        }
        Ok(())
    }

    /// Analyses the table, and returns what it found: reads every row once, with this
    /// transaction's changes, and writes the table's statistics record, its rows and,
    /// for each index, how many values its first column has, its first two columns
    /// together, and so on, by the index's order (`docs/sql-statistics-plan.md`,
    /// section 4). It writes no row and no index. An index whose collation the handle
    /// lacks gets no entry.
    ///
    /// The analysis holds every row's values in the columns any index names in memory,
    /// large values among them, for the length of the call. The record is as this call
    /// leaves it until the table is analysed again: no insert, update or delete writes
    /// it, and a change of schema leaves it (a new index has no entry until then).
    ///
    /// Refused as a read is ([`Error::NoTable`], [`Error::TableChanged`]). Off the head
    /// the merge takes the record unless the head changed it or dropped the table, and
    /// never refuses over it.
    pub fn analyze(&mut self, table: &Table) -> Result<Statistics, engine::Error> {
        let mut found = self.analyze_all(std::slice::from_ref(table))?;
        Ok(found.pop().expect("one table's statistics"))
    }

    /// [`analyze`](Self::analyze) of each of `tables`, in order: every table is read before
    /// any record is written, so that a call refused or stopped while it reads writes none.
    pub fn analyze_all(&mut self, tables: &[Table]) -> Result<Vec<Statistics>, engine::Error> {
        self.alive()?;
        let mut found = Vec::with_capacity(tables.len());
        let mut records = Vec::with_capacity(tables.len());
        for table in tables {
            let shape = self.open(table)?;
            let (kept, statistics) =
                stats::analyze(&self.tx, table, &shape, &self.db.shared.collations)?;
            records.push((stats_key(table.id), kept.encode()));
            found.push(statistics);
        }
        self.steps(|tx| {
            for (key, bytes) in &records {
                tx.put(*key, bytes)?;
            }
            Ok(())
        })?;
        self.analysed.extend(tables.iter().map(|table| table.id));
        Ok(found)
    }

    /// The table's statistics as the last analysis left them, this transaction's
    /// included; `None` for a table never analysed.
    pub fn statistics(&self, table: &Table) -> Result<Option<Statistics>, engine::Error> {
        self.open(table)?;
        stats::read(&self.tx, table)
    }

    /// The table named `name`.
    pub fn table(&self, name: &str) -> Result<Option<Table>, engine::Error> {
        self.alive()?;
        catalog::table(&self.tx, name)
    }

    /// Every table's name, in byte order.
    pub fn tables(&self) -> Result<Vec<String>, engine::Error> {
        self.alive()?;
        catalog::TABLES.names(&self.tx)
    }

    /// The table that has the index named `name`, in any table of the partition: one
    /// search of the record of index names, then the table's schema record.
    pub fn index_table(&self, name: &str) -> Result<Option<Table>, engine::Error> {
        self.alive()?;
        catalog::index_table(&self.tx, name)
    }

    /// Every index's name, in byte order: one read of the record of index names.
    pub fn index_names(&self) -> Result<Vec<String>, engine::Error> {
        self.alive()?;
        catalog::INDEXES.names(&self.tx)
    }

    /// Inserts a row of `values`, one for each column in order, and returns its id.
    /// Refused, changing nothing, for the wrong number of values
    /// ([`Error::ColumnCount`]), a value of another type than its column's
    /// ([`Error::WrongValue`]), a NULL in a column that is not nullable
    /// ([`Error::NotNull`]), a key a unique index holds for another row
    /// ([`Error::Duplicate`]), or a row too long ([`Error::RowTooLong`]).
    ///
    /// The id comes from the handle's cache, which a lease commit fills when it is
    /// empty; a table created in this transaction takes ids from its own sequence.
    /// [`insert_rows`](Self::insert_rows) of one row does the same.
    pub fn insert(&mut self, table: &Table, values: &[Value]) -> Result<u64, engine::Error> {
        Ok(self.insert_batch(table, &[values])?[0])
    }

    /// Inserts `rows`, each a value for each column in order, and returns their ids, in
    /// order: what [`insert`](Self::insert) does for each row in turn, checked whole
    /// before the first edit.
    ///
    /// Refused, changing nothing, for any row [`insert`](Self::insert) would refuse
    /// ([`Error::ColumnCount`], [`Error::WrongValue`], [`Error::NotNull`],
    /// [`Error::RowTooLong`]); for a key a unique index holds ([`Error::Duplicate`]);
    /// for a key of a unique index two rows of the batch would hold
    /// ([`Error::DuplicateRows`], naming their positions in `rows`); and, after every
    /// other check, for a lease in doubt ([`Error::LeaseInDoubt`]). A table of the base
    /// takes all the batch's ids from the handle's cache after the checks; when the
    /// cache runs out, one lease of the larger of the lease size and the ids still
    /// lacking fills it, so a batch makes one lease commit at most, unless another user
    /// of the cache takes ids meanwhile. A refused batch takes no id, `LeaseInDoubt`
    /// included: the ids it took before the lease go back; nor does one stopped before its
    /// first edit. An empty batch checks the handle and edits nothing.
    pub fn insert_rows(
        &mut self,
        table: &Table,
        rows: &[Vec<Value>],
    ) -> Result<Vec<u64>, engine::Error> {
        self.insert_batch(table, rows)
    }

    /// [`insert_rows`](Self::insert_rows), for rows held any way.
    fn insert_batch<R: AsRef<[Value]>>(
        &mut self,
        table: &Table,
        rows: &[R],
    ) -> Result<Vec<u64>, engine::Error> {
        let shape = self.open(table)?;
        self.check_not_built(table)?;
        let mut news = Vec::with_capacity(rows.len());
        for values in rows {
            let values = values.as_ref();
            table.schema.check_row(values)?;
            news.push(table.schema.expand(values));
        }
        if news.is_empty() {
            return Ok(Vec::new());
        }
        let storable = Storable::of(&table.schema, &self.tx);
        for values in &news {
            storable.check(&table.schema, values.iter().enumerate())?;
        }
        let indexes = self.indexes(table)?;
        for ix in indexes.iter().filter(|ix| ix.is_unique()) {
            let keys: Vec<Vec<Value>> = news.iter().map(|values| ix.key_of(values)).collect();
            let keys: Vec<(usize, &[Value])> = keys
                .iter()
                .enumerate()
                .map(|(i, key)| (i, key.as_slice()))
                .collect();
            check_batch_keys(&self.tx, &shape, ix, &keys, |_| false)?;
        }
        let cells: Vec<Vec<Cell>> = news
            .iter()
            .map(|values| values.iter().cloned().map(Cell::Value).collect())
            .collect();
        // Each row must fit before the sequence is edited: a refusal changes nothing.
        let placed = cells
            .iter()
            .map(|cells| shape.place(1, cells))
            .collect::<Result<Vec<_>, _>>()?;
        let ids = if self.is_created(table.id) {
            None
        } else {
            // A lease is a commit: none is made for an insert already stopped.
            self.tx.check_stop()?;
            Some(self.db.take_ids(table, news.len())?)
        };
        let mut written = Vec::with_capacity(news.len());
        let result = self.steps(|tx| {
            let mut large = Vec::with_capacity(news.len());
            for (i, values) in news.iter().enumerate() {
                let row = match &ids {
                    Some(ids) => ids[i],
                    None => Sequence::at(sequence_key(table.id))
                        .next(tx)
                        .map_err(stored)?,
                };
                written.push(row);
                large.push(put_row(tx, &shape, row, (&cells[i], &placed[i]), None)?);
                for ix in &indexes {
                    ix.put_in(tx, &shape, row, &ix.key_of(values))?;
                }
            }
            Ok(large)
        });
        // Stopped before the first edit: the ids taken go back, for the next insert.
        if let (Err(_), Some(ids), false) = (&result, &ids, self.interrupted) {
            self.db.shared.cache.give_back(table.id, ids);
        }
        self.forget_rows(table, &written);
        for (&row, large) in written.iter().zip(result?) {
            self.touched.insert((table.id, row), None);
            self.note_large(table.id, row, large);
        }
        Ok(written)
    }

    /// Changes the named columns of a row, each to its value; a column named twice
    /// takes the last. Refused, changing nothing, if the table has no such row
    /// ([`Error::NoRow`]) or column ([`Error::NoColumn`]), and as
    /// [`insert`](Self::insert) refuses values. The row's version goes up by one the
    /// first time this transaction changes it. Each index whose values for the row
    /// changed takes the row out, before the row changes, and puts it in again, after.
    /// [`update_rows`](Self::update_rows) of one row does the same.
    pub fn update(
        &mut self,
        table: &Table,
        row: u64,
        changes: &[(&str, Value)],
    ) -> Result<(), engine::Error> {
        let shape = self.open(table)?;
        self.check_not_built(table)?;
        let Some(old) = shape.get(&self.tx, row)? else {
            return Err(Error::NoRow(row).into());
        };
        let mut positions: Vec<usize> = Vec::with_capacity(changes.len());
        let mut values: Vec<Value> = Vec::with_capacity(changes.len());
        for (name, value) in changes {
            let Some(i) = table.schema.position(name) else {
                return Err(Error::NoColumn(name.to_string()).into());
            };
            table.schema.check_value(i, value)?;
            match positions.iter().position(|&p| p == i) {
                Some(j) => values[j] = value.clone(),
                None => {
                    positions.push(i);
                    values.push(value.clone());
                }
            }
        }
        self.update_read(table, &shape, &positions, &[(row, old, &values)])
    }

    /// Changes the columns named `columns` of each row of `rows`: a row's id, and a
    /// value for each of `columns`, in order. What [`update`](Self::update) does for
    /// each row in turn, checked whole before the first edit, with each unique key
    /// checked as the batch leaves the table: rows may shift or swap their keys.
    ///
    /// Refused, changing nothing, for a column the table lacks ([`Error::NoColumn`]) or
    /// named twice ([`Error::DuplicateColumn`]); a row named twice ([`Error::RowTwice`])
    /// or that the table lacks ([`Error::NoRow`]); a row without a value for each of
    /// `columns` ([`Error::ColumnCount`]); a value [`update`](Self::update) would refuse
    /// ([`Error::WrongValue`], [`Error::NotNull`]); a new key of a unique index that a
    /// row keeping its key holds ([`Error::Duplicate`]), or that two rows of the batch
    /// would take ([`Error::DuplicateRows`], naming their positions in `rows`); a row
    /// at its last version ([`Error::LastVersion`]) or too long ([`Error::RowTooLong`]).
    /// An empty batch checks the handle and the columns, and edits nothing.
    pub fn update_rows(
        &mut self,
        table: &Table,
        columns: &[&str],
        rows: &[(u64, Vec<Value>)],
    ) -> Result<(), engine::Error> {
        let shape = self.open(table)?;
        self.check_not_built(table)?;
        let mut positions = Vec::with_capacity(columns.len());
        for name in columns {
            let Some(i) = table.schema.position(name) else {
                return Err(Error::NoColumn(name.to_string()).into());
            };
            if positions.contains(&i) {
                return Err(Error::DuplicateColumn(name.to_string()).into());
            }
            positions.push(i);
        }
        check_rows_once(rows.iter().map(|(row, _)| *row))?;
        let mut read = Vec::with_capacity(rows.len());
        for (row, values) in rows {
            let Some(old) = shape.get(&self.tx, *row)? else {
                return Err(Error::NoRow(*row).into());
            };
            if values.len() != positions.len() {
                return Err(Error::ColumnCount {
                    given: values.len(),
                    expected: positions.len(),
                }
                .into());
            }
            for (&p, value) in positions.iter().zip(values) {
                table.schema.check_value(p, value)?;
            }
            read.push((*row, old, values.as_slice()));
        }
        if read.is_empty() {
            return Ok(());
        }
        self.update_read(table, &shape, &positions, &read)
    }

    /// The rest of an update of `rows`, each read and its values checked: each row's id,
    /// as stored, and its new values for the slots `positions`. The unique keys, the
    /// versions and the rows' placement are checked, then the edits made in three
    /// stages: every moved row taken out of each index it moves in, while the rows
    /// record holds the old values; every row written; every moved row put in.
    fn update_read(
        &mut self,
        table: &Table,
        shape: &Shape,
        positions: &[usize],
        rows: &[(u64, Stored, &[Value])],
    ) -> Result<(), engine::Error> {
        let storable = Storable::of(&table.schema, &self.tx);
        for (_, _, values) in rows {
            let given = positions.iter().copied().zip(*values);
            storable.check(&table.schema, given)?;
        }
        let mut changed = vec![false; table.schema.slots.len()];
        for &p in positions {
            changed[p] = true;
        }
        let news: Vec<Vec<Cell>> = rows
            .iter()
            .map(|(_, old, values)| {
                let mut cells = old.cells.clone();
                // A dropped column's value goes when the row is written again, and its
                // large value's record with it.
                for (cell, slot) in cells.iter_mut().zip(&table.schema.slots) {
                    if slot.dropped {
                        *cell = Cell::Value(Value::Null);
                    }
                }
                for (&p, value) in positions.iter().zip(*values) {
                    cells[p] = Cell::Value(value.clone());
                }
                cells
            })
            .collect();
        // The indexes some row moves in, each with its moved rows: a position in
        // `rows`, the old key and the new.
        type Moves = Vec<(usize, Vec<Value>, Vec<Value>)>;
        let mut moved: Vec<(Ix, Moves)> = Vec::new();
        for ix in self.indexes(table)? {
            if !ix.positions().any(|p| changed[p]) {
                continue;
            }
            let mut moves = Vec::new();
            for (i, ((row, old, _), cells)) in rows.iter().zip(&news).enumerate() {
                let before = key_at(&self.tx, shape, *row, &old.cells, &ix)?;
                let after = key_at(&self.tx, shape, *row, cells, &ix)?;
                if before != after {
                    moves.push((i, before, after));
                }
            }
            if !moves.is_empty() {
                moved.push((ix, moves));
            }
        }
        for (ix, moves) in &moved {
            if !ix.is_unique() {
                continue;
            }
            // A row moved in this index leaves its old key.
            let leaving: HashSet<u64> = moves.iter().map(|(i, _, _)| rows[*i].0).collect();
            let keys: Vec<(usize, &[Value])> = moves
                .iter()
                .map(|(i, _, after)| (*i, after.as_slice()))
                .collect();
            check_batch_keys(&self.tx, shape, ix, &keys, |row| leaving.contains(&row))?;
        }
        let mut placed = Vec::with_capacity(rows.len());
        for ((row, old, _), cells) in rows.iter().zip(&news) {
            let version = if self.touched.contains_key(&(table.id, *row)) {
                old.version
            } else {
                old.version.checked_add(1).ok_or(Error::LastVersion(*row))?
            };
            // The row must fit before any index is edited: a refusal changes nothing.
            placed.push(shape.place(version, cells)?);
        }
        let ids: Vec<u64> = rows.iter().map(|(row, _, _)| *row).collect();
        self.forget_rows(table, &ids);
        let probes = self.probes.clone();
        let result = self.steps(|tx| {
            for (ix, moves) in &moved {
                for (i, before, _) in moves {
                    ix.take_out(tx, shape, ids[*i], before)?;
                }
            }
            // The searches above read the old values of rows of the batch, which are
            // written next: the searches below must read them again.
            forget_in(&probes, table, &ids);
            let mut large = Vec::with_capacity(rows.len());
            for (((row, old, _), cells), placed) in rows.iter().zip(&news).zip(&placed) {
                large.push(put_row(tx, shape, *row, (cells, placed), Some(old))?);
            }
            for (ix, moves) in &moved {
                for (i, _, after) in moves {
                    ix.put_in(tx, shape, ids[*i], after)?;
                }
            }
            Ok(large)
        });
        self.forget_rows(table, &ids);
        let result = result?;
        self.note_written(table, &ids);
        for ((row, old, _), large) in rows.iter().zip(result) {
            self.touched
                .entry((table.id, *row))
                .or_insert(Some(old.version));
            self.note_large(table.id, *row, large);
        }
        Ok(())
    }

    /// Deletes a row, and returns whether the table had it. Every index takes the row
    /// out first. [`delete_rows`](Self::delete_rows) of one row the table has does the
    /// same.
    pub fn delete(&mut self, table: &Table, row: u64) -> Result<bool, engine::Error> {
        let shape = self.open(table)?;
        self.check_not_built(table)?;
        let Some(old) = shape.get(&self.tx, row)? else {
            return Ok(false);
        };
        self.delete_read(table, &shape, vec![(row, old)])?;
        Ok(true)
    }

    /// Deletes the rows of these ids: what [`delete`](Self::delete) does for each row
    /// in turn, checked whole before the first edit. Refused, changing nothing, for a
    /// row named twice ([`Error::RowTwice`]) or that the table lacks
    /// ([`Error::NoRow`]). An empty batch checks the handle and edits nothing.
    pub fn delete_rows(&mut self, table: &Table, rows: &[u64]) -> Result<(), engine::Error> {
        let shape = self.open(table)?;
        self.check_not_built(table)?;
        check_rows_once(rows.iter().copied())?;
        let mut read = Vec::with_capacity(rows.len());
        for &row in rows {
            let Some(old) = shape.get(&self.tx, row)? else {
                return Err(Error::NoRow(row).into());
            };
            read.push((row, old));
        }
        if read.is_empty() {
            return Ok(());
        }
        self.delete_read(table, &shape, read)
    }

    /// The rest of a delete of `rows`, each read: each index's key of each row, then,
    /// for each row in turn, the row taken out of every index and removed.
    fn delete_read(
        &mut self,
        table: &Table,
        shape: &Shape,
        rows: Vec<(u64, Stored)>,
    ) -> Result<(), engine::Error> {
        let indexes = self.indexes(table)?;
        let mut keys = Vec::with_capacity(rows.len() * indexes.len());
        for (row, old) in &rows {
            for ix in &indexes {
                keys.push(key_at(&self.tx, shape, *row, &old.cells, ix)?);
            }
        }
        let result = self.steps(|tx| {
            let mut removed = Vec::with_capacity(rows.len());
            for (j, (row, _)) in rows.iter().enumerate() {
                for (k, ix) in indexes.iter().enumerate() {
                    ix.take_out(tx, shape, *row, &keys[j * indexes.len() + k])?;
                }
                let Some(gone) = shape.remove(tx, *row)? else {
                    let key = shape.chunk_of(tx, *row)?;
                    return Err(Error::malformed(key, "a row read and gone"));
                };
                removed.push(gone);
            }
            Ok(removed)
        });
        let ids: Vec<u64> = rows.iter().map(|(row, _)| *row).collect();
        self.forget_rows(table, &ids);
        let result = result?;
        self.note_written(table, &ids);
        for (&row, (old, large)) in ids.iter().zip(result) {
            self.touched
                .entry((table.id, row))
                .or_insert(Some(old.version));
            self.note_large(table.id, row, large);
        }
        Ok(())
    }

    /// The row ids of the index named `index`, in its order, from the first row whose
    /// values are not below `key`, a key of the index's first columns
    /// ([`Error::NoIndex`], and a key refused as a row's values are).
    pub fn index_from(
        &self,
        table: &Table,
        index: &str,
        key: &[Value],
    ) -> Result<IndexRows<'_>, engine::Error> {
        self.index_range(table, index, Bound::Included(key), Bound::Unbounded)
    }

    /// The row ids of the index named `index` between two bounds, in its order. A bound
    /// is a key of the index's first columns: `Included(k)` from a key starts at the
    /// first row holding it and `Excluded(k)` after the last; as the end, `Included(k)`
    /// ends after the last row holding it and `Excluded(k)` before the first.
    pub fn index_range(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexRows<'_>, engine::Error> {
        let shape = self.open(table)?;
        let ix = index_in(&self.db.shared.collations, &self.probes, table, index)?;
        ix.range(&self.tx, &shape, from, to)
    }

    /// The row ids [`index_range`](Self::index_range) gives for the same bounds, last
    /// to first: the index's order reversed, read backward in pieces of up to 4,096
    /// bytes, each the one that ends where the last began.
    pub fn index_range_rev(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexRows<'_>, engine::Error> {
        let shape = self.open(table)?;
        let ix = index_in(&self.db.shared.collations, &self.probes, table, index)?;
        ix.range_rev(&self.tx, &shape, from, to)
    }

    /// How many rows the index named `index` holds: every row of the table.
    pub fn index_len(&self, table: &Table, index: &str) -> Result<u64, engine::Error> {
        self.open(table)?;
        index_in(&self.db.shared.collations, &None, table, index)?.len(&self.tx)
    }

    /// How many rows of the index named `index` lie between two bounds, as
    /// [`index_range`](Self::index_range) reads them: the count of the ids it would
    /// give, refused as it refuses. It makes the same two searches (none for an
    /// `Unbounded` end) and reads no slot between them; a search reads the row of a
    /// slot it compares with where the slot's prefix does not decide.
    pub fn index_count(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<u64, engine::Error> {
        let shape = self.open(table)?;
        let ix = index_in(&self.db.shared.collations, &self.probes, table, index)?;
        ix.count(&self.tx, &shape, from, to)
    }

    /// The row id at `position` in the order of the index named `index`.
    pub fn index_at(
        &self,
        table: &Table,
        index: &str,
        position: u64,
    ) -> Result<Option<u64>, engine::Error> {
        self.open(table)?;
        index_in(&self.db.shared.collations, &None, table, index)?.at(&self.tx, position)
    }

    /// The table's indexes, with the code of their collations and the cache of
    /// probed rows.
    fn indexes(&self, table: &Table) -> Result<Vec<Ix>, engine::Error> {
        Ok(
            Ix::all(table.id, &table.schema, &self.db.shared.collations)?
                .into_iter()
                .map(|ix| ix.with_probes(self.probes.clone()))
                .collect(),
        )
    }

    /// The references to `rows` given so far are refused from here on. A write stopped before its
    /// first edit notes none: it changed nothing.
    fn note_written(&mut self, table: &Table, rows: &[u64]) {
        if *self.referring.get_mut() {
            self.reads.writes += 1;
            let writes = self.reads.writes;
            let noted = rows.iter().map(|&row| ((table.id, row), writes));
            self.rewritten.extend(noted);
        }
    }

    /// Forgets `rows` in the cache of probed rows: the transaction is writing them.
    fn forget_rows(&self, table: &Table, rows: &[u64]) {
        forget_in(&self.probes, table, rows);
    }

    /// The cache of probed rows, for the tests.
    #[cfg(test)]
    pub(crate) fn probes(&self) -> Option<&Probes> {
        self.probes.as_deref()
    }

    /// Takes `row` away and leaves every index's entry of it: damage, for the tests.
    #[cfg(test)]
    pub(crate) fn lose_row(&mut self, table: &Table, row: u64) {
        let lost = table.shape().erase(&mut self.tx, row).unwrap();
        assert!(lost.is_some(), "row {row} is not there to lose");
    }

    /// Gives `row` the cells of the row `other` and leaves every index as it was: damage, for
    /// the tests.
    #[cfg(test)]
    pub(crate) fn overwrite_row(&mut self, table: &Table, row: u64, other: u64) {
        let shape = table.shape();
        let stored = shape.get(&self.tx, other).unwrap().expect("a row to copy");
        shape.write(&mut self.tx, row, &stored).unwrap();
    }

    /// The row's values, each large value read whole, with this transaction's changes.
    pub fn get(&self, table: &Table, row: u64) -> Result<Option<Vec<Value>>, engine::Error> {
        self.open(table)?;
        values_in(&self.tx, &self.reads, table, row)
    }

    /// The table's rows from row id `from` on, in row id order, each with its id.
    pub fn rows(&self, table: &Table, from: u64) -> Result<Rows<'_, engine::Tx<C>>, engine::Error> {
        self.open(table)?;
        rows_in(&self.tx, &self.reads, table, from)
    }

    /// The row's values of the columns `chosen` ([`Table::choose`]), in the order chosen,
    /// with this transaction's changes, or `None` if the table has no such row: a large
    /// value of a column not chosen is not read, and an inline one is passed over. Refused
    /// as [`get`](Self::get) is, and a `chosen` of another table or another schema as
    /// [`Error::TableChanged`].
    pub fn get_of(
        &self,
        table: &Table,
        chosen: &Chosen,
        row: u64,
    ) -> Result<Option<Vec<Value>>, engine::Error> {
        self.open(table)?;
        self.refer(chosen);
        values_of(&self.tx, &self.reads, table, chosen, row)
    }

    /// [`rows`](Self::rows), each row the values of the columns `chosen` alone, as
    /// [`get_of`](Self::get_of) reads them.
    pub fn rows_of(
        &self,
        table: &Table,
        chosen: &Chosen,
        from: u64,
    ) -> Result<Rows<'_, engine::Tx<C>>, engine::Error> {
        self.open(table)?;
        self.refer(chosen);
        rows_of_in(&self.tx, &self.reads, table, chosen, from)
    }

    /// The row ids [`index_range`](Self::index_range) gives, each with the value of the
    /// index's first column its slot gives where [`Table::entry_value`] says it can: `None`
    /// in another index, and for a slot whose prefix is all zeros on INTEGER or REAL (a NULL,
    /// the lowest INTEGER, one REAL), whose row says which; on BOOLEAN all zeros is NULL.
    /// No row is read for an entry; the two searches of its bounds read rows as
    /// [`index_count`](Self::index_count)'s do.
    pub fn index_entries(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexEntries<'_>, engine::Error> {
        let shape = self.open(table)?;
        let ix = index_in(&self.db.shared.collations, &self.probes, table, index)?;
        ix.entries(&self.tx, &shape, (from, to), false)
    }

    /// [`index_entries`](Self::index_entries), last to first.
    pub fn index_entries_rev(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexEntries<'_>, engine::Error> {
        let shape = self.open(table)?;
        let ix = index_in(&self.db.shared.collations, &self.probes, table, index)?;
        ix.entries(&self.tx, &shape, (from, to), true)
    }

    /// A read-only handle on the record of a large value, at position 0: the value of
    /// the column named `column` in `row`. Empty if the value is not large.
    pub fn large(
        &self,
        table: &Table,
        row: u64,
        column: &str,
    ) -> Result<Record<'_, Store<C>>, engine::Error> {
        self.open(table)?;
        large_in(&self.tx, table, row, column)
    }

    /// Notes that a read gives references, if `chosen` asks for any.
    fn refer(&self, chosen: &Chosen) {
        if !chosen.referred().is_empty() {
            self.referring.store(true, Ordering::Relaxed);
        }
    }

    /// A read-only handle on the bytes of a reference this transaction's reads gave
    /// ([`Chosen::by_reference`](super::Chosen::by_reference)), at position 0. Refused once the
    /// transaction has written the row again, or for a reference of another
    /// ([`Error::NoReference`]).
    pub fn open_stored(&self, blob: &StoredBlob) -> Result<Record<'_, Store<C>>, engine::Error> {
        self.alive()?;
        open_in(&self.tx, self.reads.reader, blob, |row, writes| {
            self.rewritten.get(&row).is_none_or(|&at| at <= writes)
        })
    }

    /// Commits the transaction as one entry, and returns the new head.
    ///
    /// A transaction that changed nothing returns its base and sends nothing.
    /// Otherwise it writes the log and the stamp, checks that the log covers every key
    /// edited ([`Error::Uncovered`]), and commits. A rejection loses the changes; a
    /// commit in doubt must be resumed, never redone. A transaction that has ended is
    /// refused ([`Error::Interrupted`]), and nothing is sent. A commit is not stopped.
    pub fn commit(self) -> Result<Head, engine::Error> {
        self.alive()?;
        let entries = self.entries();
        let mut tx = self.tx;
        // Before the log is written, not only before the tree transaction's own commit.
        tx.set_stop(None);
        if !tx.has_pending() {
            return tx.commit();
        }
        let mut log = Log::new(LOG);
        for entry in &entries {
            log.push(&mut tx, entry)?;
        }
        log.finish(&mut tx)?;
        let base = tx.base().index;
        tx.put(STAMP, &base.to_le_bytes())?;
        let covered = Covered::of(&entries);
        if let Some((key, _)) = tx.edits().find(|&(key, _)| !covered.contains(key)) {
            return Err(Error::Uncovered(key).into());
        }
        tx.commit()
    }

    /// The log's entries, in the order the module's documentation gives.
    pub(crate) fn entries(&self) -> Vec<LogEntry> {
        let mut entries = Vec::new();
        for (table, name) in &self.created {
            entries.push(LogEntry::Create {
                table: *table,
                name: name.clone(),
            });
        }
        for (table, name) in &self.dropped {
            entries.push(LogEntry::Drop {
                table: *table,
                name: name.clone(),
            });
        }
        #[cfg(test)]
        let forget_alter = self.forget_alter;
        #[cfg(not(test))]
        let forget_alter = false;
        if !forget_alter {
            for &table in &self.altered {
                entries.push(LogEntry::Alter { table });
            }
        }
        #[cfg(test)]
        let forget_stats = self.forget_stats;
        #[cfg(not(test))]
        let forget_stats = false;
        if !forget_stats {
            for &table in &self.analysed {
                entries.push(LogEntry::Stats { table });
            }
        }
        let mut current = None;
        let mut large = self.large.iter().peekable();
        for (&(table, row), &seen) in &self.touched {
            if current != Some(table) {
                if let Some(done) = current {
                    push_large(&mut entries, &mut large, done);
                }
                entries.push(LogEntry::Table { table });
                current = Some(table);
            }
            #[cfg(test)]
            if self.forget == Some((table, row)) {
                continue;
            }
            entries.push(LogEntry::Row { table, row, seen });
        }
        if let Some(done) = current {
            push_large(&mut entries, &mut large, done);
        }
        #[cfg(test)]
        if self.forget_large {
            entries.retain(|e| !matches!(e, LogEntry::Large { .. }));
        }
        entries
    }

    /// The table's shape, once its schema is checked against this transaction's tree:
    /// the table must be there as `table` has it ([`Error::NoTable`],
    /// [`Error::TableChanged`]). A table this transaction dropped is not. Every call given a
    /// table comes through here, so a transaction that has ended refuses each
    /// ([`alive`](Self::alive)).
    fn open(&self, table: &Table) -> Result<Shape, engine::Error> {
        self.alive()?;
        self.opened.check(&self.tx, table)?;
        Ok(table.shape().cutting_at(self.db.chunk_max))
    }

    fn is_created(&self, table: u32) -> bool {
        self.created.iter().any(|&(id, _)| id == table)
    }

    fn note_large(&mut self, table: u32, row: u64, columns: Vec<u16>) {
        self.large
            .extend(columns.into_iter().map(|column| (table, column, row)));
    }

    /// Runs the steps of a call that edit the transaction. If one fails, the transaction
    /// may hold part of the call, so it has ended ([`is_ended`](Self::is_ended)). A call
    /// checks everything it can refuse before its steps. The transaction's flag is looked at
    /// just before them, so that a stop up to then, during a sort among others, changes
    /// nothing, and does not end it.
    fn steps<T>(
        &mut self,
        f: impl FnOnce(&mut engine::Tx<C>) -> Result<T, engine::Error>,
    ) -> Result<T, engine::Error> {
        self.tx.check_stop()?;
        let result = f(&mut self.tx);
        self.interrupted |= result.is_err();
        result
    }

    /// Leaves every `Large` entry out of the log, as a bug would, for the coverage test.
    #[cfg(test)]
    pub(crate) fn forget_large(&mut self) {
        self.forget_large = true;
    }

    /// Leaves every `Alter` entry out of the log, as a bug would, for the coverage test.
    #[cfg(test)]
    pub(crate) fn forget_alter(&mut self) {
        self.forget_alter = true;
    }

    /// Leaves every `Stats` entry out of the log, as a bug would, for the coverage test.
    #[cfg(test)]
    pub(crate) fn forget_stats(&mut self) {
        self.forget_stats = true;
    }

    /// Leaves `row`'s entry out of the log, as a bug would, for the coverage test.
    #[cfg(test)]
    pub(crate) fn forget_row(&mut self, table: &Table, row: u64) {
        self.forget = Some((table.id, row));
    }

    /// The tree transaction, for the tests that edit past the handle.
    #[cfg(test)]
    pub(crate) fn raw(&mut self) -> &mut engine::Tx<C> {
        &mut self.tx
    }
}

/// Adds 1 to the schema count, if `first`: the transaction's first change of schema.
fn count_schema_change(tx: &mut impl engine::Edit, first: bool) -> Result<(), engine::Error> {
    if first {
        Sequence::at(SCHEMA_CHANGES).next(tx).map_err(stored)?;
    }
    Ok(())
}

/// Adds the `Large` entries of `table` from the front of `large`, which is in table
/// order.
fn push_large<'a>(
    entries: &mut Vec<LogEntry>,
    large: &mut std::iter::Peekable<impl Iterator<Item = &'a (u32, u16, u64)>>,
    table: u32,
) {
    while let Some(&&(t, column, row)) = large.peek() {
        if t != table {
            break;
        }
        entries.push(LogEntry::Large { table, column, row });
        large.next();
    }
}

/// Reads only, the transaction's own changes included: the handle is not an
/// [`Edit`](crate::engine::Edit), since every edit must be one its log covers.
impl<C: Connector> Snapshot for Tx<C> {
    type Store = Store<C>;

    fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, engine::Error> {
        self.alive()?;
        self.tx.record(key)
    }

    fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, Store<C>>>, engine::Error> {
        self.alive()?;
        self.tx.record_from(key)
    }

    fn keys(
        &self,
        range: impl std::ops::RangeBounds<RecordKey>,
    ) -> crate::engine::Keys<'_, Store<C>> {
        let keys = self.tx.keys(range);
        match self.alive() {
            Ok(()) => keys,
            Err(err) => keys.refused(err),
        }
    }
}

impl<C: Connector> Snapshot for View<C> {
    type Store = Store<C>;

    fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, engine::Error> {
        self.view.record(key)
    }

    fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, Store<C>>>, engine::Error> {
        self.view.record_from(key)
    }

    fn keys(
        &self,
        range: impl std::ops::RangeBounds<RecordKey>,
    ) -> crate::engine::Keys<'_, Store<C>> {
        self.view.keys(range)
    }
}

impl<C: Connector> fmt::Debug for Tx<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("tables::Tx")
            .field("tx", &self.tx)
            .finish_non_exhaustive()
    }
}

/// A read-only view of a `tables` partition at one committed entry.
pub struct View<C: Connector = LocalConnector> {
    view: engine::View<C>,
    shared: Arc<Shared>,
    /// The cache of probed rows, if the handle keeps one.
    probes: Option<Arc<Probes>>,
    /// The tables whose schema this view has checked, by id.
    checked: Checked,
    reads: Reads,
}

impl<C: Connector> View<C> {
    /// The entry the view reads.
    pub fn head(&self) -> Head {
        self.view.head()
    }

    /// The table named `name`.
    pub fn table(&self, name: &str) -> Result<Option<Table>, engine::Error> {
        catalog::table(&self.view, name)
    }

    /// Every table's name, in byte order.
    pub fn tables(&self) -> Result<Vec<String>, engine::Error> {
        catalog::TABLES.names(&self.view)
    }

    /// The table that has the index named `name`, as [`Tx::index_table`] gives it.
    pub fn index_table(&self, name: &str) -> Result<Option<Table>, engine::Error> {
        catalog::index_table(&self.view, name)
    }

    /// Every index's name, in byte order.
    pub fn index_names(&self) -> Result<Vec<String>, engine::Error> {
        catalog::INDEXES.names(&self.view)
    }

    /// The row's values, each large value read whole.
    pub fn get(&self, table: &Table, row: u64) -> Result<Option<Vec<Value>>, engine::Error> {
        self.checked.check(&self.view, table)?;
        values_in(&self.view, &self.reads, table, row)
    }

    /// The table's rows from row id `from` on, in row id order, each with its id.
    pub fn rows(
        &self,
        table: &Table,
        from: u64,
    ) -> Result<Rows<'_, engine::View<C>>, engine::Error> {
        self.checked.check(&self.view, table)?;
        rows_in(&self.view, &self.reads, table, from)
    }

    /// The row's values of the columns `chosen`, as [`Tx::get_of`] reads them.
    pub fn get_of(
        &self,
        table: &Table,
        chosen: &Chosen,
        row: u64,
    ) -> Result<Option<Vec<Value>>, engine::Error> {
        self.checked.check(&self.view, table)?;
        values_of(&self.view, &self.reads, table, chosen, row)
    }

    /// The table's rows, each the values of the columns `chosen`, as [`Tx::rows_of`]
    /// reads them.
    pub fn rows_of(
        &self,
        table: &Table,
        chosen: &Chosen,
        from: u64,
    ) -> Result<Rows<'_, engine::View<C>>, engine::Error> {
        self.checked.check(&self.view, table)?;
        rows_of_in(&self.view, &self.reads, table, chosen, from)
    }

    /// The row ids of a range of an index, each with its first column's value where its
    /// slot gives it, as [`Tx::index_entries`] reads them.
    pub fn index_entries(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexEntries<'_>, engine::Error> {
        self.checked.check(&self.view, table)?;
        let ix = index_in(&self.shared.collations, &self.probes, table, index)?;
        ix.entries(&self.view, &table.shape(), (from, to), false)
    }

    /// [`index_entries`](Self::index_entries), last to first.
    pub fn index_entries_rev(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexEntries<'_>, engine::Error> {
        self.checked.check(&self.view, table)?;
        let ix = index_in(&self.shared.collations, &self.probes, table, index)?;
        ix.entries(&self.view, &table.shape(), (from, to), true)
    }

    /// A read-only handle on the record of a large value, at position 0. Empty if the
    /// value is not large.
    pub fn large(
        &self,
        table: &Table,
        row: u64,
        column: &str,
    ) -> Result<Record<'_, Store<C>>, engine::Error> {
        self.checked.check(&self.view, table)?;
        large_in(&self.view, table, row, column)
    }

    /// A read-only handle on the bytes of a reference this view's reads gave, as
    /// [`Tx::open_stored`] gives one.
    pub fn open_stored(&self, blob: &StoredBlob) -> Result<Record<'_, Store<C>>, engine::Error> {
        open_in(&self.view, self.reads.reader, blob, |_, _| true)
    }

    /// The row ids of the index named `index`, in its order, from the first row whose
    /// values are not below `key`, as [`Tx::index_from`] gives them.
    pub fn index_from(
        &self,
        table: &Table,
        index: &str,
        key: &[Value],
    ) -> Result<IndexRows<'_>, engine::Error> {
        self.index_range(table, index, Bound::Included(key), Bound::Unbounded)
    }

    /// The row ids of the index named `index` between two bounds, as
    /// [`Tx::index_range`] gives them.
    pub fn index_range(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexRows<'_>, engine::Error> {
        self.checked.check(&self.view, table)?;
        let ix = index_in(&self.shared.collations, &self.probes, table, index)?;
        ix.range(&self.view, &table.shape(), from, to)
    }

    /// The row ids of the index named `index` between two bounds, last to first, as
    /// [`Tx::index_range_rev`] gives them.
    pub fn index_range_rev(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexRows<'_>, engine::Error> {
        self.checked.check(&self.view, table)?;
        let ix = index_in(&self.shared.collations, &self.probes, table, index)?;
        ix.range_rev(&self.view, &table.shape(), from, to)
    }

    /// How many rows the index named `index` holds.
    pub fn index_len(&self, table: &Table, index: &str) -> Result<u64, engine::Error> {
        self.checked.check(&self.view, table)?;
        index_in(&self.shared.collations, &None, table, index)?.len(&self.view)
    }

    /// How many rows of the index named `index` lie between two bounds, as
    /// [`Tx::index_count`] counts them.
    pub fn index_count(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<u64, engine::Error> {
        self.checked.check(&self.view, table)?;
        let ix = index_in(&self.shared.collations, &self.probes, table, index)?;
        ix.count(&self.view, &table.shape(), from, to)
    }

    /// The table's statistics as the last analysis left them, `None` for a table
    /// never analysed, as [`Tx::statistics`] gives them.
    pub fn statistics(&self, table: &Table) -> Result<Option<Statistics>, engine::Error> {
        self.checked.check(&self.view, table)?;
        stats::read(&self.view, table)
    }

    /// The row id at `position` in the order of the index named `index`.
    pub fn index_at(
        &self,
        table: &Table,
        index: &str,
        position: u64,
    ) -> Result<Option<u64>, engine::Error> {
        self.checked.check(&self.view, table)?;
        index_in(&self.shared.collations, &None, table, index)?.at(&self.view, position)
    }
}

/// The index named `index`, with the code of its collations and `probes`.
fn index_in(
    collations: &Collations,
    probes: &Option<Arc<Probes>>,
    table: &Table,
    index: &str,
) -> Result<Ix, engine::Error> {
    let Some(stored) = table.schema.index(index) else {
        return Err(Error::NoIndex(index.to_string()).into());
    };
    Ok(Ix::of(table.id, &table.schema, stored, collations)?.with_probes(probes.clone()))
}

/// The index's values of `row`, whose cells are `cells`: each large value read from
/// its record.
fn key_at<S: Snapshot>(
    s: &S,
    shape: &Shape,
    row: u64,
    cells: &[Cell],
    ix: &Ix,
) -> Result<Vec<Value>, engine::Error> {
    ix.positions()
        .map(|p| match &cells[p] {
            Cell::Value(value) => Ok(value.clone()),
            Cell::Large => shape.load_key(s, row, p),
        })
        .collect()
}

/// What a table's schema and its partition let a write store: asked before any edit, and before
/// anything reads a value for an index.
struct Storable<'a, C: Connector> {
    tx: &'a engine::Tx<C>,
    /// Whether an index names each slot.
    indexed: Vec<bool>,
}

impl<'a, C: Connector> Storable<'a, C> {
    fn of(schema: &Schema, tx: &'a engine::Tx<C>) -> Self {
        let mut indexed = vec![false; schema.slots.len()];
        for &p in schema.indexes.iter().flat_map(|index| &index.positions) {
            indexed[p] = true;
        }
        Self { tx, indexed }
    }

    /// Refuses, among `values`, each with its slot, one too long for an index that names its
    /// column ([`Error::TooLongToIndex`]), and one whose bytes are not in memory that is no upload
    /// for this partition, or whose column an index names ([`Error::NotStorable`]). An upload
    /// that is too old is refused with [`engine::Error::UploadExpired`].
    fn check<'v>(
        &self,
        schema: &Schema,
        values: impl Iterator<Item = (usize, &'v Value)>,
    ) -> Result<(), engine::Error> {
        for (p, value) in values {
            let indexed = self.indexed[p];
            let why = match value {
                Value::Stored(_) if indexed => "an index names it",
                Value::Stored(blob) => match blob.uploaded() {
                    None => "it is a reference, and no upload",
                    Some(uploaded) if uploaded.is_of(self.tx.partition()) => {
                        self.tx.check_upload(uploaded)?;
                        continue;
                    }
                    Some(_) => "it was uploaded for another partition",
                },
                value => {
                    let len = value.string_bytes().map_or(0, |bytes| bytes.len() as u64);
                    if indexed && len > MAX_INDEXED {
                        return Err(Error::TooLongToIndex { len }.into());
                    }
                    continue;
                }
            };
            let column = schema.slots[p].column.name().to_string();
            return Err(Error::NotStorable { column, why }.into());
        }
        Ok(())
    }
}

/// Writes a row, `cells` placed as `placed`, as [`Shape::put_placed`] does, and its uploads.
fn put_row<C: Connector>(
    tx: &mut engine::Tx<C>,
    shape: &Shape,
    row: u64,
    (cells, placed): (&[Cell], &Stored),
    old: Option<&Stored>,
) -> Result<Vec<u16>, engine::Error> {
    let touched = shape.put_placed(tx, row, cells, placed, old)?;
    for (p, cell) in cells.iter().enumerate() {
        if let Cell::Value(value @ Value::Stored(_)) = cell {
            put_large(tx, shape.large_key(row, p), value)?;
        }
    }
    Ok(touched)
}

/// Writes a large value's record: its bytes, or its upload's, which are there already.
fn put_large<C: Connector>(
    tx: &mut engine::Tx<C>,
    key: RecordKey,
    value: &Value,
) -> Result<(), engine::Error> {
    match value {
        Value::Stored(blob) => {
            let uploaded = blob.uploaded().expect("checked before the first edit");
            tx.adopt(key, uploaded)
        }
        value => tx.put(key, value.string_bytes().expect("only strings go large")),
    }
}

/// Refuses the new keys of a batch in a unique index, as the batch leaves the index:
/// `keys`, each with its row's position in the batch, must not be held in `s` by a row
/// that keeps its key, which every row does but those `leaving` names
/// ([`Error::Duplicate`]), nor be one key twice ([`Error::DuplicateRows`]).
fn check_batch_keys<S: Snapshot>(
    s: &S,
    shape: &Shape,
    ix: &Ix,
    keys: &[(usize, &[Value])],
    leaving: impl Fn(u64) -> bool,
) -> Result<(), engine::Error> {
    if !ix.is_unique() {
        return Ok(());
    }
    for (_, key) in keys {
        if let Some(row) = ix.holder(s, shape, key, None)?
            && !leaving(row)
        {
            return Err(Error::Duplicate {
                index: ix.name.clone(),
                row,
            }
            .into());
        }
    }
    if let Some((first, second)) = ix.held_twice(keys) {
        return Err(Error::DuplicateRows {
            index: ix.name.clone(),
            first,
            second,
        }
        .into());
    }
    Ok(())
}

/// Refuses a batch that names a row twice ([`Error::RowTwice`]), the first repeated.
fn check_rows_once(rows: impl ExactSizeIterator<Item = u64>) -> Result<(), engine::Error> {
    if rows.len() < 2 {
        return Ok(());
    }
    let mut seen = HashSet::with_capacity(rows.len());
    for row in rows {
        if !seen.insert(row) {
            return Err(Error::RowTwice(row).into());
        }
    }
    Ok(())
}

/// Forgets `rows` of `table` in `probes`, if there is a cache.
fn forget_in(probes: &Option<Arc<Probes>>, table: &Table, rows: &[u64]) {
    if let Some(probes) = probes {
        for &row in rows {
            probes.forget_row(table.id, row);
        }
    }
}

impl<C: Connector> fmt::Debug for View<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("tables::View")
            .field("view", &self.view)
            .finish()
    }
}

/// The record of the large value that `blob` refers to, if it is a reference of the reader
/// `reader` to a row that `is_there` says it has not written since: it is given the row, and the
/// count of writes the reference was given at.
fn open_in<'s, S: Snapshot>(
    s: &'s S,
    reader: u64,
    blob: &StoredBlob,
    is_there: impl Fn((u32, u64), u64) -> bool,
) -> Result<Record<'s, S::Store>, engine::Error> {
    match blob.at {
        StoredAt::Row {
            reader: of,
            writes,
            table,
            column,
            row,
        } if of == reader && is_there((table, row), writes) => {
            let record = s.record(large_key(table, column, row))?;
            // A table dropped has none.
            match record.len() == blob.len {
                true => Ok(record),
                false => Err(Error::NoReference.into()),
            }
        }
        _ => Err(Error::NoReference.into()),
    }
}

/// The values of `row`'s live columns, each large value read whole, or `None` if the
/// table has no such row.
fn values_in<S: Snapshot>(
    s: &S,
    reads: &Reads,
    table: &Table,
    row: u64,
) -> Result<Option<Vec<Value>>, engine::Error> {
    let shape = table.shape().loading(reads.most);
    let Some(stored) = shape.get(s, row)? else {
        return Ok(None);
    };
    live_values(s, &shape, table, row, stored).map(Some)
}

/// The values of the live columns of `row`, stored as `stored`, each large value read
/// whole. A dropped column's value is not shown, and its large value not read.
fn live_values<S: Snapshot>(
    s: &S,
    shape: &Shape,
    table: &Table,
    row: u64,
    stored: Stored,
) -> Result<Vec<Value>, engine::Error> {
    let mut cells = stored.cells;
    table
        .schema
        .live_slots
        .iter()
        .map(
            |&i| match std::mem::replace(&mut cells[i], Cell::Value(Value::Null)) {
                Cell::Value(value) => Ok(value),
                Cell::Large => shape.load(s, row, i),
            },
        )
        .collect()
}

fn rows_in<'s, S: Snapshot>(
    s: &'s S,
    reads: &Reads,
    table: &Table,
    from: u64,
) -> Result<Rows<'s, S>, engine::Error> {
    let shape = table.shape().loading(reads.most);
    Ok(Rows {
        rows: shape.scan(s, from)?,
        s,
        shape,
        table: table.clone(),
        chosen: None,
    })
}

/// `chosen`, refused where it was chosen of another table or another schema.
fn chosen_of<'c>(table: &Table, chosen: &'c Chosen) -> Result<&'c Chosen, engine::Error> {
    match chosen.of(table) {
        true => Ok(chosen),
        false => Err(Error::TableChanged(table.name().to_string()).into()),
    }
}

/// The values of the slots `chosen` of `row`, in the order chosen, each large value read
/// whole or given by reference, or `None` if the table has no such row
/// (`docs/sql-new-reads-plan.md`, section 13).
fn values_of<S: Snapshot>(
    s: &S,
    reads: &Reads,
    table: &Table,
    chosen: &Chosen,
    row: u64,
) -> Result<Option<Vec<Value>>, engine::Error> {
    let chosen = chosen_of(table, chosen)?;
    let shape = table.shape().loading(reads.most);
    let Some(stored) = shape.get_of(s, row, chosen.slots())? else {
        return Ok(None);
    };
    chosen_values(s, &shape, reads, row, chosen, stored).map(Some)
}

/// `stored`'s cells, those of the slots `chosen`, as values, each large value read whole or
/// given by reference.
fn chosen_values<S: Snapshot>(
    s: &S,
    shape: &Shape,
    reads: &Reads,
    row: u64,
    chosen: &Chosen,
    stored: Stored,
) -> Result<Vec<Value>, engine::Error> {
    (stored.cells.into_iter().zip(chosen.slots()))
        .map(|(cell, &i)| match cell {
            Cell::Value(value) => Ok(value),
            Cell::Large if chosen.referred().contains(&i) => reference(s, shape, reads, row, i),
            Cell::Large => shape.load(s, row, i),
        })
        .collect()
}

/// A reference to the large value of the column at `position` in `row`, for the reader that
/// `reads` is of.
fn reference<S: Snapshot>(
    s: &S,
    shape: &Shape,
    reads: &Reads,
    row: u64,
    position: usize,
) -> Result<Value, engine::Error> {
    let key = shape.large_key(row, position);
    match s.len(key)? {
        0 => Err(Error::malformed(key, NO_LARGE)),
        len => Ok(Value::Stored(Box::new(StoredBlob {
            at: StoredAt::Row {
                reader: reads.reader,
                writes: reads.writes,
                table: shape.table(),
                column: shape.id_of(position),
                row,
            },
            len,
        }))),
    }
}

fn rows_of_in<'s, S: Snapshot>(
    s: &'s S,
    reads: &Reads,
    table: &Table,
    chosen: &Chosen,
    from: u64,
) -> Result<Rows<'s, S>, engine::Error> {
    let chosen = chosen_of(table, chosen)?.clone();
    let shape = table.shape().loading(reads.most);
    Ok(Rows {
        rows: shape.scan_of(s, from, Some(chosen.slots().to_vec()))?,
        s,
        shape,
        table: table.clone(),
        chosen: Some(Box::new((chosen, *reads))),
    })
}

fn large_in<'s, S: Snapshot>(
    s: &'s S,
    table: &Table,
    row: u64,
    column: &str,
) -> Result<Record<'s, S::Store>, engine::Error> {
    let Some(i) = table.schema.position(column) else {
        return Err(Error::NoColumn(column.to_string()).into());
    };
    table.shape().large(s, row, table.schema.id_of(i))
}

/// A table's rows in row id order, each with its id and its values (those of the columns
/// chosen, where [`Tx::rows_of`] made it), large values read whole. Each item is a `Result`;
/// after an error it ends.
pub struct Rows<'s, S: Snapshot> {
    rows: store::Rows<'s, S::Store>,
    s: &'s S,
    shape: Shape,
    table: Table,
    /// What was chosen, and how it is read: boxed, so that a frame that makes one is no larger
    /// for it (`docs/sql-server-plan.md`, step 6: `depth`).
    chosen: Option<Box<(Chosen, Reads)>>,
}

impl<S: Snapshot> Iterator for Rows<'_, S> {
    type Item = Result<(u64, Vec<Value>), engine::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let (row, stored) = match self.rows.next()? {
            Ok(item) => item,
            Err(err) => return Some(Err(err)),
        };
        let values = match &self.chosen {
            None => live_values(self.s, &self.shape, &self.table, row, stored),
            Some(of) => chosen_values(self.s, &self.shape, &of.1, row, &of.0, stored),
        };
        Some(values.map(|values| (row, values)))
    }
}

impl<S: Snapshot> fmt::Debug for Rows<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("tables::Rows")
            .field("table", &self.shape.table())
            .finish_non_exhaustive()
    }
}
