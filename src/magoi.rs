//! The client API: a system handle, partitions, transactions and record handles,
//! over the partition service, the block client and the B-tree
//! (`docs/client-api-plan.md`).
//!
//! ```no_run
//! use db::magoi::{Error, LocalConfig, Magoi, RECORDS, RecordKey, TreeCaps};
//!
//! let magoi = Magoi::local("data", LocalConfig::default())?;
//! magoi.create_partition("db1", RECORDS, TreeCaps::DEFAULT)?;
//! let db1 = magoi.partition("db1")?;
//! let key = RecordKey::from_u128(7);
//!
//! // One transaction, run again from the new head if it is rejected.
//! let ((), head) = db1.transact(|tx| {
//!     tx.put(key, b"hello")?;
//!     Ok::<_, Error>(())
//! })?;
//!
//! // The same by hand.
//! let mut tx = db1.begin()?;
//! assert_eq!(tx.get(key)?, b"hello");
//! tx.remove(key)?;
//! tx.commit()?;
//! # Ok::<_, Error>(())
//! ```
//!
//! Every call blocks. No lock is held across a blocking call: each transaction takes
//! a whole set of clients from a pool, and gives it back when it ends.

mod error;
mod local;
mod pool;
mod record;
mod tx;
mod view;

#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub use crate::block_store::ClientConfig;
pub use crate::btree::{BTreeError, RecordKey};
pub use crate::partition::{
    CommitRejection, Head, PartitionClientConfig, PartitionError, PendingCommit, RECORDS, Registry,
    SYSTEM_KEYS, TreeCaps, WRITE_SET,
};
pub use error::Error;
pub use local::{LocalConfig, LocalConnector};
pub use record::{Appender, Record, RecordMut};
pub use tx::Tx;
pub use view::{Keys, View};

use crate::block_store::ClusterBlockStore;
use crate::btree::BTreeConfig;
use crate::partition::merge::is_system_key;
use crate::partition::{PartitionInfo, tree_config};
use crate::transport::Endpoint;
use crate::wire::NodeId;
use pool::{ClientSet, Lease};

/// How a [`Magoi`] reaches a system: it gives out endpoints and says where the lookup
/// service is.
pub trait Connector: Send + Sync + 'static {
    type Endpoint: Endpoint + Send + 'static;

    /// A new endpoint at an address no one else uses, and that no endpoint used
    /// before.
    fn endpoint(&self) -> Self::Endpoint;

    /// Where the lookup service is.
    fn lookup(&self) -> NodeId;

    /// Closes an address that [`endpoint`](Self::endpoint) gave out, once its endpoint
    /// is dropped.
    fn release(&self, id: NodeId);
}

/// What records can be read from: a transaction, whose reads include its own edits so
/// far, or a view. Code that only reads takes `&impl Snapshot`, so that it works on
/// both.
///
/// Implemented by [`Tx`] and [`View`].
pub trait Snapshot {
    /// The connector of the system the snapshot belongs to.
    type Connector: Connector;

    /// A read-only handle on a record, at position 0. A missing record reads as empty.
    /// System keys can be read.
    fn record(&self, key: RecordKey) -> Result<Record<'_, Self::Connector>, Error>;
}

/// Settings of the clients a [`Magoi`] makes, the same for every way in.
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
    /// How many times [`Partition::transact`] runs its closure at most.
    pub max_attempts: u32,
    /// The bound of the first wait between two attempts of `transact`. It doubles
    /// with each attempt.
    pub retry_backoff: Duration,
    /// The most the bound of a wait between attempts grows to.
    pub max_backoff: Duration,
}

impl Default for Settings {
    /// The default clients, a 64 MiB tree, a 64 KiB write buffer, 8 idle sets, and 10
    /// attempts with waits bounded from 2 ms to 250 ms.
    fn default() -> Self {
        Self {
            block_client: ClientConfig::default(),
            partition_client: PartitionClientConfig::default(),
            tree_memory_budget: 64 << 20,
            write_buffer: 64 << 10,
            max_idle_sets: 8,
            max_attempts: 10,
            retry_backoff: Duration::from_millis(2),
            max_backoff: Duration::from_millis(250),
        }
    }
}

/// The system as a whole: the handle an application opens to it. Cloning shares it,
/// and every clone shares the pool of client sets. Partitions, transactions and views
/// each hold a clone, and once the last of them is dropped, a system started by
/// [`Magoi::local`] stops.
pub struct Magoi<C: Connector = LocalConnector> {
    inner: Arc<Inner<C>>,
}

