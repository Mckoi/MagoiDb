//! The table model, the type `"tables"` (`docs/table-model-plan.md`): tables of typed
//! rows, with a schema, indexes and key constraints, whose commits merge by replaying
//! on the head what each did.
//!
//! ```no_run
//! use magoidb::{Engine, LocalConfig, TreeCaps};
//! use magoidb::engine::Error;
//! use magoidb::model::{self, tables};
//! use magoidb::model::tables::{Column, Index, TableDef, Type, Value};
//!
//! let config = LocalConfig {
//!     registry: model::registry(),
//!     ..LocalConfig::default()
//! };
//! let engine = Engine::local("data", config)?;
//! engine.create_partition("shop", tables::KIND, TreeCaps::DEFAULT)?;
//! let db = tables::Db::new(&engine.partition("shop")?)?;
//!
//! let mut tx = db.begin()?;
//! let users = tx.create_table(&TableDef {
//!     name: "users",
//!     columns: &[
//!         Column::new("id", Type::Integer).not_null(),
//!         Column::new("name", Type::Text).collate("nocase"),
//!     ],
//!     indexes: &[
//!         Index::primary("pk", &["id"]),                  // INTEGER: its slots hold the value
//!         Index::new("by_name", &["name"]).with_prefix(), // TEXT: a prefix only when asked
//!     ],
//! })?;
//! let row = tx.insert(&users, &[Value::Integer(7), Value::text("Ann")])?;
//! tx.update(&users, row, &[("name", Value::text("Anne"))])?;
//! tx.commit()?;
//!
//! let view = db.view()?;
//! let users = view.table("users")?.expect("made above");
//! assert_eq!(view.get(&users, row)?, Some(vec![Value::Integer(7), Value::text("Anne")]));
//! let found: Vec<u64> = view
//!     .index_from(&users, "by_name", &[Value::text("anne")])?
//!     .collect::<Result<_, _>>()?;
//! assert_eq!(found, [row]);
//! # Ok::<_, Error>(())
//! ```
//!
//! What it has: the values and the row codec
//! ([`Type`], [`Value`]); the store, which keeps a table's rows in chunks in row id
//! order, each chunk a record, and each large TEXT or BLOB value in a record of its own;
//! schemas and the catalog; row ids leased into a cache that the clones of a [`Db`]
//! share; the handle ([`Db`], [`Tx`], [`View`]), with each row's version, the log and the commit stamp;
//! indexes and unique keys, kept by the client ([`Index`]); and a merge function
//! ([`Tables`]) that accepts a commit built on the head and, off it, replays its
//! leases, creates, drops, alters and schema assertions, takes each table it wrote
//! whole if the head left the table alone, and otherwise replays its rows, checking
//! each row's version and the unique keys on the head. A table's schema can change
//! after it is created (`docs/schema-change-plan.md`): [`Tx::add_column`],
//! [`Tx::drop_column`], [`Tx::create_index`] and [`Tx::drop_index`], which write no
//! row; an index built beside other writers is caught up in the merge. A refusal is a serialization failure, to
//! run again, or a constraint violation; [`Rejection::of`] tells them apart, and
//! [`worth_another_attempt`] says which a commit loop runs again.
//!
//! **Rows and versions.** A row has an id, a `u64` from 1 that is never used again,
//! and a version: how many transactions have written it. An insert writes version 1;
//! the first time a transaction updates a row it writes the version it read plus one,
//! and later changes in the same transaction leave it. The log records, for each row a
//! transaction touched, the version it read, so that the merge can tell whether another
//! commit wrote the row since.
//!
//! **Row ids** come from a lease, a commit of its own that adds a run of ids
//! ([`LEASE_IDS`] by default) to the table's sequence; [`Tx::insert`] takes the next id
//! from the handle's cache, and leases when the cache is empty. A lease moves the head,
//! so a transaction that leases part way is off the head when it commits, and is
//! merged, never accepted; the merge is cheap when nobody else wrote its tables, since
//! the lease touched only the sequence. [`Db::reserve_ids`] fills the cache ahead of
//! time, for a caller that wants its commit accepted on the head. A table created in the same transaction takes ids from its own
//! sequence, with no lease.
//!
//! **Errors.** Every call returns [`engine::Error`]. The model's own refusals are an
//! [`Error`] inside [`engine::Error::Model`], which [`Error::of`] finds.
//!
//! **Keys.** A key is `[table u32][kind u8][part u24][low u64]`, the table id in the
//! top bits, so all of a table's records are next to each other in key order:
//!
//! | Kind | Record | `part` | `low` |
//! | --- | --- | --- | --- |
//! | 0 | The schema | 0 | 0 |
//! | 1 | The row id sequence | 0 | 0 |
//! | 2 | A chunk of the rows | 0 | the highest row id it may hold |
//! | 3 | An index | the index id | 0 |
//! | 4 | A large value | the column id | the row id |
//! | 5 | The statistics ([`Tx::analyze`]) | 0 | 0 |
//!
//! **Rows** are kept in chunks of about a leaf each (`docs/chunked-rows-plan.md`), in row
//! id order: a chunk holds the rows above the key of the chunk before it, up to its own,
//! so the row `r` is in the first record at or after the key whose `low` is `r`. The last
//! chunk's is `u64::MAX`, and a table with no rows has none.
//!
//! Table ids run from 1 to `u32::MAX - 1`. The model's own records are at the system
//! keys, inside table `u32::MAX`, which is never issued: [`STAMP`], [`LOG`],
//! [`CATALOG`], [`TABLE_IDS`], [`SCHEMA_CHANGES`] and [`INDEX_NAMES`].
//!
//! **Index names** are unique in the partition, not only in a table:
//! [`Tx::create_table`], [`Tx::load_table`] and [`Tx::create_index`] refuse a name any
//! table's index has ([`Error::IndexExists`]), and [`Tx::index_table`] finds the table
//! that has an index of a name.
//!
//! **Statistics** (`docs/sql-statistics-plan.md`): [`Tx::analyze`] reads a table once and
//! keeps its rows and, for each index, how many values its first column has, its first
//! two together, and so on ([`Statistics`]), in a record of the table's own. No write
//! of rows touches it, so it ages until the table is analysed again; the merge takes
//! it unless the head changed it or dropped the table, and never refuses over it.

