//! Views, read-only trees at one committed entry, and the key iterator that
//! transactions and views share.

use std::fmt;
use std::ops::{Bound, RangeBounds};
use std::time::{SystemTime, UNIX_EPOCH};

use super::pool::Lease;
use super::{BlockStore, Connector, Error, LocalConnector, Partition, Record, Store, Tx};
use crate::btree::{self, BTree, RecordKey, StopFlag};
use crate::partition::Head;
use crate::wire::Time;

/// A read-only tree at one committed entry. It never changes, since blocks never change. It
/// can be read for as long as the partition keeps that version
/// ([`Retention`](super::Retention)), which is for ever unless a window is set. That goes for
/// a version that is kept as a snapshot too. After that
/// its reads fail with [`PartitionError::Reclaimed`](super::PartitionError::Reclaimed). It
/// holds a client set from the pool while it lives.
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
        let mut store = lease
            .store
            .take()
            .expect("an idle set has its block client");
        let asked = partition.clone();
        store.ask_if_missing(Some(Box::new(move |_| {
            asked.is_reclaimed(head).unwrap_or(false)
        })));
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

    /// Gives the view a flag that another thread may set to stop its reads, or takes the
    /// flag out, as [`Tx::set_stop`] does.
    pub fn set_stop(&mut self, flag: Option<StopFlag>) {
        (self.tree.as_mut().expect(HELD)).set_stop(flag);
    }

    /// Fails with [`BTreeError::Stopped`](super::BTreeError::Stopped) if the view's flag is
    /// set.
    pub fn check_stop(&self) -> Result<(), Error> {
        Ok(self.tree().check_stop()?)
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
    pub fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, Error> {
        Record::open(self.tree(), key)
    }

    /// A read-only handle on the first record whose key is `key` or above, at position 0,
    /// or `None` if there is none. It is one walk of the tree, and
    /// [`Record::next_record`] goes on from there.
    pub fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, Store<C>>>, Error> {
        Record::open_from(self.tree(), None, key)
    }

    /// The keys of the records in `range`, in order.
    pub fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Store<C>> {
        Keys::new(self.tree(), None, range)
    }

    fn tree(&self) -> &BTree<Store<C>> {
        self.tree.as_ref().expect(HELD)
    }
}

impl<C: Connector> super::Snapshot for View<C> {
    type Store = Store<C>;

    fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, Error> {
        View::record(self, key)
    }

    fn len(&self, key: RecordKey) -> Result<u64, Error> {
        View::len(self, key)
    }

    fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, Store<C>>>, Error> {
        View::record_from(self, key)
    }

    fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Store<C>> {
        View::keys(self, range)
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
        let mut lease = self.engine.lease();
        let head = lease.partitions.head(self.name())?;
        Ok(View::open(self.clone(), lease, head))
    }

    /// A view at the committed entry `index`, an older version of the database.
    /// [`PartitionError::NotFound`](super::PartitionError::NotFound) if the log has no
    /// such entry, and [`Reclaimed`](super::PartitionError::Reclaimed) if the version is not
    /// kept any more. [`kept`](Self::kept) says which versions there are.
    pub fn view_at(&self, index: u64) -> Result<View<C>, Error> {
        let mut lease = self.engine.lease();
        let head = lease.partitions.entry(self.name(), index)?;
        Ok(View::open(self.clone(), lease, head))
    }

    /// The version that was the newest at `time`. Pass its index to
    /// [`view_at`](Self::view_at) to read it.
    ///
    /// It is the last committed entry whose time is not after `time`. An entry's time is
    /// the clock of the primary's computer when the entry was added. If that clock is set
    /// back, the entry takes the time of the entry before it, so times never go down. The
    /// call fails with [`PartitionError::NotFound`](super::PartitionError::NotFound) if the
    /// partition had no entry at `time`, and with
    /// [`Reclaimed`](super::PartitionError::Reclaimed) if the version is not kept any more.
    pub fn version_at(&self, time: SystemTime) -> Result<Head, Error> {
        // A time before 1970 is before every entry's.
        let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        let ms = u64::try_from(since.as_millis()).unwrap_or(u64::MAX);
        let mut lease = self.engine.lease();
        Ok(lease.partitions.version_at(self.name(), Time(ms))?)
    }
}

impl<C: Connector> Tx<C> {
    /// A read-only handle on the first record whose key is `key` or above, at position 0,
    /// or `None` if there is none. It is one walk of the tree, and
    /// [`Record::next_record`] goes on from there. This transaction's changes are
    /// included.
    pub fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, Store<C>>>, Error> {
        Record::open_from(self.tree(), None, key)
    }

    /// The keys of the records in `range`, in order, this transaction's changes
    /// included.
    pub fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Store<C>> {
        Keys::new(self.tree(), None, range)
    }
}

/// The keys of the records in a range of a [`Snapshot`](super::Snapshot), in order.
/// Each step is one walk of the tree, which can fail, so it yields a `Result`; after
/// an error it ends.
pub struct Keys<'a, S: BlockStore> {
    tree: &'a BTree<S>,
    /// The stored version it reads, or `None` for the working tree.
    at: Option<btree::Snapshot>,
    /// The key the next step looks above, or `None` for the lowest of all.
    after: Option<RecordKey>,
    end: Bound<RecordKey>,
    done: bool,
    /// What the next item is, in place of a key.
    refused: Option<Error>,
}

impl<'a, S: BlockStore> Keys<'a, S> {
    /// The keys in `range` of the stored version `at`, or of the working tree,
    /// pending changes included, if `at` is `None`.
    pub(crate) fn new(
        tree: &'a BTree<S>,
        at: Option<btree::Snapshot>,
        range: impl RangeBounds<RecordKey>,
    ) -> Self {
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
            at,
            after,
            end: range.end_bound().cloned(),
            done,
            refused: None,
        }
    }

    /// The same, but `err` is its one item: for a model whose handle refuses every read.
    pub(crate) fn refused(self, err: Error) -> Self {
        Self {
            refused: Some(err),
            done: true,
            ..self
        }
    }

    fn in_range(&self, key: RecordKey) -> bool {
        match self.end {
            Bound::Unbounded => true,
            Bound::Included(end) => key <= end,
            Bound::Excluded(end) => key < end,
        }
    }
}

impl<S: BlockStore> Iterator for Keys<'_, S> {
    type Item = Result<RecordKey, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return self.refused.take().map(Err);
        }
        let next = match self.at {
            Some(at) => self.tree.next_key_after_at(at, self.after),
            None => self.tree.next_key_after(self.after),
        };
        match next {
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

impl<S: BlockStore> std::iter::FusedIterator for Keys<'_, S> {}

impl<S: BlockStore> fmt::Debug for Keys<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keys")
            .field("at", &self.at)
            .field("after", &self.after)
            .field("end", &self.end)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}
