//! The reference model, the type `"named"` (`docs/data-model-plan.md`, section 14):
//! records by key, which merge record by record, appends included.
//!
//! ```no_run
//! use magoidb::{Engine, LocalConfig, RecordKey, TreeCaps};
//! use magoidb::engine::Error;
//! use magoidb::model::{self, named};
//!
//! let config = LocalConfig {
//!     registry: model::registry(),
//!     ..LocalConfig::default()
//! };
//! let engine = Engine::local("data", config)?;
//! engine.create_partition("db1", named::KIND, TreeCaps::DEFAULT)?;
//! let db1 = engine.partition("db1")?;
//!
//! let mut tx = named::begin(&db1)?;
//! tx.append(RecordKey::from_u128(7), b"Hello!")?;
//! tx.commit()?;
//! # Ok::<_, Error>(())
//! ```
//!
//! **The client side.** [`begin`] gives a [`Tx`], a handle over a tree transaction:
//! the calls of [`engine::Tx`], with the model's one key rule, that the
//! [`SYSTEM_KEYS`] hold the model's metadata, so an edit of one is
//! refused ([`Error::SystemKey`]) and `keys` leaves them out. Any other key can be
//! edited, so a record needs no name, and collections and code that chooses its own
//! keys work on the handle. `commit` writes the write set, at [`WRITE_SET`]: a
//! [`Change`] for each record the transaction edited, from its edit
//! log. A rejected commit goes back to the caller as it is: the model runs nothing
//! again ([`Backoff`](super::Backoff) is there for a loop of the caller's own).
//!
//! **The merge function** reads the proposal's write set, and merges the records it
//! declares with the library's record-level merge ([`Merge::check`] and
//! [`Merge::apply`]). A proposal built on the head is accepted. A write set that does
//! not decode is a conflict with no detail, and one that names a system key a conflict
//! with that key as the detail. The merged entry's write set is the proposal's, taken
//! by graft, unless a record was grafted: then it is written again with each grafted
//! append's `from` set to where its bytes landed, so every entry's write set describes
//! its difference from the entry before.
//!
//! **Names.** A catalog of names over the records: [`Tx::create`] adds a name, and
//! returns its record's key, which is always the name's hash ([`key_of`]);
//! [`Tx::delete_name`] removes a name and its record; [`Tx::open`] gives a name's key
//! and makes the transaction rely on the name; [`Tx::lookup`] gives it without that;
//! [`Tx::names`] lists them. A name can be created once and deleted once: each call
//! is logged in the operation log, at [`LOG`], and the merge replays the log on the
//! head's catalog, so a name created by two clients, or deleted by two, is refused to
//! the second, as a violation whose detail is `[kind u8][name]` (the entry's kind:
//! 0 `create`, 1 `delete_name`, 2 `open`). The catalog, at [`CATALOG`], is a
//! [`CollatedStringSet`] of the names, byte-wise; a name is a `&str` of at most
//! [`MAX_NAME`] bytes. The rules are written once, over [`Edit`], and run by the
//! client on its tree and by the replay on the merged one.
//!
//! **Errors.** Every call returns [`engine::Error`], so that the handle is an
//! [`Edit`]. The model's own refusals are an [`Error`] inside [`engine::Error::Model`],
//! which [`Error::of`] finds.

use std::collections::BTreeSet;
use std::fmt;
use std::io::Read;
use std::ops::{Bound, RangeBounds};

use super::{
    Change, Entry, Log, Merge, Model, Replayed, SYSTEM_KEYS, Stop, decode_write_set,
    encode_write_set, is_system_key, replay,
};
use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError, RecordKey};
use crate::collections::{self, Bytewise, CollatedStringSet, StringEntries};
use crate::engine::{
    self, Appender, Connector, Edit, Head, Keys, LocalConnector, Partition, Record, RecordMut,
    Snapshot, Store,
};
use crate::partition::merge::{Decision, MergeFunction, Proposal};

/// The type string.
pub const KIND: &str = "named";