mod catalog;
mod handle;
mod index;
mod lease;
mod merge;
mod schema;
mod stats;
mod store;
mod value;

#[cfg(test)]
mod tests;

use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;

pub use handle::{Db, Rows, Tx, View};
pub use index::{IndexEntries, IndexRows};
pub use lease::LEASE_IDS;
pub use merge::{
    CATCH_UP_LOG_BYTES, CATCH_UP_ROWS, CATCH_UP_ROWS_PLAIN, Rejection, Tables,
    worth_another_attempt,
};
pub use schema::{Collations, Column, DEFAULT_COLLATION, Index, MAX_NAME, TableDef};
pub use stats::Statistics;
/// The limit of a chunk of rows outside the tests, for those that are to have it.
#[cfg(test)]
pub(crate) use store::CHUNK_MAX;
/// How many large values were read on this thread since the last call: for the SQL layer's
/// tests of the columns a read names (`docs/sql-new-reads-plan.md`, section 13).
#[cfg(test)]
pub(crate) use store::loaded;
pub use value::{StoredBlob, Type, Value};

use crate::block_store::BlockStore;
use crate::btree::RecordKey;
use crate::collections;
use crate::engine;
use crate::partition::merge::Registry;
use schema::Schema;
use store::Shape;

/// The type string.
pub const KIND: &str = "tables";

/// Registers the type with the collations `collations`, which must be those its
/// clients use: the merge keeps indexes in order with them. [`model::registry`]
/// registers it with the library's two.
///
/// [`model::registry`]: crate::model::registry
pub fn register_with<S: BlockStore + 'static>(registry: &mut Registry<S>, collations: Collations) {
    Tables::new(collations).register(registry);
}

