//! Views, read-only trees at one committed entry, and the key iterator that
//! transactions and views share.

use std::fmt;
use std::ops::{Bound, RangeBounds};

use super::pool::Lease;
use super::{Connector, Error, LocalConnector, Partition, Record, Store, Tx};
use crate::btree::{BTree, RecordKey};
use crate::partition::Head;
use crate::partition::merge::is_system_key;

/// A read-only tree at one committed entry. It never changes, since blocks never
/// change and the tree never frees them, so it can be kept as long as wanted. It holds
/// a client set from the pool while it lives.
pub struct View<C: Connector = LocalConnector> {
    partition: Partition<C>,
    head: Head,
    lease: Option<Lease<C>>,
    tree: Option<BTree<Store<C>>>,
}

const HELD: &str = "a view holds its tree and its set until it ends";

impl<C: Connector> View<C> {
    /// Opens a view at `head` with `lease`'s block client.
    fn open(partition: Partition<C>, mut lease: Lease<C>, head: Head) -> Self {
        let store = lease
            .store
            .take()
            .expect("an idle set has its block client");
        let tree = BTree::open(store, head.root, partition.tree.clone())
            .expect("the partition's tree config was checked when it was found");
        Self {
            partition,
            head,
            lease: Some(lease),
            tree: Some(tree),
        }
    }

    /// The entry the view reads.
    pub fn head(&self) -> Head {
        self.head
    }

    pub fn partition(&self) -> &Partition<C> {
        &self.partition
    }

    /// The record's length. 0 for a missing record.
    pub fn len(&self, key: RecordKey) -> Result<u64, Error> {
        Ok(self.tree().record_len(key)?)
    }

    /// The whole record. Empty for a missing record.
    pub fn get(&self, key: RecordKey) -> Result<Vec<u8>, Error> {
        let tree = self.tree();
        let len = tree.record_len(key)?;
        Ok(tree.read(key, 0, len)?)
    }

    /// A read-only handle on a record, at position 0.
    pub fn record(&self, key: RecordKey) -> Result<Record<'_, C>, Error> {
        Record::open(self.tree(), key)
    }

    /// The keys of the records in `range`, in order, without system keys.
    pub fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, C> {
        Keys::new(self.tree(), range)
    }

    fn tree(&self) -> &BTree<Store<C>> {
        self.tree.as_ref().expect(HELD)
    }
}

impl<C: Connector> super::Snapshot for View<C> {
    type Connector = C;

    fn record(&self, key: RecordKey) -> Result<Record<'_, C>, Error> {
        View::record(self, key)
    }
}

impl<C: Connector> fmt::Debug for View<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("View")
            .field("partition", &self.partition.name())
            .field("head", &self.head)
            .finish_non_exhaustive()
    }
}

impl<C: Connector> Drop for View<C> {
    fn drop(&mut self) {
        if let (Some(tree), Some(lease)) = (self.tree.take(), self.lease.as_mut()) {
            lease.store = Some(tree.into_store());
        }
    }
}

impl<C: Connector> Partition<C> {
    /// A view at the head.
    pub fn view(&self) -> Result<View<C>, Error> {
        let mut lease = self.magoi.lease();
        let head = lease.partitions.head(self.name())?;
        Ok(View::open(self.clone(), lease, head))
    }

    /// A view at the committed entry `index`, an older version of the database.
    /// [`PartitionError::NotFound`](super::PartitionError::NotFound) if the log has no
    /// such entry.
    pub fn view_at(&self, index: u64) -> Result<View<C>, Error> {
        let mut lease = self.magoi.lease();
        let head = lease.partitions.entry(self.name(), index)?;
        Ok(View::open(self.clone(), lease, head))
    }
}

impl<C: Connector> Tx<C> {
    /// The keys of the records in `range`, in order, this transaction's changes
    /// included, without system keys.
    pub fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, C> {
        Keys::new(self.tree(), range)
    }
}

/// The keys of the records in a range, in order. Each step is one walk of the tree,
/// which can fail, so it yields a `Result`; after an error it ends. It ends at the
/// first system key: those are the highest keys of all.
pub struct Keys<'a, C: Connector = LocalConnector> {
    tree: &'a BTree<Store<C>>,
    /// The key the next step looks above, or `None` for the lowest of all.
    after: Option<RecordKey>,
    end: Bound<RecordKey>,
    done: bool,
}

impl<'a, C: Connector> Keys<'a, C> {
    fn new(tree: &'a BTree<Store<C>>, range: impl RangeBounds<RecordKey>) -> Self {
        let (after, done) = match range.start_bound() {
            Bound::Unbounded => (None, false),
            Bound::Included(key) => match key.as_u128().checked_sub(1) {
                Some(below) => (Some(RecordKey::from_u128(below)), false),
                None => (None, false),
            },
            Bound::Excluded(key) => (Some(*key), key.as_u128() == u128::MAX),
        };
        Self {
            tree,
            after,
            end: range.end_bound().cloned(),
            done,
        }
    }

    fn in_range(&self, key: RecordKey) -> bool {
        !is_system_key(key)
            && match self.end {
                Bound::Unbounded => true,
                Bound::Included(end) => key <= end,
                Bound::Excluded(end) => key < end,
            }
    }
}

impl<C: Connector> Iterator for Keys<'_, C> {
    type Item = Result<RecordKey, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.tree.next_key_after(self.after) {
            Ok(Some(key)) if self.in_range(key) => {
                self.after = Some(key);
                Some(Ok(key))
            }
            Ok(_) => {
                self.done = true;
                None
            }
            Err(err) => {
                self.done = true;
                Some(Err(err.into()))
            }
        }
    }
}

impl<C: Connector> std::iter::FusedIterator for Keys<'_, C> {}

impl<C: Connector> fmt::Debug for Keys<'_, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keys")
            .field("after", &self.after)
            .field("end", &self.end)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}