/// Where a commit writes what it changed, as a write set: the last system key. Each
/// commit overwrites it.
pub const WRITE_SET: RecordKey = RecordKey::from_u128(u128::MAX);

/// Where a commit writes its operation log. Each commit overwrites it, or removes it.
pub const LOG: RecordKey = RecordKey::from_u128(u128::MAX - 1);

/// The catalog of names.
pub const CATALOG: RecordKey = RecordKey::from_u128(u128::MAX - 2);

/// Where a commit writes its stamp: the index of the entry it was built on, 8 bytes
/// little-endian. The merge refuses a proposal whose stamp is not its base's index. A
/// commit made with a bare tree transaction writes none, and its tree still holds the
/// stamp, write set and log of the commit that made its base, which the merge would
/// otherwise take as its own; so such a commit is refused, on the head and off it.
pub const STAMP: RecordKey = RecordKey::from_u128(u128::MAX - 3);

/// Writes a proposal's metadata into a bare tree, as the handle's commit writes it:
/// the write set of `changes`, the stamp of the base at index `base`, and no log. For
/// the tests and the load tool, which build proposals by hand.
pub fn write_metadata<S: BlockStore>(
    tree: &mut BTree<S>,
    base: u64,
    changes: &[(RecordKey, Change)],
) -> Result<(), BTreeError> {
    super::write_write_set(tree, WRITE_SET, changes)?;
    let len = tree.record_len(STAMP)?;
    tree.replace(STAMP, 0, len, &base.to_le_bytes())?;
    let len = tree.record_len(LOG)?;
    tree.replace(LOG, 0, len, &[])
}

/// The longest name, in bytes, so that a violation's detail, the name after one byte,
/// fits [`MAX_DETAIL`](crate::wire::partition::MAX_DETAIL).
pub const MAX_NAME: usize = 1023;

/// The model's own refusals, each inside a [`engine::Error::Model`].
#[derive(Debug)]
pub enum Error {
    /// An edit named one of the system keys, which the model keeps for its metadata.
    SystemKey(RecordKey),
    /// [`begin`], [`view`] or [`view_at`] was given a partition of another type,
    /// named here.
    WrongType(String),
    /// [`Tx::create`]: the name is in the catalog, or its key holds a record.
    Exists(String),
    /// [`Tx::open`] or [`Tx::delete_name`]: the name is not in the catalog.
    Missing(String),
    /// A name over [`MAX_NAME`] bytes.
    NameTooLong { len: usize, limit: usize },
    /// The catalog does not read as a set of names.
    Catalog(collections::Error),
    /// [`Tx::commit`]: a name call of this transaction failed part way, and may have
    /// left the catalog edited without its log entry, so the transaction cannot be
    /// committed. The call itself returned what failed.
    Interrupted,
}