/// A table's handle: its id and its schema, as read from one version of the partition.
/// Cheap to clone. Every call on a table, read or write, checks that the table is in
/// the transaction's or view's tree as the handle has it; a change of schema returns a
/// new handle, and the old one is refused from then on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    id: u32,
    schema: Arc<Schema>,
}

/// Columns of a table chosen by name ([`Table::choose`]), for [`Tx::get_of`] and
/// [`Tx::rows_of`] (and a [`View`]'s): their places among the table's stored slots, in the
/// order chosen, with the table's id and schema, so that a read refuses it for another
/// table or another schema ([`Error::TableChanged`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    table: u32,
    schema: Arc<Schema>,
    slots: Vec<usize>,
    /// The slots whose large values are given by reference.
    referred: Vec<usize>,
}

impl Chosen {
    /// Whether it was chosen of `table` as it stands.
    pub(crate) fn of(&self, table: &Table) -> bool {
        self.table == table.id
            && (Arc::ptr_eq(&self.schema, &table.schema) || *self.schema == *table.schema)
    }

    /// The same columns, the large values of those named `columns` given by reference
    /// ([`Value::Stored`]), not read: each a BLOB column, or [`Error::WrongValue`], and one
    /// chosen, or [`Error::NoColumn`].
    pub fn by_reference(mut self, columns: &[&str]) -> Result<Self, Error> {
        for name in columns {
            let slot = (self.schema.position(name))
                .filter(|slot| self.slots.contains(slot))
                .ok_or_else(|| Error::NoColumn(name.to_string()))?;
            if self.schema.slots[slot].column.ty() != Type::Blob {
                return Err(Error::WrongValue {
                    column: self.schema.id_of(slot),
                    expected: self.schema.slots[slot].column.ty(),
                });
            }
            self.referred.push(slot);
        }
        Ok(self)
    }

    /// The slots among them whose large values are given by reference.
    pub(crate) fn referred(&self) -> &[usize] {
        &self.referred
    }

    /// The stored slots chosen, in the order chosen.
    pub(crate) fn slots(&self) -> &[usize] {
        &self.slots
    }
}

/// What a search of an index reads of its table's rows ([`Table::search_reads`]): the
/// comparisons its slots' prefixes do not settle each read the slot's row (through the
/// cache of probed rows, where it is on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchReads {
    /// No row: the prefixes settle every comparison.
    None,
    /// A row at each step among the slots whose prefixes are the key's: about the steps
    /// among the rows of one value of the index's first column.
    AmongOneValue,
    /// A row at every step of the search.
    Every,
}

