//! The table model, the type `"tables"` (`docs/table-model-plan.md`): tables of typed
//! rows, with a schema, indexes and key constraints, whose commits merge by replaying
//! on the head what each did.
//!
//! ```no_run
//! use db::magoi::{Error, LocalConfig, Magoi, TreeCaps};
//! use db::model::{self, tables};
//! use db::model::tables::{Column, Index, TableDef, Type, Value};
//!
//! let config = LocalConfig {
//!     registry: model::registry(),
//!     ..LocalConfig::default()
//! };
//! let magoi = Magoi::local("data", config)?;
//! magoi.create_partition("shop", tables::KIND, TreeCaps::DEFAULT)?;
//! let db = tables::Db::new(&magoi.partition("shop")?)?;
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
//! ([`Type`], [`Value`]); the store, which keeps a table's rows in one record in row id
//! order, and each large TEXT or BLOB value in a record of its own; schemas and the
//! catalog; row ids leased into a cache that the clones of a [`Db`] share; the handle
//! ([`Db`], [`Tx`], [`View`]), with each row's version, the log and the commit stamp;
//! indexes and unique keys, kept by the client ([`Index`]); and a merge function
//! ([`Tables`]) that accepts a commit built on the head and, off it, replays its
//! leases, creates, drops and schema assertions, takes each table it wrote whole if
//! the head left the table alone, and otherwise replays its rows, checking each row's
//! version and the unique keys on the head. A refusal is a serialization failure, to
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
//! **Errors.** Every call returns [`magoi::Error`]. The model's own refusals are an
//! [`Error`] inside [`magoi::Error::Model`], which [`Error::of`] finds.
//!
//! **Keys.** A key is `[table u32][kind u8][part u24][low u64]`, the table id in the
//! top bits, so all of a table's records are next to each other in key order:
//!
//! | Kind | Record | `part` | `low` |
//! | --- | --- | --- | --- |
//! | 0 | The schema | 0 | 0 |
//! | 1 | The row id sequence | 0 | 0 |
//! | 2 | The rows record | 0 | 0 |
//! | 3 | An index | the index id | 0 |
//! | 4 | A large value | the column id | the row id |
//!
//! Table ids run from 1 to `u32::MAX - 1`. The model's own records are at the system
//! keys, inside table `u32::MAX`, which is never issued: [`STAMP`], [`LOG`],
//! [`CATALOG`] and [`TABLE_IDS`].

mod catalog;
mod handle;
mod index;
mod lease;
mod merge;
mod schema;
mod store;
mod value;

#[cfg(test)]
mod tests;

use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;

pub use handle::{Db, Rows, Tx, View};
pub use index::IndexRows;
pub use lease::LEASE_IDS;
pub use merge::{Rejection, Tables, worth_another_attempt};
pub use schema::{Collations, Column, DEFAULT_COLLATION, Index, MAX_NAME, TableDef};
pub use value::{Type, Value};

use crate::block_store::BlockStore;
use crate::btree::RecordKey;
use crate::collections;
use crate::magoi;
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
/// Cheap to clone. A transaction's first edit of a table checks that the table is in
/// its tree as the handle has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    id: u32,
    schema: Arc<Schema>,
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

    /// The columns, in order.
    pub fn columns(&self) -> &[Column] {
        &self.schema.columns
    }

    /// The indexes, in the order defined, each with its slots' form decided.
    pub fn indexes(&self) -> impl Iterator<Item = &Index> {
        self.schema.indexes.iter().map(|i| &i.def)
    }

    /// The id of the column named `name`.
    pub fn column_id(&self, name: &str) -> Option<u16> {
        self.schema.position(name).map(|i| self.schema.ids[i])
    }

    fn shape(&self) -> Shape {
        self.schema.shape(self.id)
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

/// The longest row entry, in bytes, without the `0xFF` that ends it: the row id, the
/// version, the null bits and the values, escaped. It is `DelimitedList`'s default
/// entry limit, so a search of the rows record reads small entries.
pub const MAX_ROW: usize = collections::DEFAULT_MAX_ENTRY_LEN;

/// The longest TEXT or BLOB value kept in its row, in bytes. A longer one is always
/// stored large, in a record of its own.
pub const INLINE_MAX: usize = 255;

/// The kinds of record a table has, the `kind` byte of its keys.
pub(crate) mod kind {
    pub(crate) const SCHEMA: u8 = 0;
    pub(crate) const SEQUENCE: u8 = 1;
    pub(crate) const ROWS: u8 = 2;
    pub(crate) const INDEX: u8 = 3;
    pub(crate) const LARGE: u8 = 4;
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

/// The key of a table's rows record.
pub(crate) fn rows_key(table: u32) -> RecordKey {
    key(table, kind::ROWS, 0, 0)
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

/// Every key of a table, schema to large values.
pub(crate) fn table_keys(table: u32) -> RangeInclusive<RecordKey> {
    let first = u128::from(table) << 96;
    RecordKey::from_u128(first)..=RecordKey::from_u128(first | ((1 << 96) - 1))
}

/// The model's own refusals, each inside a [`magoi::Error::Model`].
#[derive(Debug)]
pub enum Error {
    /// A row that does not fit in [`MAX_ROW`] bytes even with every TEXT and BLOB
    /// value stored large. `len` is its length then.
    RowTooLong { len: usize, limit: usize },
    /// A value whose type is not its column's.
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
    /// A table definition with two columns of this name.
    DuplicateColumn(String),
    /// A collation the handle's set does not have.
    NoCollation(String),
    /// No column of this name: in `update`, or in an index's definition.
    NoColumn(String),
    /// No index of this name.
    NoIndex(String),
    /// A unique index already holds the key for the row named here.
    Duplicate { index: String, row: u64 },
    /// `update`: the table has no row of this id.
    NoRow(u64),
    /// `update`: the row of this id is at its last version.
    LastVersion(u64),
    /// `insert` or `Db::reserve_ids`: the last attempt at a lease of row ids ended in
    /// doubt. Nothing of the caller's transaction was sent; it may be committed later,
    /// once a lease goes through.
    LeaseInDoubt,
    /// `commit`: a call of this transaction failed part way, and may have left a record
    /// edited without its log entry, so the transaction cannot be committed. The call
    /// itself returned what failed.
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
    pub fn of(err: &magoi::Error) -> Option<&Error> {
        match err {
            magoi::Error::Model(inner) => inner.downcast_ref(),
            _ => None,
        }
    }

    fn malformed(key: RecordKey, why: &'static str) -> magoi::Error {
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
            Error::NoIndex(name) => write!(f, "no index {name:?}"),
            Error::Duplicate { index, row } => {
                write!(f, "the unique index {index:?} holds the key for row {row}")
            }
            Error::NoRow(row) => write!(f, "no row {row}"),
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

impl From<Error> for magoi::Error {
    fn from(err: Error) -> Self {
        magoi::Error::Model(Box::new(err))
    }
}

/// A collection's error: the error of the shared interface inside it as it is, and any
/// other as [`Error::Stored`].
fn stored(err: collections::Error) -> magoi::Error {
    match err {
        collections::Error::Magoi(err) => err,
        err => Error::Stored(err).into(),
    }
}