impl Error {
    /// The model's error inside `err`, if it holds one.
    pub fn of(err: &engine::Error) -> Option<&Error> {
        match err {
            engine::Error::Model(inner) => inner.downcast_ref(),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::SystemKey(key) => write!(f, "{key} is a system key"),
            Error::WrongType(kind) => write!(f, "a partition of type {kind:?}, not {KIND:?}"),
            Error::Exists(name) => write!(f, "the name {name:?} exists"),
            Error::Missing(name) => write!(f, "no name {name:?}"),
            Error::NameTooLong { len, limit } => {
                write!(f, "a name of {len} bytes, over {limit}")
            }
            Error::Catalog(err) => write!(f, "the catalog: {err}"),
            Error::Interrupted => write!(f, "a name call of the transaction failed part way"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Error> for engine::Error {
    fn from(err: Error) -> Self {
        engine::Error::Model(Box::new(err))
    }
}

/// Refuses a system key.
fn check_key(key: RecordKey) -> Result<(), engine::Error> {
    if is_system_key(key) {
        return Err(Error::SystemKey(key).into());
    }
    Ok(())
}

/// Refuses a partition of another type.
fn check_type<C: Connector>(partition: &Partition<C>) -> Result<(), engine::Error> {
    if partition.kind() != KIND {
        return Err(Error::WrongType(partition.kind().to_string()).into());
    }
    Ok(())
}

/// The highest key that is not a system key.
const LAST_KEY: RecordKey = RecordKey::from_u128(*SYSTEM_KEYS.start() - 1);

/// `range`, ended before the system keys.
fn below_system(range: impl RangeBounds<RecordKey>) -> (Bound<RecordKey>, Bound<RecordKey>) {
    let last = LAST_KEY;
    let end = match range.end_bound() {
        Bound::Included(&end) | Bound::Excluded(&end) if end > last => Bound::Included(last),
        Bound::Unbounded => Bound::Included(last),
        bound => bound.cloned(),
    };
    (range.start_bound().cloned(), end)
}

/// A handle found by its key, if it is not on a system key, ended before the system keys.
fn first_below_system<S: BlockStore>(record: Option<Record<'_, S>>) -> Option<Record<'_, S>> {
    let record = record.filter(|record| record.key() <= LAST_KEY)?;
    Some(record.ending_at(LAST_KEY))
}

/// The FNV-1a offset basis at 128 bits.
const FNV_OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;

/// The FNV prime at 128 bits: 2^88 + 2^8 + 0x3b.
const FNV_PRIME: u128 = (1 << 88) + (1 << 8) + 0x3b;

/// The key of a name's record: the name's FNV-1a hash at 128 bits, with its top bit
/// cleared if it falls among the system keys. Stored keys depend on it, so it never
/// changes. FNV does not resist names chosen to collide: the 128 bits guard against
/// accident only.
pub fn key_of(name: &str) -> RecordKey {
    let mut hash = FNV_OFFSET;
    for &byte in name.as_bytes() {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    if SYSTEM_KEYS.contains(&hash) {
        hash &= !(1 << 127);
    }
    RecordKey::from_u128(hash)
}

/// The catalog: a set of the names, byte-wise, with entries of at most [`MAX_NAME`]
/// bytes.
pub(crate) fn catalog() -> CollatedStringSet<Bytewise> {
    CollatedStringSet::at(CATALOG, Bytewise).max_entry_len(MAX_NAME)
}

/// Refuses a name over [`MAX_NAME`] bytes.
fn check_name(name: &str) -> Result<(), engine::Error> {
    if name.len() > MAX_NAME {
        return Err(Error::NameTooLong {
            len: name.len(),
            limit: MAX_NAME,
        }
        .into());
    }
    Ok(())
}

/// A catalog error on the client: the error of the shared interface inside it as it
/// is, and any other as [`Error::Catalog`].
fn catalog_error(err: collections::Error) -> engine::Error {
    match err {
        collections::Error::Engine(err) => err,
        err => Error::Catalog(err).into(),
    }
}

// The name rules, written once over `Edit`: the client runs them on its tree, and the
// replay on the merged one. Each answers whether the rule held; the caller turns a
// refusal into its own error.

/// Adds `name`, unless it is in the catalog or `held`, its key holding a record.
fn create_in(e: &mut impl Edit, name: &str, held: bool) -> Result<bool, collections::Error> {
    if held || catalog().contains(&*e, name)? {
        return Ok(false);
    }
    catalog().insert(e, name)
}

/// Removes `name`, if it is in the catalog.
fn delete_in(e: &mut impl Edit, name: &str) -> Result<bool, collections::Error> {
    catalog().remove(e, name)
}

/// Whether `name` is in the catalog.
fn open_in(s: &impl Snapshot, name: &str) -> Result<bool, collections::Error> {
    catalog().contains(s, name)
}

/// An entry of the operation log: what a transaction did to the names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op {
    /// An action: the name was created.
    Create(String),
    /// An action: the name was deleted.
    Delete(String),
    /// An assertion: the transaction relied on the name.
    Open(String),
}

impl Op {
    fn kind(&self) -> u8 {
        match self {
            Op::Create(_) => 0,
            Op::Delete(_) => 1,
            Op::Open(_) => 2,
        }
    }

    fn name(&self) -> &str {
        match self {
            Op::Create(name) | Op::Delete(name) | Op::Open(name) => name,
        }
    }

    /// The violation of this entry: `[kind u8][name]`.
    fn violation(&self) -> Stop {
        let mut detail = vec![self.kind()];
        detail.extend_from_slice(self.name().as_bytes());
        Stop::Violation(detail)
    }
}

/// `[kind u8][name]`. A name over [`MAX_NAME`] bytes, or not UTF-8, does not decode, so
/// a violation's detail always fits.
impl Entry for Op {
    fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.kind());
        out.extend_from_slice(self.name().as_bytes());
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (&kind, name) = bytes.split_first()?;
        if name.len() > MAX_NAME {
            return None;
        }
        let name = String::from_utf8(name.to_vec()).ok()?;
        match kind {
            0 => Some(Op::Create(name)),
            1 => Some(Op::Delete(name)),
            2 => Some(Op::Open(name)),
            _ => None,
        }
    }
}

/// A transaction on the head of a `named` partition.
pub fn begin<C: Connector>(partition: &Partition<C>) -> Result<Tx<C>, engine::Error> {
    check_type(partition)?;
    Ok(Tx {
        tx: partition.begin()?,
        log: Log::new(LOG),
        deleted: Vec::new(),
        interrupted: false,
    })
}

/// A view at the head of a `named` partition.
pub fn view<C: Connector>(partition: &Partition<C>) -> Result<View<C>, engine::Error> {
    check_type(partition)?;
    Ok(View {
        view: partition.view()?,
    })
}

/// A view at the committed entry `index` of a `named` partition.
pub fn view_at<C: Connector>(
    partition: &Partition<C>,
    index: u64,
) -> Result<View<C>, engine::Error> {
    check_type(partition)?;
    Ok(View {
        view: partition.view_at(index)?,
    })
}

/// A transaction of the reference model: a tree transaction ([`engine::Tx`]) with the
/// model's key rule. Its `commit` finishes the log and writes the write set and the
/// commit stamp. Dropping it discards it.
pub struct Tx<C: Connector = LocalConnector> {
    tx: engine::Tx<C>,
    log: Log<Op>,
    /// The key of each name deleted, which the commit declares as replaced.
    deleted: Vec<RecordKey>,
    /// Whether a name call failed part way: `commit` refuses the transaction.
    interrupted: bool,
}

impl<C: Connector> Tx<C> {
    /// The entry the transaction started from.
    pub fn base(&self) -> Head {
        self.tx.base()
    }

    pub fn partition(&self) -> &Partition<C> {
        self.tx.partition()
    }

    /// The record's length, with this transaction's changes. System keys can be read.
    pub fn len(&self, key: RecordKey) -> Result<u64, engine::Error> {
        self.tx.len(key)
    }

    /// The whole record, with this transaction's changes. Empty for a missing record.
    /// System keys can be read.
    pub fn get(&self, key: RecordKey) -> Result<Vec<u8>, engine::Error> {
        self.tx.get(key)
    }

    /// Replaces the whole record with `bytes`. Empty `bytes` removes it.
    pub fn put(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), engine::Error> {
        check_key(key)?;
        self.tx.put(key, bytes)
    }

    /// Removes the record. Removing a missing record does nothing.
    pub fn remove(&mut self, key: RecordKey) -> Result<(), engine::Error> {
        self.put(key, &[])
    }

    /// Inserts `bytes` at `offset`. An insert at the record's length is an ordinary
    /// change, which conflicts with another client's change to the record.
    pub fn insert(
        &mut self,
        key: RecordKey,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), engine::Error> {
        check_key(key)?;
        self.tx.insert(key, offset, bytes)
    }

    /// Removes `n` bytes from `offset`. They must be within the record.
    pub fn delete(&mut self, key: RecordKey, offset: u64, n: u64) -> Result<(), engine::Error> {
        check_key(key)?;
        self.tx.delete(key, offset, n)
    }

    /// Replaces the `bytes.len()` bytes from `offset`, which must all be in the
    /// record.
    pub fn overwrite(
        &mut self,
        key: RecordKey,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), engine::Error> {
        check_key(key)?;
        self.tx.overwrite(key, offset, bytes)
    }

    /// Adds `bytes` at the record's end, as an explicit append, which merges with other
    /// clients' appends to the record: if another commit appended to it first, these
    /// bytes land after that commit's. So where they land is known only from the new
    /// head, or from the write set of the entry committed. A record that this
    /// transaction also changes in any other way is an ordinary change.
    pub fn append(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), engine::Error> {
        check_key(key)?;
        self.tx.append(key, bytes)
    }

    /// Packs the record into full leaves, with the same bytes, and returns whether it
    /// changed anything. It merges with appends other clients committed meanwhile:
    /// their bytes follow the compacted ones. A record this transaction also changes in
    /// any other way is an ordinary change.
    pub fn compact(&mut self, key: RecordKey) -> Result<bool, engine::Error> {
        check_key(key)?;
        self.tx.compact(key)
    }

    /// A handle whose `Write` makes explicit appends to the record, as
    /// [`append`](Self::append) does.
    pub fn appender(&mut self, key: RecordKey) -> Result<Appender<'_, C>, engine::Error> {
        check_key(key)?;
        self.tx.appender(key)
    }

    /// A read-only handle on a record, at position 0. System keys can be read.
    pub fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, engine::Error> {
        Ok(self.tx.record(key)?.ending_at(LAST_KEY))
    }

    /// A read-only handle on the first record whose key is `key` or above, at position 0,
    /// this transaction's changes included, or `None` if there is none.
    /// [`Record::next_record`](engine::Record::next_record) goes on from there. Neither
    /// goes on to a system key.
    pub fn record_from(
        &self,
        key: RecordKey,
    ) -> Result<Option<Record<'_, Store<C>>>, engine::Error> {
        Ok(first_below_system(self.tx.record_from(key)?))
    }

    /// A handle that reads and writes a record, at position 0. Its `append` is an
    /// explicit append; a write at the end is an ordinary change.
    pub fn record_mut(&mut self, key: RecordKey) -> Result<RecordMut<'_, C>, engine::Error> {
        check_key(key)?;
        self.tx.record_mut(key)
    }