impl Table {
    /// The table's id. Once the table is committed the id is never given to another,
    /// even after a drop; an id taken by a transaction that never committed is given
    /// to the next table created.
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.schema.name
    }

    /// The columns, in order: the live ones, those not dropped.
    pub fn columns(&self) -> &[Column] {
        &self.schema.live
    }

    /// The indexes, in the order defined, each with its slots' form decided.
    pub fn indexes(&self) -> impl Iterator<Item = &Index> {
        self.schema.indexes.iter().map(|i| &i.def)
    }

    /// The index of id `id`, as a [`Rejection::Constraint`] names one, if the table has it.
    pub fn index_by_id(&self, id: u16) -> Option<&Index> {
        (self.schema.indexes.iter())
            .find(|index| index.id == id)
            .map(|index| &index.def)
    }

    /// The id of the live column named `name`.
    pub fn column_id(&self, name: &str) -> Option<u16> {
        self.schema.position(name).map(|i| self.schema.id_of(i))
    }

    /// The live columns named `columns`, in that order, for [`Tx::get_of`] and
    /// [`Tx::rows_of`]: [`Error::NoColumn`] for a name no live column has. Every name is
    /// looked up as [`column_id`](Self::column_id) looks it up; a column named twice is
    /// given twice, and none named reads no value (a row's existence, its id).
    pub fn choose(&self, columns: &[&str]) -> Result<Chosen, Error> {
        let slots = (columns.iter())
            .map(|name| {
                (self.schema.position(name)).ok_or_else(|| Error::NoColumn(name.to_string()))
            })
            .collect::<Result<Vec<usize>, Error>>()?;
        Ok(Chosen {
            table: self.id,
            schema: Arc::clone(&self.schema),
            slots,
            referred: Vec::new(),
        })
    }

    /// Whether an entry of the index named `index` gives its first column's value with no
    /// row read ([`Tx::index_entries`]): where the index has prefixes and its first column
    /// is INTEGER, REAL or BOOLEAN, whose prefix is the whole value but where it is all zeros
    /// (NULL, and on INTEGER the lowest value, on REAL one NaN), which reads as `None` but
    /// on BOOLEAN; `false` for any other index, and where the table has no such index.
    pub fn entry_value(&self, index: &str) -> bool {
        let Some(ix) = self.indexes().find(|ix| ix.name() == index) else {
            return false;
        };
        if ix.has_prefix() != Some(true) {
            return false;
        }
        (self.columns().iter())
            .find(|c| c.name() == ix.columns()[0])
            .is_some_and(|c| matches!(c.ty(), Type::Integer | Type::Real | Type::Boolean))
    }

    /// What a search of the index named `index` reads of the table's rows, for a key of
    /// `columns` of its first columns (`docs/sql-heuristics-plan.md`, section 5), by the
    /// prefix rules of the index's slots (`index.rs`): nothing for an empty key, or in an
    /// index with prefixes whose first column is INTEGER, REAL or BOOLEAN for a key of that
    /// column alone, the prefix settling every comparison; a row at each step among the
    /// rows whose prefixes are the key's, about those of one value of the first column, in
    /// an index with prefixes and a key past its first column or a TEXT or BLOB first
    /// column; and a row at every step in an index without prefixes. A key whose first
    /// value is a NULL or the lowest INTEGER, whose prefix is all zeros, reads rows where
    /// this says it reads none. `None` where the table has no such index.
    pub fn search_reads(&self, index: &str, columns: usize) -> Option<SearchReads> {
        let ix = self.indexes().find(|ix| ix.name() == index)?;
        if columns == 0 {
            return Some(SearchReads::None);
        }
        if ix.has_prefix() != Some(true) {
            return Some(SearchReads::Every);
        }
        let first = (self.columns().iter())
            .find(|c| c.name() == ix.columns()[0])
            .expect("an index's column is a live column of its table");
        Some(match (first.ty(), columns) {
            (Type::Integer | Type::Real | Type::Boolean, 1) => SearchReads::None,
            _ => SearchReads::AmongOneValue,
        })
    }

    fn shape(&self) -> Shape {
        self.schema.shape(self.id)
    }

    /// The key of the chunk that holds `row`, or would, as `s` has the table: for an error
    /// about a row that should be there.
    pub(crate) fn chunk_of<S: engine::Snapshot>(
        &self,
        s: &S,
        row: u64,
    ) -> Result<RecordKey, engine::Error> {
        self.shape().chunk_of(s, row)
    }
}

/// Where a commit writes its stamp: the index of the entry it was built on.
pub const STAMP: RecordKey = RecordKey::from_u128(u128::MAX);

/// Where a commit writes its log: the rows and tables it touched.
pub const LOG: RecordKey = RecordKey::from_u128(u128::MAX - 1);

/// The catalog: table names to table ids.
pub const CATALOG: RecordKey = RecordKey::from_u128(u128::MAX - 2);

/// The sequence table ids are taken from.
pub const TABLE_IDS: RecordKey = RecordKey::from_u128(u128::MAX - 3);