impl<C: Connector> fmt::Debug for Magoi<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Magoi")
            .field("idle_sets", &lock(&self.inner.pool).len())
            .finish_non_exhaustive()
    }
}

impl<C: Connector> Clone for Magoi<C> {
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
    /// The waits `transact` made, with the bound of each.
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

impl<C: Connector> Magoi<C> {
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
            magoi: self.clone(),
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
    fn give_back(&self, set: ClientSet<C::Endpoint>) {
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

    /// The waits `transact` has made so far, each with its bound.
    #[cfg(test)]
    pub(crate) fn waits(&self) -> Vec<(Duration, Duration)> {
        lock(&self.inner.waits).clone()
    }
}

/// One named database, found through the lookup service. Cheap to clone.
pub struct Partition<C: Connector = LocalConnector> {
    magoi: Magoi<C>,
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
            magoi: self.magoi.clone(),
            name: Arc::clone(&self.name),
            info: Arc::clone(&self.info),
            tree: self.tree.clone(),
        }
    }
}

impl<C: Connector> Partition<C> {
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
        Ok(self.magoi.lease().partitions.head(&self.name)?)
    }

    /// A transaction on the head.
    pub fn begin(&self) -> Result<Tx<C>, Error> {
        Tx::begin(self.clone(), self.magoi.lease())
    }

    /// Runs `f` on a new transaction and commits it, and returns `f`'s value and the
    /// new head.
    ///
    /// A commit rejected as [`Stale`](CommitRejection::Stale),
    /// [`Conflict`](CommitRejection::Conflict) or
    /// [`BaseTooOld`](CommitRejection::BaseTooOld) runs `f` again on the new head,
    /// after a random wait, up to `max_attempts` times in all. A commit that ends in
    /// doubt is resumed once: if it is then rejected, it was not added, and is handled
    /// as any other rejection; if it is still in doubt, `transact` returns
    /// [`Error::InDoubt`]. `f` never runs again while a commit's outcome is unknown.
    /// An error from `f` is returned as it is, and its transaction is dropped.
    pub fn transact<T, E: From<Error>>(
        &self,
        mut f: impl FnMut(&mut Tx<C>) -> Result<T, E>,
    ) -> Result<(T, Head), E> {
        let max_attempts = self.magoi.inner.settings.max_attempts.max(1);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut tx = self.begin()?;
            let value = f(&mut tx)?;
            let (mut lease, result) = tx.commit_keeping_set();
            let result = match result {
                Err(Error::InDoubt(pending)) => lease.resume(pending),
                other => other,
            };
            match result {
                Ok(head) => return Ok((value, head)),
                Err(Error::Rejected { reason, .. })
                    if attempt < max_attempts && worth_another_attempt(&reason) =>
                {
                    self.wait_before(&mut lease, attempt);
                }
                Err(err) => return Err(err.into()),
            }
        }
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
        self.magoi.lease().resume(pending)
    }

    /// Waits before attempt `attempt + 1` of `transact`: a random time up to a bound
    /// that starts at `retry_backoff` and doubles with each attempt, up to
    /// `max_backoff`. The wait is made on the set's endpoint.
    fn wait_before(&self, lease: &mut Lease<C>, attempt: u32) {
        let settings = &self.magoi.inner.settings;
        let doublings = (attempt - 1).min(31);
        let bound = settings
            .retry_backoff
            .saturating_mul(1 << doublings)
            .min(settings.max_backoff);
        let nanos = u64::try_from(bound.as_nanos()).unwrap_or(u64::MAX);
        let wait = Duration::from_nanos(lease.random() % nanos.saturating_add(1));
        #[cfg(test)]
        lock(&self.magoi.inner.waits).push((bound, wait));
        lease.partitions.pause(wait);
    }
}

/// Whether `transact` runs its closure again after this rejection.
fn worth_another_attempt(reason: &CommitRejection) -> bool {
    matches!(
        reason,
        CommitRejection::Stale | CommitRejection::Conflict(_) | CommitRejection::BaseTooOld
    )
}

/// Refuses a system key, which no edit but `put_system` may name.
fn check_key(key: RecordKey) -> Result<(), Error> {
    if is_system_key(key) {
        return Err(Error::SystemKey(key));
    }
    Ok(())
}

/// The store a transaction's tree sits on.
type Store<C> = ClusterBlockStore<<C as Connector>::Endpoint>;
