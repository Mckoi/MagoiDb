//! The delimited wrappers: sets and lists of strings under a collation, and maps to
//! strings. Strings are UTF-8, which never holds `0xFE` or `0xFF`, so no entry needs
//! escaping.

use std::cmp::Ordering;
use std::fmt;
use std::iter::FusedIterator;
use std::marker::PhantomData;

use super::codec::{decode_key, encode_key};
use super::{DelimitedList, Entries, EntrySearch, Error, SevenBitKey};
use crate::magoi::{Connector, LocalConnector, RecordKey, Snapshot, Tx};

/// The byte between a `StringStringMap` entry's key and its value.
const SEP: u8 = 0xFE;

/// A comparison of two strings. The same one must be given every time a collection is
/// opened: nothing stored says which it was, and under another, searches give wrong
/// answers and inserts break the order.
///
/// It is implemented for any `Fn(&str, &str) -> Ordering`.
pub trait Collation {
    fn compare(&self, a: &str, b: &str) -> Ordering;
}

impl<F: Fn(&str, &str) -> Ordering> Collation for F {
    fn compare(&self, a: &str, b: &str) -> Ordering {
        self(a, b)
    }
}

/// Strings compared as bytes, which for UTF-8 is the order of their code points.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Bytewise;

impl Collation for Bytewise {
    fn compare(&self, a: &str, b: &str) -> Ordering {
        a.cmp(b)
    }
}

/// Strings compared as bytes with ASCII letters folded to lower case: "a" and "A" are
/// equal.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AsciiCaseInsensitive;

impl Collation for AsciiCaseInsensitive {
    fn compare(&self, a: &str, b: &str) -> Ordering {
        let a = a.bytes().map(|b| b.to_ascii_lowercase());
        a.cmp(b.bytes().map(|b| b.to_ascii_lowercase()))
    }
}

/// A set of strings in a collation's order, each an entry of a [`DelimitedList`]. A
/// string the collation calls `Equal` to one there is a duplicate, and is refused: the
/// first one inserted stays. The entry limit is on a string's length in bytes.
///
/// Every call but the iterators is one walk of the tree and one search, as
/// [`DelimitedList::search_by`] makes, and an edit adds one edit. An entry that is not
/// UTF-8 is [`Error::Malformed`] when it is read.
#[derive(Debug, Clone, Copy)]
pub struct CollatedStringSet<L> {
    list: DelimitedList,
    collation: L,
}

/// A list of strings in a collation's order. It keeps duplicates: an equal string goes
/// after the ones there, and `remove` takes out the first. Its calls cost what
/// [`CollatedStringSet`]'s do.
#[derive(Debug, Clone, Copy)]
pub struct CollatedStringList<L> {
    list: DelimitedList,
    collation: L,
}

/// A map of strings to strings, ordered by key as bytes. Each entry is the key, `0xFE`,
/// then the value; the entry limit counts the whole of it. Its calls cost what
/// [`CollatedStringSet`]'s do; replacing a value is a delete and an insert.
///
/// An entry with no `0xFE` is [`Error::Malformed`].
#[derive(Debug, Clone, Copy)]
pub struct StringStringMap {
    list: DelimitedList,
}

/// A map of numbers to strings, ordered by key. Each entry is the key stored seven bits
/// to a byte (see [`SevenBitKey`]), so that a scan for `0xFF` never stops inside it,
/// then the value; the entry limit counts both. Its calls cost what
/// [`CollatedStringSet`]'s do; replacing a value is a delete and an insert.
///
/// An entry shorter than its key, or with a key byte of `0x80` or more, is
/// [`Error::Malformed`].
pub struct FixedKeyStringMap<K> {
    list: DelimitedList,
    keys: PhantomData<fn() -> K>,
}

impl<K> Clone for FixedKeyStringMap<K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K> Copy for FixedKeyStringMap<K> {}

impl<K> fmt::Debug for FixedKeyStringMap<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedKeyStringMap")
            .field("list", &self.list)
            .finish()
    }
}

fn utf8(key: RecordKey, bytes: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(bytes).map_err(|_| Error::malformed(key, "an entry that is not UTF-8"))
}

