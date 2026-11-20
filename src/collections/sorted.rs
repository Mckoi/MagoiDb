//! The sorted fixed-width wrappers: `SortedList`, `SortedSet` and `SortedMap`.

use std::cmp::Ordering;
use std::fmt;
use std::ops::{Bound, RangeBounds};

use super::fixed_list::encode;
use super::{Error, FixedIter, FixedList, FixedWidth, Search};
use crate::magoi::{Connector, RecordKey, Snapshot, Tx};

/// A list of fixed-width elements kept in `T`'s order. It keeps duplicates, in the
/// order they came.
///
/// It has no call that takes a comparator or a place to edit at: a list kept in an
/// order other than `T`'s own is a [`FixedList`], on which these calls would give wrong
/// answers. Every call but `iter` and `range` is one walk of the tree and at most one
/// binary search, as [`FixedList::search_by`] makes, and an edit adds one edit.
pub struct SortedList<T> {
    list: FixedList<T>,
}

/// A set of fixed-width elements kept in `T`'s order. It refuses duplicates. Its calls
/// cost what [`SortedList`]'s do.
pub struct SortedSet<T> {
    list: FixedList<T>,
}

/// A map of fixed-width keys to fixed-width values, kept in `K`'s order: slots of a
/// key and then its value, one slot a key. Its calls cost what [`SortedList`]'s do,
/// but for two: an `insert` of a key that is there overwrites the value through a
/// writable handle, which is one more walk of the tree, and `range` makes two
/// searches.
pub struct SortedMap<K, V> {
    list: FixedList<(K, V)>,
}

macro_rules! descriptor {
    ($name:ident<$($p:ident),*>) => {
        impl<$($p),*> Clone for $name<$($p),*> {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<$($p),*> Copy for $name<$($p),*> {}

        impl<$($p),*> fmt::Debug for $name<$($p),*> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("key", &self.list.key())
                    .finish()
            }
        }

        impl<$($p),*> $name<$($p),*> {
            pub const fn at(key: RecordKey) -> Self {
                Self {
                    list: FixedList::at(key),
                }
            }

            pub const fn key(&self) -> RecordKey {
                self.list.key()
            }
        }
    };
}

descriptor!(SortedList<T>);
descriptor!(SortedSet<T>);
descriptor!(SortedMap<K, V>);

impl<T: FixedWidth + Ord> SortedList<T> {
    /// Inserts `value` after any equal ones (at an upper bound), so equal values stay
    /// in the order they came.
    pub fn insert<C: Connector>(&self, tx: &mut Tx<C>, value: &T) -> Result<(), Error> {
        let at = self.list.upper_bound_by(&*tx, by(value))?;
        self.list.insert_slot(tx, at, &encode(value))
    }

    /// Removes the first element equal to `value`, and returns whether there was one.
    pub fn remove<C: Connector>(&self, tx: &mut Tx<C>, value: &T) -> Result<bool, Error> {
        remove(self.list, tx, value)
    }

    pub fn contains<S: Snapshot>(&self, s: &S, value: &T) -> Result<bool, Error> {
        Ok(self.list.search_by(s, by(value))?.is_found())
    }

    /// The index of the first element equal to `value`.
    pub fn index_of<S: Snapshot>(&self, s: &S, value: &T) -> Result<Option<u64>, Error> {
        index_of(self.list, s, value)
    }

    pub fn len<S: Snapshot>(&self, s: &S) -> Result<u64, Error> {
        self.list.len(s)
    }

    pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error> {
        self.list.is_empty(s)
    }

    /// The element at `index`, or `None` past the end.
    pub fn get<S: Snapshot>(&self, s: &S, index: u64) -> Result<Option<T>, Error> {
        self.list.get(s, index)
    }

    /// Every element, in order, as [`FixedList::iter`] reads them.
    pub fn iter<'s, S: Snapshot>(&self, s: &'s S) -> Result<FixedIter<'s, T, S::Connector>, Error> {
        self.list.iter(s)
    }

    /// The elements of a range of indexes, as [`FixedList::range`] reads them.
    pub fn range<'s, S: Snapshot>(
        &self,
        s: &'s S,
        range: impl RangeBounds<u64>,
    ) -> Result<FixedIter<'s, T, S::Connector>, Error> {
        self.list.range(s, range)
    }
}

impl<T: FixedWidth + Ord> SortedSet<T> {
    /// Inserts `value` unless an equal one is there, and returns whether it did.
    pub fn insert<C: Connector>(&self, tx: &mut Tx<C>, value: &T) -> Result<bool, Error> {
        match self.list.search_by(&*tx, by(value))? {
            Search::Found(_) => Ok(false),
            Search::Missing(at) => {
                self.list.insert_slot(tx, at, &encode(value))?;
                Ok(true)
            }
        }
    }

    /// Removes the element equal to `value`, and returns whether there was one.
    pub fn remove<C: Connector>(&self, tx: &mut Tx<C>, value: &T) -> Result<bool, Error> {
        remove(self.list, tx, value)
    }

    pub fn contains<S: Snapshot>(&self, s: &S, value: &T) -> Result<bool, Error> {
        Ok(self.list.search_by(s, by(value))?.is_found())
    }

    /// The index of the element equal to `value`: how many elements are below it.
    pub fn index_of<S: Snapshot>(&self, s: &S, value: &T) -> Result<Option<u64>, Error> {
        index_of(self.list, s, value)
    }

    pub fn len<S: Snapshot>(&self, s: &S) -> Result<u64, Error> {
        self.list.len(s)
    }

    pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error> {
        self.list.is_empty(s)
    }

    /// The element at `index`, or `None` past the end.
    pub fn get<S: Snapshot>(&self, s: &S, index: u64) -> Result<Option<T>, Error> {
        self.list.get(s, index)
    }

    /// Every element, in order, as [`FixedList::iter`] reads them.
    pub fn iter<'s, S: Snapshot>(&self, s: &'s S) -> Result<FixedIter<'s, T, S::Connector>, Error> {
        self.list.iter(s)
    }

    /// The elements of a range of indexes, as [`FixedList::range`] reads them.
    pub fn range<'s, S: Snapshot>(
        &self,
        s: &'s S,
        range: impl RangeBounds<u64>,
    ) -> Result<FixedIter<'s, T, S::Connector>, Error> {
        self.list.range(s, range)
    }
}

impl<K: FixedWidth + Ord, V: FixedWidth> SortedMap<K, V> {
    /// Sets `key`'s value, and returns the old one. A key that is there has its value
    /// overwritten in place; a new key's slot is inserted where it belongs.
    pub fn insert<C: Connector>(
        &self,
        tx: &mut Tx<C>,
        key: &K,
        value: &V,
    ) -> Result<Option<V>, Error> {
        match self.find(&*tx, key)? {
            (Search::Found(at), old) => {
                self.list.overwrite_slot(tx, at, K::WIDTH, &encode(value))?;
                Ok(old)
            }
            (Search::Missing(at), _) => {
                let mut slot = encode(key);
                slot.extend(encode(value));
                self.list.insert_slot(tx, at, &slot)?;
                Ok(None)
            }
        }
    }

    pub fn get<S: Snapshot>(&self, s: &S, key: &K) -> Result<Option<V>, Error> {
        Ok(self.find(s, key)?.1)
    }

    /// Removes `key`, and returns its value.
    pub fn remove<C: Connector>(&self, tx: &mut Tx<C>, key: &K) -> Result<Option<V>, Error> {
        match self.find(&*tx, key)? {
            (Search::Found(at), old) => {
                self.list.delete_slot(tx, at)?;
                Ok(old)
            }
            (Search::Missing(_), _) => Ok(None),
        }
    }

    /// The number of keys.
    pub fn len<S: Snapshot>(&self, s: &S) -> Result<u64, Error> {
        self.list.len(s)
    }

    pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error> {
        self.list.is_empty(s)
    }

    /// The pair at position `index` in key order, or `None` past the end.
    pub fn get_at<S: Snapshot>(&self, s: &S, index: u64) -> Result<Option<(K, V)>, Error> {
        self.list.get(s, index)
    }

    /// Every pair, in key order, as [`FixedList::iter`] reads them.
    pub fn iter<'s, S: Snapshot>(
        &self,
        s: &'s S,
    ) -> Result<FixedIter<'s, (K, V), S::Connector>, Error> {
        self.list.iter(s)
    }

    /// The pairs whose keys are in `range`, in key order: two searches, then read as
    /// [`FixedList::iter`] reads. A range that starts past its end is empty.
    pub fn range<'s, S: Snapshot>(
        &self,
        s: &'s S,
        range: impl RangeBounds<K>,
    ) -> Result<FixedIter<'s, (K, V), S::Connector>, Error> {
        let (mut reader, n) = self.list.open(s)?;
        let mut bound = |key: &K, upper: bool| {
            let cmp = |(k, _): &(K, V)| Ok(k.cmp(key));
            Ok::<_, Error>(FixedList::bound(&mut reader, 0, n, cmp, upper)?.0)
        };
        let start = match range.start_bound() {
            Bound::Included(key) => bound(key, false)?,
            Bound::Excluded(key) => bound(key, true)?,
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(key) => bound(key, true)?,
            Bound::Excluded(key) => bound(key, false)?,
            Bound::Unbounded => n,
        };
        Ok(FixedIter::new(reader, start, end.max(start)))
    }

    /// Where `key` is or belongs, and its value if it is there. The value is taken
    /// when the search compares its slot `Equal`, so it costs no further read.
    fn find<S: Snapshot>(&self, s: &S, key: &K) -> Result<(Search, Option<V>), Error> {
        let mut value = None;
        let place = self.list.search_by(s, |(k, v): &(K, V)| {
            let ord = k.cmp(key);
            if ord == Ordering::Equal {
                // `V` need not be `Clone`: a copy through its bytes.
                value = Some(V::decode(&encode(v)));
            }
            Ok(ord)
        })?;
        Ok((place, value.filter(|_| place.is_found())))
    }
}

/// The comparator of a search for `value` in `T`'s order.
fn by<T: Ord>(value: &T) -> impl FnMut(&T) -> Result<Ordering, Error> {
    move |e| Ok(e.cmp(value))
}

/// Removes the first element equal to `value`, and returns whether there was one.
fn remove<T: FixedWidth + Ord, C: Connector>(
    list: FixedList<T>,
    tx: &mut Tx<C>,
    value: &T,
) -> Result<bool, Error> {
    match list.search_by(&*tx, by(value))? {
        Search::Found(at) => {
            list.delete_slot(tx, at)?;
            Ok(true)
        }
        Search::Missing(_) => Ok(false),
    }
}

fn index_of<T: FixedWidth + Ord, S: Snapshot>(
    list: FixedList<T>,
    s: &S,
    value: &T,
) -> Result<Option<u64>, Error> {
    Ok(match list.search_by(s, by(value))? {
        Search::Found(at) => Some(at),
        Search::Missing(_) => None,
    })
}
