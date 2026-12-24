//! The client API: a system handle, partitions, transactions and record handles,
//! over the partition service, the block client and the B-tree
//! (`docs/client-api-plan.md`).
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
//! let key = RecordKey::from_u128(7);
//!
//! // Applications go through a data model's handle, here the reference model's.
//! let mut tx = named::begin(&db1)?;
//! tx.put(key, b"hello")?;
//! tx.commit()?;
//!
//! let view = named::view(&db1)?;
//! assert_eq!(view.get(key)?, b"hello");
//! # Ok::<_, Error>(())
//! ```
//!
//! This layer is the tree transaction: a tree opened at a partition's head, edited in
//! memory and committed as one entry. It knows nothing of a partition's type or of how
//! keys are laid out, and runs nothing again: a data model ([`model`](crate::model))
//! gives the application its API and the type its merge function.
//!
//! Every call blocks. No lock is held across a blocking call: each transaction takes
//! a whole set of clients from a pool, and gives it back when it ends.

mod error;
mod local;
mod pool;
mod record;
mod reshape;
pub(crate) mod shape;
mod sweeper;
mod tx;
mod upload;
mod view;

#[cfg(test)]
mod tests;

use std::fmt;
use std::ops::RangeBounds;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub use crate::block_store::{BlockStore, ClientConfig};
pub use crate::btree::{BTreeError, RecordKey, StopFlag, StopReason};
pub use crate::partition::{
    CommitRejection, Head, PartitionClientConfig, PartitionError, PendingCommit, Registry, TreeCaps,
};
pub use crate::reclaim::{
    GroupSpace, Keep, KeptSnapshot, PartitionRetention, PartitionSpace, Picked, ReclaimConfig,
    Retention, RetentionChange, SnapshotSpan, Snapshots, Space,
};
pub use crate::wire::Time;
pub use error::Error;
pub use local::{LocalConfig, LocalConnector};
pub use record::{Appender, Record, RecordMut};
pub use reshape::{Reshaped, ShapeReport, reshape, shape_of};
pub use shape::Shape;
pub use sweeper::{Kept, RetentionReport};
pub use tx::{EditKind, Tx};
pub use upload::{Upload, Uploaded};
pub use view::{Keys, View};

use crate::block_store::ClusterBlockStore;
use crate::btree::BTreeConfig;
use crate::partition::{PartitionInfo, tree_config};
use crate::transport::Endpoint;
use crate::wire::NodeId;
use pool::{ClientSet, Lease};

/// How a [`Engine`] reaches a system: it gives out endpoints and says where the lookup
/// service is.
pub trait Connector: Send + Sync + 'static {
    type Endpoint: Endpoint + Send + 'static;

    /// A new endpoint at an address no one else uses, and that no endpoint used
    /// before.
    fn endpoint(&self) -> Self::Endpoint;

    /// Where the lookup service is.
    fn lookup(&self) -> NodeId;

    /// Where the system's sweeper is, if one runs. It says what space is used for.
    fn sweeper(&self) -> Option<NodeId> {
        None
    }

    /// Closes an address that [`endpoint`](Self::endpoint) gave out, once its endpoint
    /// is dropped.
    fn release(&self, id: NodeId);
}

/// What records can be read from: a transaction, whose reads include its own edits so
/// far, a view, or a version of a tree in a merge function. Code that only reads takes
/// `&impl Snapshot`, so that it works on all of them.
///
/// Implemented by [`Tx`] and [`View`], and by the model library's
/// [`At`](crate::model::At) and [`Merge`](crate::model::Merge).
pub trait Snapshot {
    /// The block store the snapshot's tree reads from.
    type Store: BlockStore;

    /// A read-only handle on a record, at position 0. A missing record reads as empty.
    /// System keys can be read.
    fn record(&self, key: RecordKey) -> Result<Record<'_, Self::Store>, Error>;

    /// The record's length. 0 for a missing record.
    fn len(&self, key: RecordKey) -> Result<u64, Error> {
        Ok(self.record(key)?.len())
    }

    /// A read-only handle on the first record whose key is `key` or above, at position 0,
    /// or `None` if there is none. [`Record::next_record`] goes on from there. A model's
    /// handle may leave out keys it reserves, as for [`keys`](Self::keys); `next_record` does
    /// so only for the models of this crate, as it says.
    fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, Self::Store>>, Error> {
        let next = self.keys(key..).next().transpose()?;
        next.map(|key| self.record(key)).transpose()
    }

    /// The keys of the records in `range`, in order. A model's handle may leave out
    /// keys it reserves, by ending the range early.
    fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Self::Store>;
}