fn string(key: RecordKey, bytes: Vec<u8>) -> Result<String, Error> {
    String::from_utf8(bytes).map_err(|_| Error::malformed(key, "an entry that is not UTF-8"))
}

/// A `StringStringMap` entry's key and value.
fn split(key: RecordKey, entry: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let at = entry
        .iter()
        .position(|&b| b == SEP)
        .ok_or(Error::malformed(key, "a key and value entry with no 0xFE"))?;
    Ok((&entry[..at], &entry[at + 1..]))
}

fn string_pair(key: RecordKey, entry: Vec<u8>) -> Result<(String, String), Error> {
    let (k, v) = split(key, &entry)?;
    Ok((utf8(key, k)?.to_owned(), utf8(key, v)?.to_owned()))
}

/// A `FixedKeyStringMap` entry's key.
fn entry_key<K: SevenBitKey>(key: RecordKey, entry: &[u8]) -> Result<K, Error> {
    decode_key(entry).ok_or(Error::malformed(
        key,
        "an entry that does not start with a key",
    ))
}

fn keyed_string<K: SevenBitKey>(key: RecordKey, mut entry: Vec<u8>) -> Result<(K, String), Error> {
    let k = entry_key(key, &entry)?;
    entry.drain(..K::WIDTH);
    Ok((k, string(key, entry)?))
}

/// The comparator of a search for `value` under `collation`.
fn collated<'a, L: Collation>(
    list: &DelimitedList,
    collation: &'a L,
    value: &'a str,
) -> impl FnMut(&[u8]) -> Result<Ordering, Error> + 'a {
    let key = list.key();
    move |entry| Ok(collation.compare(utf8(key, entry)?, value))
}

macro_rules! collated_common {
    () => {
        pub const fn at(key: RecordKey, collation: L) -> Self {
            Self {
                list: DelimitedList::at(key),
                collation,
            }
        }

        /// The same collection with another limit on a string's length in bytes.
        pub fn max_entry_len(self, limit: usize) -> Self {
            Self {
                list: self.list.max_entry_len(limit),
                ..self
            }
        }

        pub const fn key(&self) -> RecordKey {
            self.list.key()
        }

        pub fn contains<S: Snapshot>(&self, s: &S, value: &str) -> Result<bool, Error> {
            let cmp = collated(&self.list, &self.collation, value);
            Ok(self.list.search_by(s, cmp)?.is_found())
        }

        /// Whether there are no strings: one walk of the tree. An empty collection is a
        /// missing record.
        pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error> {
            self.list.is_empty(s)
        }

        /// Every string, in order, read as [`DelimitedList::iter_from`] reads.
        pub fn iter<'s, S: Snapshot>(
            &self,
            s: &'s S,
        ) -> Result<StringEntries<'s, String, S::Connector>, Error> {
            Ok(StringEntries::new(self.list.iter_from(s, 0)?, string))
        }

        /// The strings from the first that does not compare `Less` than `from`, in
        /// order: one search, then read as [`iter`](Self::iter) reads.
        pub fn iter_from<'s, S: Snapshot>(
            &self,
            s: &'s S,
            from: &str,
        ) -> Result<StringEntries<'s, String, S::Connector>, Error> {
            let cmp = collated(&self.list, &self.collation, from);
            Ok(StringEntries::new(self.list.iter_by(s, cmp)?, string))
        }

        /// Removes the first string equal to `value`, and returns whether there was
        /// one.
        pub fn remove<C: Connector>(&self, tx: &mut Tx<C>, value: &str) -> Result<bool, Error> {
            let cmp = collated(&self.list, &self.collation, value);
            match self.list.search_by(&*tx, cmp)? {
                EntrySearch::Found { offset, entry } => {
                    self.list.delete_entry(tx, offset, entry.len())?;
                    Ok(true)
                }
                EntrySearch::Missing { .. } => Ok(false),
            }
        }
    };
}

impl<L: Collation> CollatedStringSet<L> {
    collated_common!();

