//! Transactions: a working tree opened at the partition's head, committed as one
//! entry or dropped.

use std::collections::BTreeSet;
use std::fmt;

use super::pool::Lease;
use super::{Connector, Error, LocalConnector, Partition, RECORDS, Store, check_key};
use crate::btree::{BTree, RecordKey};
use crate::partition::Head;
use crate::partition::merge::{is_system_key, write_write_set};

/// A transaction: a tree opened at the head, edited in memory, and committed as one
/// entry of the partition's log. Dropping it discards it, and nothing is sent.
///
/// It owns its tree and its client set, so it can move to another thread.
pub struct Tx<C: Connector = LocalConnector> {
    partition: Partition<C>,
    base: Head,
    /// The client set, without its block client, which is in `tree`.
    lease: Option<Lease<C>>,
    tree: Option<BTree<Store<C>>>,
    /// In a `records` partition, every key an edit has named.
    write_set: Option<BTreeSet<RecordKey>>,
    /// The first error a dropped record handle could not report. `commit` returns it.
    pub(super) error: Option<Error>,
}

const HELD: &str = "a transaction holds its tree and its set until it ends";

impl<C: Connector> Tx<C> {
    /// Reads the head with `lease`'s partition client and opens a tree at its root.
    pub(super) fn begin(partition: Partition<C>, mut lease: Lease<C>) -> Result<Self, Error> {
        let base = lease.partitions.head(partition.name())?;
        let store = lease
            .store
            .take()
            .expect("an idle set has its block client");
        let tree = BTree::open(store, base.root, partition.tree.clone())
            .expect("the partition's tree config was checked when it was found");
        let write_set = (partition.kind() == RECORDS).then(BTreeSet::new);
        Ok(Self {
            partition,
            base,
            lease: Some(lease),
            tree: Some(tree),
            write_set,
            error: None,
        })
    }

    /// The entry the transaction started from.
    pub fn base(&self) -> Head {
        self.base
    }

    /// The partition the transaction belongs to.
    pub fn partition(&self) -> &Partition<C> {
        &self.partition
    }

    /// The record's length, with this transaction's changes. 0 for a missing record.
    /// System keys can be read.
    pub fn len(&self, key: RecordKey) -> Result<u64, Error> {
        Ok(self.tree().record_len(key)?)
    }

    /// The whole record, with this transaction's changes. Empty for a missing record.
    /// System keys can be read.
    pub fn get(&self, key: RecordKey) -> Result<Vec<u8>, Error> {
        let tree = self.tree();
        let len = tree.record_len(key)?;
        Ok(tree.read(key, 0, len)?)
    }

    /// Replaces the whole record with `bytes`. Empty `bytes` removes it.
    pub fn put(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error> {
        self.note(key)?;
        let tree = self.tree_mut();
        let len = tree.record_len(key)?;
        Ok(tree.replace(key, 0, len, bytes)?)
    }

    /// Removes the record. Removing a missing record does nothing.
    pub fn remove(&mut self, key: RecordKey) -> Result<(), Error> {
        self.put(key, &[])
    }

    /// Inserts `bytes` at `offset`, from 0 to the record's length.
    pub fn insert(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        self.note(key)?;
        Ok(self.tree_mut().write(key, offset, bytes)?)
    }

    /// Removes `n` bytes from `offset`. They must be within the record.
    pub fn delete(&mut self, key: RecordKey, offset: u64, n: u64) -> Result<(), Error> {
        self.note(key)?;
        Ok(self.tree_mut().replace(key, offset, n, &[])?)
    }

    /// Replaces a whole system record, for a type of the application's own whose merge
    /// function reads a write set from system keys. It refuses a key that is not a
    /// system key, and every key in a `records` partition, where the transaction
    /// writes the write set itself.
    pub fn put_system(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error> {
        if !is_system_key(key) || self.write_set.is_some() {
            return Err(Error::SystemKey(key));
        }
        let tree = self.tree_mut();
        let len = tree.record_len(key)?;
        Ok(tree.replace(key, 0, len, bytes)?)
    }

    /// Commits the transaction as one entry, and returns the new head. Its root may be
    /// a merged one.
    ///
    /// A transaction that changed nothing returns its base and sends nothing. A
    /// rejection or a failed flush loses the changes; a commit in doubt must be
    /// resumed with [`Partition::resume`], never redone.
    pub fn commit(self) -> Result<Head, Error> {
        self.commit_keeping_set().1
    }

    /// [`commit`](Self::commit), keeping the client set for what the caller does next.
    /// After a commit in doubt, the set has a new partition client.
    pub(super) fn commit_keeping_set(mut self) -> (Lease<C>, Result<Head, Error>) {
        let result = self.send();
        let tree = self.tree.take().expect(HELD);
        let mut lease = self.lease.take().expect(HELD);
        lease.store = Some(tree.into_store());
        if matches!(result, Err(Error::InDoubt(_))) {
            lease.renew_partition_client();
        }
        (lease, result)
    }

    fn send(&mut self) -> Result<Head, Error> {
        if let Some(err) = self.error.take() {
            return Err(err);
        }
        let tree = self.tree.as_mut().expect(HELD);
        // Before the write set: writing it changes the root.
        if !tree.has_pending() {
            return Ok(self.base);
        }
        if let Some(keys) = &self.write_set {
            let keys: Vec<RecordKey> = keys.iter().copied().collect();
            write_write_set(tree, &keys)?;
        }
        let root = tree.flush()?.root();
        let lease = self.lease.as_mut().expect(HELD);
        Ok(lease
            .partitions
            .commit(self.partition.name(), self.base, root)?)
    }

    /// Refuses a system key, and notes the key in the write set before its edit is
    /// applied: an edit applied in pieces can fail part way and leave some of them.
    pub(super) fn note(&mut self, key: RecordKey) -> Result<(), Error> {
        check_key(key)?;
        if let Some(keys) = &mut self.write_set {
            keys.insert(key);
        }
        Ok(())
    }

    pub(super) fn tree(&self) -> &BTree<Store<C>> {
        self.tree.as_ref().expect(HELD)
    }

    pub(super) fn tree_mut(&mut self) -> &mut BTree<Store<C>> {
        self.tree.as_mut().expect(HELD)
    }

    /// The address of the set's partition client, for the tests.
    #[cfg(test)]
    pub(crate) fn partition_client_address(&self) -> crate::wire::NodeId {
        self.lease.as_ref().expect(HELD).partitions_at
    }

    /// The keys the write set holds so far, for the tests.
    #[cfg(test)]
    pub(crate) fn noted(&self) -> Option<Vec<RecordKey>> {
        self.write_set.as_ref().map(|k| k.iter().copied().collect())
    }
}

impl<C: Connector> fmt::Debug for Tx<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tx")
            .field("partition", &self.partition.name())
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl<C: Connector> Drop for Tx<C> {
    fn drop(&mut self) {
        // The block client goes back into the set, and the set to the pool.
        if let (Some(tree), Some(lease)) = (self.tree.take(), self.lease.as_mut()) {
            lease.store = Some(tree.into_store());
        }
    }
}