    /// The keys of the records in `range`, in order, this transaction's changes
    /// included, without system keys.
    pub fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Store<C>> {
        self.tx.keys(below_system(range))
    }

    /// Adds `name` to the catalog, and returns its record's key, [`key_of`]`(name)`.
    /// Refused as [`Error::Exists`] if the name is in the catalog, or its key holds a
    /// record. Logged, so that the merge refuses it if another commit created the
    /// name first.
    pub fn create(&mut self, name: &str) -> Result<RecordKey, engine::Error> {
        check_name(name)?;
        let key = key_of(name);
        let held = self.tx.len(key)? > 0;
        self.steps(|tx, log| {
            if !create_in(tx, name, held).map_err(catalog_error)? {
                return Err(Error::Exists(name.to_string()).into());
            }
            log.push(tx, &Op::Create(name.to_string()))?;
            Ok(key)
        })
    }

    /// The key of `name`'s record, and the transaction relies on the name: its commit
    /// is refused if another commit deleted it first. Refused as [`Error::Missing`] if
    /// the name is not in the catalog.
    pub fn open(&mut self, name: &str) -> Result<RecordKey, engine::Error> {
        check_name(name)?;
        if !open_in(&self.tx, name).map_err(catalog_error)? {
            return Err(Error::Missing(name.to_string()).into());
        }
        self.steps(|tx, log| log.push(tx, &Op::Open(name.to_string())))?;
        Ok(key_of(name))
    }