/// The schema count: a `Sequence` that every commit which changes a schema adds 1 to,
/// once (`create_table`, `load_table`, `drop_table`, and the four calls that alter a
/// table). The merge refuses a change of schema made beside another, on any table, by
/// it.
pub const SCHEMA_CHANGES: RecordKey = RecordKey::from_u128(u128::MAX - 4);

/// The record of index names: every index's name, to the id of the table that has it,
/// in the catalog's form. Only a change of schema writes it, so the merge takes it with
/// the schema count.
pub const INDEX_NAMES: RecordKey = RecordKey::from_u128(u128::MAX - 5);

/// The longest row entry, in bytes, without the `0xFF` that ends it: the row id, the
/// version, the null bits and the values, escaped. About a quarter of a chunk, so that
/// a chunk holds at least three rows before it is cut.
pub const MAX_ROW: usize = collections::DEFAULT_MAX_ENTRY_LEN;

/// The longest TEXT or BLOB value kept in its row, in bytes. A longer one is always
/// stored large, in a record of its own.
pub const INLINE_MAX: usize = 255;

/// The longest value an index holds, in bytes: 64 MiB, and 8 KiB in this crate's own tests. An
/// index's values are read whole in its comparisons, so a write of a longer one into a column an
/// index names is refused, and so is an index on a column that holds one
/// ([`Error::TooLongToIndex`]).
pub const MAX_INDEXED: u64 = if cfg!(test) { 8 << 10 } else { 64 << 20 };

/// The kinds of record a table has, the `kind` byte of its keys.
pub(crate) mod kind {
    pub(crate) const SCHEMA: u8 = 0;
    pub(crate) const SEQUENCE: u8 = 1;
    pub(crate) const ROWS: u8 = 2;
    pub(crate) const INDEX: u8 = 3;
    pub(crate) const LARGE: u8 = 4;
    pub(crate) const STATS: u8 = 5;
}

/// The key `[table u32][kind u8][part u24][low u64]`. `part` must be below `2^24`.
fn key(table: u32, kind: u8, part: u32, low: u64) -> RecordKey {
    debug_assert!(part < 1 << 24, "part is 24 bits");
    RecordKey::from_u128(
        u128::from(table) << 96 | u128::from(kind) << 88 | u128::from(part) << 64 | u128::from(low),
    )
}

/// The key of a table's schema.
pub(crate) fn schema_key(table: u32) -> RecordKey {
    key(table, kind::SCHEMA, 0, 0)
}

/// The key of a table's row id sequence.
pub(crate) fn sequence_key(table: u32) -> RecordKey {
    key(table, kind::SEQUENCE, 0, 0)
}

/// The key of the chunk of a table's rows whose row ids end at `last`: a fence, the
/// highest id the chunk may hold, whether or not it holds it.
pub(crate) fn chunk_key(table: u32, last: u64) -> RecordKey {
    key(table, kind::ROWS, 0, last)
}

/// Every key the chunks of a table's rows could have.
pub(crate) fn rows_keys(table: u32) -> RangeInclusive<RecordKey> {
    chunk_key(table, 0)..=chunk_key(table, u64::MAX)
}

/// The key of one of a table's indexes.
pub(crate) fn index_key(table: u32, index: u16) -> RecordKey {
    key(table, kind::INDEX, u32::from(index), 0)
}

/// Every key a table's indexes could have.
pub(crate) fn index_keys(table: u32) -> RangeInclusive<RecordKey> {
    key(table, kind::INDEX, 0, 0)..=key(table, kind::INDEX, (1 << 24) - 1, u64::MAX)
}

/// The key of a large value: the value of column `column` in row `row`.
pub(crate) fn large_key(table: u32, column: u16, row: u64) -> RecordKey {
    key(table, kind::LARGE, u32::from(column), row)
}

/// The key of a table's statistics, which [`Tx::analyze`] alone writes.
pub(crate) fn stats_key(table: u32) -> RecordKey {
    key(table, kind::STATS, 0, 0)
}