    /// Inserts `value` unless an equal string is there, and returns whether it did.
    /// [`Error::EntryTooLong`] over the limit.
    pub fn insert<C: Connector>(&self, tx: &mut Tx<C>, value: &str) -> Result<bool, Error> {
        self.list.check_entry(value.as_bytes())?;
        let cmp = collated(&self.list, &self.collation, value);
        match self.list.search_by(&*tx, cmp)? {
            EntrySearch::Found { .. } => Ok(false),
            EntrySearch::Missing { offset } => {
                self.list.insert_entry(tx, offset, value.as_bytes())?;
                Ok(true)
            }
        }
    }
}

impl<L: Collation> CollatedStringList<L> {
    collated_common!();

    /// Inserts `value` after any equal strings. [`Error::EntryTooLong`] over the limit.
    pub fn insert<C: Connector>(&self, tx: &mut Tx<C>, value: &str) -> Result<(), Error> {
        self.list.check_entry(value.as_bytes())?;
        let cmp = collated(&self.list, &self.collation, value);
        let offset = self.list.upper_bound_by(&*tx, cmp)?;
        self.list.insert_entry(tx, offset, value.as_bytes())
    }
}

/// The calls the two maps share, given how each finds an entry's key and value.
macro_rules! map_common {
    ($key:ty, $by:ident, $value_of:ident, $entry:ident) => {
        /// Sets `key`'s value, and returns the old one. [`Error::EntryTooLong`] if the
        /// entry is over the limit.
        pub fn insert<C: Connector>(
            &self,
            tx: &mut Tx<C>,
            key: $key,
            value: &str,
        ) -> Result<Option<String>, Error> {
            let entry = Self::$entry(key, value);
            self.list.check_entry(&entry)?;
            match self.list.search_by(&*tx, self.$by(key))? {
                EntrySearch::Found { offset, entry: old } => {
                    let old_value = self.$value_of(&old)?.to_owned();
                    self.list.delete_entry(tx, offset, old.len())?;
                    self.list.insert_entry(tx, offset, &entry)?;
                    Ok(Some(old_value))
                }
                EntrySearch::Missing { offset } => {
                    self.list.insert_entry(tx, offset, &entry)?;
                    Ok(None)
                }
            }
        }

        pub fn get<S: Snapshot>(&self, s: &S, key: $key) -> Result<Option<String>, Error> {
            match self.list.search_by(s, self.$by(key))? {
                EntrySearch::Found { entry, .. } => Ok(Some(self.$value_of(&entry)?.to_owned())),
                EntrySearch::Missing { .. } => Ok(None),
            }
        }

        /// Removes `key`, and returns its value.
        pub fn remove<C: Connector>(
            &self,
            tx: &mut Tx<C>,
            key: $key,
        ) -> Result<Option<String>, Error> {
            match self.list.search_by(&*tx, self.$by(key))? {
                EntrySearch::Found { offset, entry } => {
                    let value = self.$value_of(&entry)?.to_owned();
                    self.list.delete_entry(tx, offset, entry.len())?;
                    Ok(Some(value))
                }
                EntrySearch::Missing { .. } => Ok(None),
            }
        }

        /// Whether there are no keys: one walk of the tree. An empty map is a missing
        /// record.
        pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error> {
            self.list.is_empty(s)
        }

        pub const fn key(&self) -> RecordKey {
            self.list.key()
        }
    };
}

impl StringStringMap {
    pub const fn at(key: RecordKey) -> Self {
        Self {
            list: DelimitedList::at(key),
        }
    }

    /// The same map with another limit on an entry's length in bytes: the key, the
    /// value and the byte between them.
    pub const fn max_entry_len(self, limit: usize) -> Self {
        Self {
            list: self.list.max_entry_len(limit),
        }
    }

    map_common!(&str, by_key, value_of, entry);