    /// The key of `name`'s record, if the name is in the catalog. Unlike
    /// [`open`](Self::open), the transaction does not rely on the name.
    pub fn lookup(&self, name: &str) -> Result<Option<RecordKey>, engine::Error> {
        check_name(name)?;
        Ok(open_in(&self.tx, name)
            .map_err(catalog_error)?
            .then(|| key_of(name)))
    }

    /// Removes `name` from the catalog, and its record. Refused as
    /// [`Error::Missing`] if the name is not in the catalog. Logged, so that the merge
    /// refuses it if another commit deleted the name first; and the commit declares
    /// the record's key, even if the record was empty, so that it conflicts with
    /// another client's change to the record. (Named `delete_name`, since `delete`
    /// removes bytes of a record.)
    pub fn delete_name(&mut self, name: &str) -> Result<(), engine::Error> {
        check_name(name)?;
        let key = key_of(name);
        self.steps(|tx, log| {
            if !delete_in(tx, name).map_err(catalog_error)? {
                return Err(Error::Missing(name.to_string()).into());
            }
            tx.put(key, &[])?;
            log.push(tx, &Op::Delete(name.to_string()))
        })?;
        self.deleted.push(key);
        Ok(())
    }

    /// Runs the steps of a name call that edit the transaction. If one fails, other
    /// than with the model's own refusal (which edits nothing), the transaction may
    /// hold part of the call, a catalog edited without its log entry, say, so its
    /// commit is refused from then on.
    fn steps<T>(
        &mut self,
        f: impl FnOnce(&mut engine::Tx<C>, &mut Log<Op>) -> Result<T, engine::Error>,
    ) -> Result<T, engine::Error> {
        let result = f(&mut self.tx, &mut self.log);
        if let Err(err) = &result
            && !matches!(Error::of(err), Some(Error::Exists(_) | Error::Missing(_)))
        {
            self.interrupted = true;
        }
        result
    }

