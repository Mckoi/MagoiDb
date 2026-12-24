//! A record written apart from any transaction, and adopted by one later
//! (`docs/sql-server-plan.md`, section 7): its bytes go to a tree of their own as they come,
//! so that a slow writer holds no transaction open, and a transaction then points a record
//! at the leaves stored, copying none.

use std::fmt;

use super::pool::Lease;
use super::{Connector, Error, LocalConnector, Partition, Store};
use crate::block_store::BlockKey;
use crate::btree::{BTree, BTreeConfig, RecordKey, Snapshot};

/// The record of an upload's tree that has its bytes.
pub(super) const BYTES: RecordKey = RecordKey::from_u128(0);

/// The most bytes gathered before they are put in the tree, as whole leaves.
pub(super) const GATHERED: usize = if cfg!(test) { 1 << 10 } else { 1 << 20 };

/// The memory budget of an upload's tree, if a transaction's is not smaller: its leaves are
/// written and dropped past it.
const MEMORY: usize = 8 << 20;

/// Bytes being stored with no transaction open ([`Partition::upload`]). If it is dropped, no
/// one sees them. The sweeper gives their space back later, as it does for a rejected commit.
pub struct Upload<C: Connector = LocalConnector> {
    partition: Partition<C>,
    /// The client set, without its block client, which is in `tree`.
    lease: Lease<C>,
    tree: Option<BTree<Store<C>>>,
    /// What has come and is not in the tree: less than [`GATHERED`], but for a leaf.
    gathered: Vec<u8>,
    len: u64,
}

const HELD: &str = "an upload holds its tree until it ends";

impl<C: Connector> Upload<C> {
    pub(super) fn begin(partition: Partition<C>, mut lease: Lease<C>) -> Self {
        let store = lease
            .store
            .take()
            .expect("an idle set has its block client");
        store.begin_work(partition.info.group);
        let config = BTreeConfig {
            memory_budget: partition.tree.memory_budget.min(MEMORY),
            ..partition.tree.clone()
        };
        let tree = BTree::open(store, None, config)
            .expect("the partition's tree config was checked when it was found");
        Self {
            partition,
            lease,
            tree: Some(tree),
            gathered: Vec::new(),
            len: 0,
        }
    }

    /// Adds `bytes` at the end. After a failure the upload is to be dropped.
    pub fn append(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.len += bytes.len() as u64;
        self.gathered.extend_from_slice(bytes);
        if self.gathered.len() < GATHERED {
            return Ok(());
        }
        // Whole leaves, so that the record is of full ones but for its last.
        let leaf = self.partition.tree.max_leaf_size;
        let whole = self.gathered.len() - self.gathered.len() % leaf;
        let tree = self.tree.as_mut().expect(HELD);
        tree.append(BYTES, &self.gathered[..whole])?;
        self.gathered.drain(..whole);
        Ok(())
    }

    /// How many bytes there are so far.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Stores the last of it, synced as a commit's blocks are, and gives what a transaction
    /// adopts.
    pub fn finish(mut self) -> Result<Uploaded, Error> {
        let tree = self.tree.as_mut().expect(HELD);
        tree.append(BYTES, &self.gathered)?;
        Ok(Uploaded {
            partition: self.partition.info.id,
            root: tree.flush()?.root(),
            oldest: tree.store().written().oldest,
            len: self.len,
        })
    }
}

impl<C: Connector> Drop for Upload<C> {
    fn drop(&mut self) {
        // The block client goes back into the set, and the set to the pool.
        self.lease.store = self.tree.take().map(BTree::into_store);
    }
}

impl<C: Connector> fmt::Debug for Upload<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upload")
            .field("partition", &self.partition.name())
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

/// Bytes stored by an [`Upload`], for any number of records of its partition's transactions
/// ([`Tx::adopt`](super::Tx::adopt)). It holds nothing, and nothing marks its blocks as used.
/// They are kept for as long as uncommitted work is protected
/// ([`ReclaimConfig::unfinished_for`](super::ReclaimConfig::unfinished_for)), and after that
/// `adopt` refuses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uploaded {
    /// The partition's id: the leaves are of its caps.
    partition: u64,
    root: Option<BlockKey>,
    /// The oldest block that holds any of the bytes.
    oldest: Option<u64>,
    len: u64,
}

impl Uploaded {
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether it was made for `partition`, whose transactions alone adopt it.
    pub fn is_of<C: Connector>(&self, partition: &Partition<C>) -> bool {
        self.partition == partition.info.id
    }

    /// The oldest block that holds any of the bytes. A transaction that adopts the upload
    /// counts it among the blocks it wrote.
    pub(super) fn oldest(&self) -> Option<u64> {
        self.oldest
    }

    /// The version its bytes are in.
    pub(crate) fn at(&self) -> Snapshot {
        Snapshot::at(self.root)
    }
}