    /// Every pair, in key order.
    pub fn iter<'s, S: Snapshot>(
        &self,
        s: &'s S,
    ) -> Result<StringEntries<'s, (String, String), S::Connector>, Error> {
        Ok(StringEntries::new(self.list.iter_from(s, 0)?, string_pair))
    }

    /// The pairs from the first key not below `from`, in key order.
    pub fn iter_from<'s, S: Snapshot>(
        &self,
        s: &'s S,
        from: &str,
    ) -> Result<StringEntries<'s, (String, String), S::Connector>, Error> {
        Ok(StringEntries::new(
            self.list.iter_by(s, self.by_key(from))?,
            string_pair,
        ))
    }

    fn entry(key: &str, value: &str) -> Vec<u8> {
        let mut entry = Vec::with_capacity(key.len() + 1 + value.len());
        entry.extend_from_slice(key.as_bytes());
        entry.push(SEP);
        entry.extend_from_slice(value.as_bytes());
        entry
    }

    fn by_key<'a>(&self, key: &'a str) -> impl FnMut(&[u8]) -> Result<Ordering, Error> + 'a {
        let record = self.list.key();
        move |entry| Ok(split(record, entry)?.0.cmp(key.as_bytes()))
    }

    fn value_of<'e>(&self, entry: &'e [u8]) -> Result<&'e str, Error> {
        utf8(self.list.key(), split(self.list.key(), entry)?.1)
    }
}

impl<K: SevenBitKey> FixedKeyStringMap<K> {
    pub const fn at(key: RecordKey) -> Self {
        Self {
            list: DelimitedList::at(key),
            keys: PhantomData,
        }
    }

    /// The same map with another limit on an entry's length in bytes: the key's
    /// `K::WIDTH` bytes and the value.
    pub const fn max_entry_len(self, limit: usize) -> Self {
        Self {
            list: self.list.max_entry_len(limit),
            keys: PhantomData,
        }
    }

    map_common!(K, by_key, value_of, entry);

    /// Every pair, in key order.
    pub fn iter<'s, S: Snapshot>(
        &self,
        s: &'s S,
    ) -> Result<StringEntries<'s, (K, String), S::Connector>, Error> {
        Ok(StringEntries::new(
            self.list.iter_from(s, 0)?,
            keyed_string::<K>,
        ))
    }

    /// The pairs from the first key not below `from`, in key order.
    pub fn iter_from<'s, S: Snapshot>(
        &self,
        s: &'s S,
        from: K,
    ) -> Result<StringEntries<'s, (K, String), S::Connector>, Error> {
        let entries = self.list.iter_by(s, self.by_key(from))?;
        Ok(StringEntries::new(entries, keyed_string::<K>))
    }

    fn entry(key: K, value: &str) -> Vec<u8> {
        let mut entry = Vec::with_capacity(K::WIDTH + value.len());
        encode_key(key, &mut entry);
        entry.extend_from_slice(value.as_bytes());
        entry
    }

    fn by_key(&self, key: K) -> impl FnMut(&[u8]) -> Result<Ordering, Error> + use<K> {
        let record = self.list.key();
        move |entry| Ok(entry_key::<K>(record, entry)?.cmp(&key))
    }

    fn value_of<'e>(&self, entry: &'e [u8]) -> Result<&'e str, Error> {
        entry_key::<K>(self.list.key(), entry)?;
        utf8(self.list.key(), &entry[K::WIDTH..])
    }
}

/// The entries of one of the string collections, decoded: a `String`, or a pair. Each
/// item is a `Result`; after an error it ends.
pub struct StringEntries<'a, T, C: Connector = LocalConnector> {
    entries: Entries<'a, C>,
    decode: fn(RecordKey, Vec<u8>) -> Result<T, Error>,
    failed: bool,
}

impl<'a, T, C: Connector> StringEntries<'a, T, C> {
    fn new(entries: Entries<'a, C>, decode: fn(RecordKey, Vec<u8>) -> Result<T, Error>) -> Self {
        Self {
            entries,
            decode,
            failed: false,
        }
    }
}

impl<T, C: Connector> Iterator for StringEntries<'_, T, C> {
    type Item = Result<T, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let key = self.entries.key();
        let item = self
            .entries
            .next()?
            .and_then(|(_, entry)| (self.decode)(key, entry));
        self.failed = item.is_err();
        Some(item)
    }
}

impl<T, C: Connector> FusedIterator for StringEntries<'_, T, C> {}

impl<T, C: Connector> fmt::Debug for StringEntries<'_, T, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StringEntries")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}