    /// The names in the catalog, in byte order, from `from` on.
    pub fn names(&self, from: &str) -> Result<Names<'_, Store<C>>, engine::Error> {
        names_in(&self.tx, from)
    }

    /// The address of the set's partition client, for the tests.
    #[cfg(test)]
    pub(crate) fn partition_client_address(&self) -> crate::wire::NodeId {
        self.tx.partition_client_address()
    }

    /// Commits the transaction as one entry, and returns the new head, whose root may
    /// be a merged one.
    ///
    /// A transaction that changed nothing returns its base and sends nothing.
    /// Otherwise it writes the write set, then commits. A rejection loses the changes,
    /// and returns the new head to start again from; a commit in doubt must be resumed
    /// with [`Partition::resume`], never redone. A transaction in which a name call
    /// failed part way is refused as [`Error::Interrupted`], and nothing is sent. One
    /// with a failed edit of its tree, through the transaction or a record handle, is
    /// refused with an error, the first failed edit's, as [`engine::Tx::commit`] refuses
    /// it, and nothing is sent.
    pub fn commit(self) -> Result<Head, engine::Error> {
        let Tx {
            mut tx,
            mut log,
            deleted,
            interrupted,
        } = self;
        if interrupted {
            return Err(Error::Interrupted.into());
        }
        if tx.has_pending() {
            log.finish(&mut tx)?;
            let mut changes = super::changes(&tx)?;
            // The model's own metadata: the merge writes it itself. The catalog is
            // rebuilt by the replay of the log.
            changes.retain(|(key, _)| ![WRITE_SET, LOG, CATALOG, STAMP].contains(key));
            changes.extend(deleted.into_iter().map(|key| (key, Change::Replaced)));
            tx.put(WRITE_SET, &encode_write_set(&changes))?;
            let base = tx.base().index;
            tx.put(STAMP, &base.to_le_bytes())?;
        }
        tx.commit()
    }
}

impl<C: Connector> fmt::Debug for Tx<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("named::Tx").field("tx", &self.tx).finish()
    }
}