/// What records can be edited through: a transaction, or the tree a merge function
/// builds. Code that edits takes `&mut impl Edit`, so that the same code runs on the
/// client and in the merge. Every call is one edit of the tree.
///
/// Implemented by [`Tx`] and by the model library's [`Merge`](crate::model::Merge).
pub trait Edit: Snapshot {
    /// Replaces the whole record with `bytes`. Empty `bytes` removes it.
    fn put(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error>;

    /// Inserts `bytes` at `offset`, from 0 to the record's length.
    fn insert(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error>;

    /// Removes `n` bytes from `offset`. They must be within the record.
    fn delete(&mut self, key: RecordKey, offset: u64, n: u64) -> Result<(), Error>;

    /// Replaces the `bytes.len()` bytes from `offset` with `bytes`. They must all be
    /// within the record: unlike a write through a [`RecordMut`], it never extends it.
    fn overwrite(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error>;

    /// Adds `bytes` at the record's end, creating it if it is missing, as an explicit
    /// append.
    fn append(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error>;

    /// Writes the record again as full leaves, with the same bytes, and returns whether
    /// it changed anything.
    fn compact(&mut self, key: RecordKey) -> Result<bool, Error>;
}

/// Settings of the clients a [`Engine`] makes, the same for every way in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Each client set's block client. Its `cache_budget` is the cache of each set.
    pub block_client: ClientConfig,
    /// Each client set's partition client.
    pub partition_client: PartitionClientConfig,
    /// The memory budget of each transaction's tree.
    pub tree_memory_budget: usize,
    /// The most bytes a writable record handle gathers before it applies them.
    pub write_buffer: usize,
    /// The most idle client sets the pool keeps.
    pub max_idle_sets: usize,
}

impl Default for Settings {
    /// The default clients, a 64 MiB tree, a 64 KiB write buffer and 8 idle sets.
    fn default() -> Self {
        Self {
            block_client: ClientConfig::default(),
            partition_client: PartitionClientConfig::default(),
            tree_memory_budget: 64 << 20,
            write_buffer: 64 << 10,
            max_idle_sets: 8,
        }
    }
}

/// The system as a whole: the handle an application opens to it. Cloning shares it,
/// and every clone shares the pool of client sets. Partitions, transactions and views
/// each hold a clone, and once the last of them is dropped, a system started by
/// [`Engine::local`] stops.
pub struct Engine<C: Connector = LocalConnector> {
    inner: Arc<Inner<C>>,
}

impl<C: Connector> fmt::Debug for Engine<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("idle_sets", &lock(&self.inner.pool).len())
            .finish_non_exhaustive()
    }
}

impl<C: Connector> Clone for Engine<C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

struct Inner<C: Connector> {
    connector: C,
    settings: Settings,
    pool: Mutex<Vec<ClientSet<C::Endpoint>>>,
    /// The waits `Partition::pause_up_to` made, with the bound of each.
    #[cfg(test)]
    waits: Mutex<Vec<(Duration, Duration)>>,
    /// What runs the system, if this handle started it. Dropped last, after the idle
    /// sets have released their addresses.
    _system: Option<Box<dyn std::any::Any + Send + Sync>>,
}

impl<C: Connector> Drop for Inner<C> {
    fn drop(&mut self) {
        let sets = std::mem::take(&mut *lock(&self.pool));
        for set in sets {
            set.release(&self.connector);
        }
    }
}

/// Locks a mutex even if a thread panicked while holding it: what it guards is valid
/// between calls.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl<C: Connector> Engine<C> {
    /// A handle over a system reached through `connector`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn with_connector(connector: C, settings: Settings) -> Self {
        Self::assemble(connector, settings, None)
    }

    fn assemble(
        connector: C,
        settings: Settings,
        system: Option<Box<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                connector,
                settings,
                pool: Mutex::new(Vec::new()),
                #[cfg(test)]
                waits: Mutex::new(Vec::new()),
                _system: system,
            }),
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.inner.settings
    }

    /// Creates a partition of type `kind`, whose trees have `caps`. Creating one that
    /// exists with the same type and caps succeeds.
    pub fn create_partition(&self, name: &str, kind: &str, caps: TreeCaps) -> Result<(), Error> {
        let mut lease = self.lease();
        lease.partitions.create(name, kind, caps)?;
        Ok(())
    }

    /// Finds a partition.
    pub fn partition(&self, name: &str) -> Result<Partition<C>, Error> {
        let info = self.lease().partitions.open(name)?;
        let mut tree = tree_config(info.caps);
        tree.memory_budget = self.inner.settings.tree_memory_budget;
        tree.validate()?;
        Ok(Partition {
            engine: self.clone(),
            name: Arc::from(name),
            info: Arc::new(info),
            tree,
        })
    }

    /// A client set from the pool, or a new one, given back when the lease ends.
    fn lease(&self) -> Lease<C> {
        let set = lock(&self.inner.pool).pop();
        let set =
            set.unwrap_or_else(|| ClientSet::new(&self.inner.connector, &self.inner.settings));
        Lease::new(self.clone(), set)
    }

    /// Gives a set back to the pool, or releases it if the pool is full.
    fn give_back(&self, mut set: ClientSet<C::Endpoint>) {
        // It holds a handle of this engine, which would never be dropped.
        if let Some(store) = &mut set.store {
            store.ask_if_missing(None);
        }
        let mut pool = lock(&self.inner.pool);
        // A set whose block client did not come back is not reused.
        if pool.len() < self.inner.settings.max_idle_sets && set.store.is_some() {
            pool.push(set);
        } else {
            drop(pool);
            set.release(&self.inner.connector);
        }
    }

    /// The addresses of the idle sets' partition clients and block clients, for the
    /// tests.
    #[cfg(test)]
    pub(crate) fn idle_addresses(&self) -> Vec<(NodeId, NodeId)> {
        lock(&self.inner.pool)
            .iter()
            .map(|set| (set.partitions_at, set.store_at))
            .collect()
    }

    /// The waits `Partition::pause_up_to` has made so far, each with its bound.
    #[cfg(test)]
    pub(crate) fn waits(&self) -> Vec<(Duration, Duration)> {
        lock(&self.inner.waits).clone()
    }
}