/// Every key of a table, schema to statistics.
pub(crate) fn table_keys(table: u32) -> RangeInclusive<RecordKey> {
    let first = u128::from(table) << 96;
    RecordKey::from_u128(first)..=RecordKey::from_u128(first | ((1 << 96) - 1))
}

/// The model's own refusals, each inside a [`engine::Error::Model`].
#[derive(Debug)]
pub enum Error {
    /// A row that does not fit in [`MAX_ROW`] bytes even with every TEXT and BLOB
    /// value stored large. `len` is its length then.
    RowTooLong { len: usize, limit: usize },
    /// A value whose type is not its column's, or a search key whose bytes are not in memory.
    WrongValue { column: u16, expected: Type },
    /// A row given with the wrong number of values.
    ColumnCount { given: usize, expected: usize },
    /// A NULL for the column named here, which is not nullable.
    NotNull(String),
    /// [`Db::new`]: a partition of another type, named here.
    WrongType(String),
    /// `create_table`: a table of this name exists.
    TableExists(String),
    /// No table of this name: a name `drop_table` was given, or a table handle whose
    /// table is not in the transaction's tree.
    NoTable(String),
    /// A table handle whose schema is not the one in the transaction's tree.
    TableChanged(String),
    /// A table definition that is not one, for the reason given.
    BadDefinition(&'static str),
    /// A table definition with two columns of this name, or `update_rows` given this
    /// column twice.
    DuplicateColumn(String),
    /// A collation the handle's set does not have.
    NoCollation(String),
    /// No column of this name: in `update` or `update_rows`, in an index's definition,
    /// or given to `drop_column`.
    NoColumn(String),
    /// `drop_column`: the index named here names the column.
    ColumnInUse { column: String, index: String },
    /// A transaction that built an index on this table, a table of its base, writes no
    /// rows of it, before the build or after: `create_index` after a row's write, or a
    /// write after `create_index`.
    BuildWithRows(String),
    /// No index of this name.
    NoIndex(String),
    /// `create_table`, `load_table` or `create_index`: an index of this name exists, on
    /// any table of the partition.
    IndexExists(String),
    /// A unique index already holds the key for the row named here.
    Duplicate { index: String, row: u64 },
    /// `insert_rows` or `update_rows`: two rows of the batch, at these positions in it,
    /// counted from 0, would hold one key of the unique index named here. `second` is
    /// the first row of the batch whose key an earlier row would hold, and `first` the
    /// earliest of those.
    DuplicateRows {
        index: String,
        first: usize,
        second: usize,
    },
    /// A read of a value longer than the transaction loads whole ([`Tx::set_most_loaded`]).
    ValueTooLong { len: u64, limit: u64 },
    /// A value longer than an index holds ([`MAX_INDEXED`]): written to a column an index names,
    /// or in a column that an index was to be built on.
    TooLongToIndex { len: u64 },
    /// A value whose bytes are not in memory ([`Value::Stored`]) that cannot be stored in the
    /// column named here, for the reason given.
    NotStorable { column: String, why: &'static str },
    /// `open_stored`: no reference of this transaction or view, or one to a row that the
    /// transaction has written since.
    NoReference,
    /// `update`, `update_rows` or `delete_rows`: the table has no row of this id.
    NoRow(u64),
    /// `update_rows` or `delete_rows`: the batch names the row of this id twice.
    RowTwice(u64),
    /// `update` or `update_rows`: the row of this id is at its last version.
    LastVersion(u64),
    /// `insert`, `insert_rows` or `Db::reserve_ids`: the last attempt at a lease of row
    /// ids ended in doubt. Nothing of the caller's transaction was sent; it may be
    /// committed later, once a lease goes through.
    LeaseInDoubt,
    /// Any call on a transaction that has ended ([`Tx::is_ended`]), `commit` among them: an
    /// earlier call failed, or was stopped, part way through its edits, so the transaction
    /// may hold part of it. That call returned what failed. Begin again.
    Interrupted,
    /// `commit`: the transaction edited a key its log does not cover, which the merge
    /// would drop without a word. A bug in the handle.
    Uncovered(RecordKey),
    /// A record of the model does not read as what the model stores there. `why` says
    /// which.
    Malformed { key: RecordKey, why: &'static str },
    /// A record the model keeps as a collection does not read as one.
    Stored(collections::Error),
}

impl Error {
    /// The model's error inside `err`, if it holds one.
    pub fn of(err: &engine::Error) -> Option<&Error> {
        match err {
            engine::Error::Model(inner) => inner.downcast_ref(),
            _ => None,
        }
    }

    fn malformed(key: RecordKey, why: &'static str) -> engine::Error {
        Error::Malformed { key, why }.into()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::RowTooLong { len, limit } => {
                write!(
                    f,
                    "a row of {len} bytes, over {limit} with every large value out"
                )
            }
            Error::WrongValue { column, expected } => {
                write!(f, "column {column} holds {expected:?} values")
            }
            Error::ColumnCount { given, expected } => {
                write!(f, "{given} values for a row of {expected} columns")
            }
            Error::NotNull(name) => write!(f, "column {name:?} is not nullable"),
            Error::WrongType(kind) => write!(f, "a partition of type {kind:?}, not {KIND:?}"),
            Error::TableExists(name) => write!(f, "the table {name:?} exists"),
            Error::NoTable(name) => write!(f, "no table {name:?}"),
            Error::TableChanged(name) => {
                write!(f, "the table {name:?} is not as its handle has it")
            }
            Error::BadDefinition(why) => write!(f, "{why}"),
            Error::DuplicateColumn(name) => write!(f, "two columns named {name:?}"),
            Error::NoCollation(name) => write!(f, "no collation {name:?}"),
            Error::NoColumn(name) => write!(f, "no column {name:?}"),
            Error::ColumnInUse { column, index } => {
                write!(f, "the index {index:?} names the column {column:?}")
            }
            Error::BuildWithRows(name) => write!(
                f,
                "a transaction that builds an index on {name:?} writes no rows of it"
            ),
            Error::NoIndex(name) => write!(f, "no index {name:?}"),
            Error::IndexExists(name) => write!(f, "the index {name:?} exists"),
            Error::Duplicate { index, row } => {
                write!(f, "the unique index {index:?} holds the key for row {row}")
            }
            Error::DuplicateRows {
                index,
                first,
                second,
            } => write!(
                f,
                "rows {first} and {second} of the batch would hold one key of the unique \
                 index {index:?}"
            ),
            Error::ValueTooLong { len, limit } => {
                write!(f, "a value of {len} bytes, over {limit}")
            }
            Error::TooLongToIndex { len } => {
                write!(f, "a value of {len} bytes, over {MAX_INDEXED}, in an index")
            }
            Error::NotStorable { column, why } => {
                write!(f, "no upload is stored in column {column:?}: {why}")
            }
            Error::NoReference => write!(f, "no reference to the row as it is"),
            Error::NoRow(row) => write!(f, "no row {row}"),
            Error::RowTwice(row) => write!(f, "the batch names row {row} twice"),
            Error::LastVersion(row) => write!(f, "row {row} is at its last version"),
            Error::LeaseInDoubt => write!(f, "a lease of row ids ended in doubt"),
            Error::Interrupted => write!(f, "a call of the transaction failed part way"),
            Error::Uncovered(key) => {
                write!(f, "{key} was edited and the log does not cover it")
            }
            Error::Malformed { key, why } => write!(f, "record {key} is malformed: {why}"),
            Error::Stored(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Error> for engine::Error {
    fn from(err: Error) -> Self {
        engine::Error::Model(Box::new(err))
    }
}

/// A collection's error: the error of the shared interface inside it as it is, and any
/// other as [`Error::Stored`].
fn stored(err: collections::Error) -> engine::Error {
    match err {
        collections::Error::Engine(err) => err,
        err => Error::Stored(err).into(),
    }
}