/// Reads include the transaction's own edits so far.
impl<C: Connector> Snapshot for Tx<C> {
    type Store = Store<C>;

    fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, engine::Error> {
        Tx::record(self, key)
    }

    fn len(&self, key: RecordKey) -> Result<u64, engine::Error> {
        Tx::len(self, key)
    }

    fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, Store<C>>>, engine::Error> {
        Tx::record_from(self, key)
    }

    fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Store<C>> {
        Tx::keys(self, range)
    }
}

/// With the model's key rule: an edit of a system key is refused.
impl<C: Connector> Edit for Tx<C> {
    fn put(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), engine::Error> {
        Tx::put(self, key, bytes)
    }

    fn insert(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), engine::Error> {
        Tx::insert(self, key, offset, bytes)
    }

    fn delete(&mut self, key: RecordKey, offset: u64, n: u64) -> Result<(), engine::Error> {
        Tx::delete(self, key, offset, n)
    }

    fn overwrite(
        &mut self,
        key: RecordKey,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), engine::Error> {
        Tx::overwrite(self, key, offset, bytes)
    }

    fn append(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), engine::Error> {
        Tx::append(self, key, bytes)
    }

    fn compact(&mut self, key: RecordKey) -> Result<bool, engine::Error> {
        Tx::compact(self, key)
    }
}

/// A read-only view of a `named` partition at one committed entry: a [`engine::View`]
/// whose `keys` leaves the system keys out.
pub struct View<C: Connector = LocalConnector> {
    view: engine::View<C>,
}

impl<C: Connector> View<C> {
    /// The entry the view reads.
    pub fn head(&self) -> Head {
        self.view.head()
    }

    pub fn partition(&self) -> &Partition<C> {
        self.view.partition()
    }

    /// The record's length. 0 for a missing record.
    pub fn len(&self, key: RecordKey) -> Result<u64, engine::Error> {
        self.view.len(key)
    }

    /// The whole record. Empty for a missing record.
    pub fn get(&self, key: RecordKey) -> Result<Vec<u8>, engine::Error> {
        self.view.get(key)
    }

    /// A read-only handle on a record, at position 0.
    pub fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, engine::Error> {
        Ok(self.view.record(key)?.ending_at(LAST_KEY))
    }

    /// A read-only handle on the first record whose key is `key` or above, at position 0,
    /// or `None` if there is none.
    /// [`Record::next_record`](engine::Record::next_record) goes on from there. Neither
    /// goes on to a system key.
    pub fn record_from(
        &self,
        key: RecordKey,
    ) -> Result<Option<Record<'_, Store<C>>>, engine::Error> {
        Ok(first_below_system(self.view.record_from(key)?))
    }

    /// The keys of the records in `range`, in order, without system keys.
    pub fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Store<C>> {
        self.view.keys(below_system(range))
    }

    /// The key of `name`'s record, if the name is in the catalog.
    pub fn lookup(&self, name: &str) -> Result<Option<RecordKey>, engine::Error> {
        check_name(name)?;
        Ok(open_in(&self.view, name)
            .map_err(catalog_error)?
            .then(|| key_of(name)))
    }

    /// The names in the catalog, in byte order, from `from` on.
    pub fn names(&self, from: &str) -> Result<Names<'_, Store<C>>, engine::Error> {
        names_in(&self.view, from)
    }
}

fn names_in<'s, S: Snapshot>(s: &'s S, from: &str) -> Result<Names<'s, S::Store>, engine::Error> {
    Ok(Names {
        entries: catalog().iter_from(s, from).map_err(catalog_error)?,
    })
}

/// The names of a catalog, in byte order. Each item is a `Result`; after an error it
/// ends.
pub struct Names<'a, S: BlockStore> {
    entries: StringEntries<'a, String, S>,
}

impl<S: BlockStore> Iterator for Names<'_, S> {
    type Item = Result<String, engine::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(self.entries.next()?.map_err(catalog_error))
    }
}

impl<S: BlockStore> fmt::Debug for Names<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Names").finish_non_exhaustive()
    }
}