/// One named database, found through the lookup service. Cheap to clone.
pub struct Partition<C: Connector = LocalConnector> {
    engine: Engine<C>,
    name: Arc<str>,
    info: Arc<PartitionInfo>,
    /// The config of every tree of this partition.
    tree: BTreeConfig,
}

impl<C: Connector> fmt::Debug for Partition<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Partition")
            .field("name", &self.name)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl<C: Connector> Clone for Partition<C> {
    fn clone(&self) -> Self {
        Self {
            engine: self.engine.clone(),
            name: Arc::clone(&self.name),
            info: Arc::clone(&self.info),
            tree: self.tree.clone(),
        }
    }
}

impl<C: Connector> Partition<C> {
    /// What the lookup service holds about the partition.
    #[cfg(test)]
    pub(crate) fn info(&self) -> &PartitionInfo {
        &self.info
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The partition's type, which selects its merge function.
    pub fn kind(&self) -> &str {
        &self.info.kind
    }

    pub fn caps(&self) -> TreeCaps {
        self.info.caps
    }

    /// The partition's head: its last committed entry.
    pub fn head(&self) -> Result<Head, Error> {
        Ok(self.engine.lease().partitions.head(&self.name)?)
    }

    /// A transaction on the head.
    pub fn begin(&self) -> Result<Tx<C>, Error> {
        Tx::begin(self.clone(), self.engine.lease())
    }

    /// Bytes to be stored with no transaction open, which a transaction then makes a record
    /// of ([`Tx::adopt`]): for a value too large for memory, or that comes slowly.
    pub fn upload(&self) -> Upload<C> {
        Upload::begin(self.clone(), self.engine.lease())
    }

    /// Sends a commit that ended in doubt again, and returns its true answer.
    ///
    /// Once it has answered [`Error::Rejected`], the commit must not be resumed again:
    /// a rejection is not in the log, so after a change of primary another `resume`
    /// could still add it. A caller who kept a copy of `pending` must throw it away
    /// before redoing the changes.
    pub fn resume(&self, pending: PendingCommit) -> Result<Head, Error> {
        if pending.partition() != &*self.name {
            return Err(Error::Partition(PartitionError::NotFound));
        }
        self.engine.lease().resume(pending)
    }

    /// Waits a random time from 0 to `bound`, on the endpoint of a client set from the
    /// pool, and returns the wait. Under the simulator the wait is in simulated time.
    /// For a model's backoff between attempts ([`model::Backoff`]).
    ///
    /// [`model::Backoff`]: crate::model::Backoff
    pub fn pause_up_to(&self, bound: Duration) -> Duration {
        let mut lease = self.engine.lease();
        let nanos = u64::try_from(bound.as_nanos()).unwrap_or(u64::MAX);
        let wait = Duration::from_nanos(lease.random() % nanos.saturating_add(1));
        #[cfg(test)]
        lock(&self.engine.inner.waits).push((bound, wait));
        lease.partitions.pause(wait);
        wait
    }
}

/// The block store a transaction's or a view's tree sits on: the [`Snapshot::Store`]
/// of [`Tx<C>`] and [`View<C>`].
pub type Store<C> = ClusterBlockStore<<C as Connector>::Endpoint>;