impl<C: Connector> fmt::Debug for View<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("named::View")
            .field("view", &self.view)
            .finish()
    }
}

impl<C: Connector> Snapshot for View<C> {
    type Store = Store<C>;

    fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, engine::Error> {
        View::record(self, key)
    }

    fn len(&self, key: RecordKey) -> Result<u64, engine::Error> {
        View::len(self, key)
    }

    fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, Store<C>>>, engine::Error> {
        View::record_from(self, key)
    }

    fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Store<C>> {
        View::keys(self, range)
    }
}

/// The model, and its merge function.
#[derive(Debug, Clone, Copy, Default)]
pub struct Named;

impl Model for Named {
    const KIND: &'static str = KIND;

    fn merge_function<S: BlockStore + 'static>() -> Box<dyn MergeFunction<S>> {
        Box::new(Named)
    }
}

impl<S: BlockStore> MergeFunction<S> for Named {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        Stop::into_decision(merge(&mut Merge::new(job, tree)))
    }
}

fn merge<S: BlockStore>(merge: &mut Merge<'_, S>) -> Result<Decision, Stop> {
    // A commit made through the handle carries its base's index. One without it was
    // made with a bare tree transaction, whose metadata is its base's.
    let mut stamp = Vec::new();
    merge.proposal().record(STAMP)?.read_to_end(&mut stamp)?;
    if stamp != merge.job().base.0.to_le_bytes() {
        return Err(Stop::Violation(Vec::new()));
    }
    let mut bytes = Vec::new();
    merge
        .proposal()
        .record(WRITE_SET)?
        .read_to_end(&mut bytes)?;
    let changes = decode_write_set(&bytes).ok_or(Stop::Violation(Vec::new()))?;
    if let Some(&(key, _)) = changes.iter().find(|(k, _)| is_system_key(*k)) {
        return Err(Stop::conflict(key));
    }
    if merge.job().base_is_head() {
        return Ok(Decision::Accept);
    }
    // The log first, so that a violation, which names what went wrong, is reported
    // ahead of a record's conflict. It also stores the merged log, and clears a log
    // the head holds when the proposal has none.
    let declared: BTreeSet<RecordKey> = changes.iter().map(|&(key, _)| key).collect();
    let mut removed = BTreeSet::new();
    replay(merge, LOG, |merge, op: Op| match &op {
        Op::Create(name) => {
            let key = key_of(name);
            // The head's record at the name's key does not count if the record-level
            // merge decides it: if an earlier `Delete` of this log removed it (a name
            // deleted and created again), or if the proposal declares the key and the
            // head left the record as it was in the base (a record with no name
            // removed before the name was created, which the client's own check, on its
            // own tree, allowed). Either way the record is the proposal's if the head
            // did not change it, and a conflict if it did.
            let held = merge.head().len(key)? > 0
                && !removed.contains(&key)
                && !(declared.contains(&key) && merge.unchanged(key)?);
            if !create_in(merge, name, held)? {
                return Err(op.violation());
            }
            Ok(Replayed::Keep)
        }
        // The record is guarded by the write set, which names its key.
        Op::Delete(name) => {
            if !delete_in(merge, name)? {
                return Err(op.violation());
            }
            removed.insert(key_of(name));
            Ok(Replayed::Keep)
        }
        Op::Open(name) => {
            if !open_in(merge, name)? {
                return Err(op.violation());
            }
            Ok(Replayed::Drop)
        }
    })?;
    // Every record is checked before anything changes. The check reads the base, the
    // head and the proposal, not the merged tree, so the replay changes nothing it
    // sees.
    let steps = merge.check(&changes)?;
    let landed = merge.apply(&changes, &steps)?;
    if landed.grafted {
        merge.put(WRITE_SET, &encode_write_set(&landed.changes))?;
    } else {
        merge.take(WRITE_SET)?;
    }
    merge.take(STAMP)?;
    Ok(Decision::Merge)
}
