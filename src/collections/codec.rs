//! How elements are stored: fixed-width elements, the 7-bit keys of
//! `FixedKeyStringMap`, and the one helper every read goes through.

use std::io::{Read, Seek, SeekFrom};

use super::Error;
use crate::magoi::{Connector, Record, RecordKey, Snapshot};

/// An element of a fixed-width collection: always `WIDTH` bytes.
///
/// The types given here are stored so that byte order is value order: unsigned
/// integers big-endian, signed ones big-endian with the sign bit flipped, `[u8; N]` as
/// it is, [`RecordKey`] as its `u128`, and `(A, B)` as `A` then `B`. The library itself
/// compares decoded values with `Ord`, so a type of the caller's own need not keep
/// that property.
pub trait FixedWidth: Sized {
    /// The bytes one element takes.
    const WIDTH: usize;

    /// Writes the element into `out`, which is `WIDTH` bytes.
    fn encode(&self, out: &mut [u8]);

    /// Reads an element from `bytes`, which are `WIDTH` bytes.
    fn decode(bytes: &[u8]) -> Self;
}

macro_rules! unsigned {
    ($($t:ty),*) => {$(
        impl FixedWidth for $t {
            const WIDTH: usize = size_of::<$t>();

            fn encode(&self, out: &mut [u8]) {
                out.copy_from_slice(&self.to_be_bytes());
            }

            fn decode(bytes: &[u8]) -> Self {
                <$t>::from_be_bytes(bytes.try_into().expect("WIDTH bytes"))
            }
        }
    )*};
}

macro_rules! signed {
    ($($t:ty => $u:ty),*) => {$(
        /// Big-endian with the sign bit flipped, so that byte order is value order.
        impl FixedWidth for $t {
            const WIDTH: usize = size_of::<$t>();

            fn encode(&self, out: &mut [u8]) {
                let flipped = (*self as $u) ^ (1 << (<$u>::BITS - 1));
                out.copy_from_slice(&flipped.to_be_bytes());
            }

            fn decode(bytes: &[u8]) -> Self {
                let flipped = <$u>::from_be_bytes(bytes.try_into().expect("WIDTH bytes"));
                (flipped ^ (1 << (<$u>::BITS - 1))) as $t
            }
        }
    )*};
}

unsigned!(u8, u16, u32, u64, u128);
signed!(i8 => u8, i16 => u16, i32 => u32, i64 => u64, i128 => u128);

impl<const N: usize> FixedWidth for [u8; N] {
    const WIDTH: usize = N;

    fn encode(&self, out: &mut [u8]) {
        out.copy_from_slice(self);
    }

    fn decode(bytes: &[u8]) -> Self {
        bytes.try_into().expect("WIDTH bytes")
    }
}

/// Its `u128`, big-endian.
impl FixedWidth for RecordKey {
    const WIDTH: usize = 16;

    fn encode(&self, out: &mut [u8]) {
        self.as_u128().encode(out);
    }

    fn decode(bytes: &[u8]) -> Self {
        RecordKey::from_u128(u128::decode(bytes))
    }
}

/// `A`, then `B`.
impl<A: FixedWidth, B: FixedWidth> FixedWidth for (A, B) {
    const WIDTH: usize = A::WIDTH + B::WIDTH;

    fn encode(&self, out: &mut [u8]) {
        let (a, b) = out.split_at_mut(A::WIDTH);
        self.0.encode(a);
        self.1.encode(b);
    }

    fn decode(bytes: &[u8]) -> Self {
        let (a, b) = bytes.split_at(A::WIDTH);
        (A::decode(a), B::decode(b))
    }
}

/// The key of a `FixedKeyStringMap`: a number of `BITS` bits, stored seven bits to a
/// byte, most significant first. Every byte is below `0x80`, so a scan for `0xFF` never
/// stops inside a key; the key has a fixed width, `WIDTH`; and byte order is numeric
/// order.
pub trait SevenBitKey: Copy + Ord {
    /// The number's width in bits, at most 128.
    const BITS: u32;

    /// The bytes the key takes: seven bits to a byte.
    const WIDTH: usize = Self::BITS.div_ceil(7) as usize;

    /// The key as a number below `2^BITS`.
    fn to_bits(self) -> u128;

    /// The key from a number below `2^BITS`.
    fn from_bits(bits: u128) -> Self;
}

macro_rules! seven_bit {
    ($($t:ty),*) => {$(
        impl SevenBitKey for $t {
            const BITS: u32 = <$t>::BITS;

            fn to_bits(self) -> u128 {
                self.into()
            }

            fn from_bits(bits: u128) -> Self {
                <$t>::try_from(bits).expect("below 2^BITS")
            }
        }
    )*};
}

seven_bit!(u32, u64, u128);

impl SevenBitKey for RecordKey {
    const BITS: u32 = 128;

    fn to_bits(self) -> u128 {
        self.as_u128()
    }

    fn from_bits(bits: u128) -> Self {
        RecordKey::from_u128(bits)
    }
}

/// Adds `key`'s `K::WIDTH` bytes to `out`.
pub(super) fn encode_key<K: SevenBitKey>(key: K, out: &mut Vec<u8>) {
    let bits = key.to_bits();
    for i in (0..K::WIDTH).rev() {
        out.push(((bits >> (7 * i)) & 0x7F) as u8);
    }
}

/// The key in the first `K::WIDTH` bytes of `bytes`: `None` if there are fewer, if one
/// is `0x80` or more, or if they hold a number of more than `K::BITS` bits.
pub(super) fn decode_key<K: SevenBitKey>(bytes: &[u8]) -> Option<K> {
    let bytes = bytes.get(..K::WIDTH)?;
    let mut bits: u128 = 0;
    for &b in bytes {
        if b >= 0x80 || bits.leading_zeros() < 7 {
            return None;
        }
        bits = bits << 7 | u128::from(b);
    }
    if K::BITS < 128 && bits >> K::BITS != 0 {
        return None;
    }
    Some(K::from_bits(bits))
}

/// A record opened for reading: the one way the library reads. It knows the record's
/// length from when it was opened, and refuses to read past it, so a call that checks
/// lengths first never meets an unexpected end.
pub(super) struct Reader<'a, C: Connector> {
    record: Record<'a, C>,
}

impl<'a, C: Connector> Reader<'a, C> {
    /// Opens the record: one walk of the tree.
    pub(super) fn open<S: Snapshot<Connector = C>>(
        s: &'a S,
        key: RecordKey,
    ) -> Result<Self, Error> {
        #[cfg(test)]
        counter::add(|c| c.opens += 1);
        Ok(Self {
            record: s.record(key)?,
        })
    }

    pub(super) fn key(&self) -> RecordKey {
        self.record.key()
    }

    /// The record's length when it was opened.
    pub(super) fn len(&self) -> u64 {
        self.record.len()
    }

    /// Fills `buf` from `offset`, which with `buf` must be within the record.
    pub(super) fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        let end = offset.checked_add(buf.len() as u64);
        if end.is_none_or(|end| end > self.len()) {
            debug_assert!(false, "a read past the record's end");
            return Err(Error::malformed(self.key(), "a read past the record's end"));
        }
        #[cfg(test)]
        counter::add(|c| {
            c.reads += 1;
            c.bytes += buf.len() as u64;
        });
        self.record.seek(SeekFrom::Start(offset))?;
        self.record.read_exact(buf)?;
        Ok(())
    }

    /// The `n` bytes from `offset`.
    pub(super) fn read_vec(&mut self, offset: u64, n: usize) -> Result<Vec<u8>, Error> {
        let mut buf = vec![0; n];
        self.read(offset, &mut buf)?;
        Ok(buf)
    }
}

/// The calls that change a transaction's records, and its length, which every edit
/// goes through, so that the tests can count them. Each is a walk of the tree.
pub(super) mod edit {
    use super::Error;
    use crate::magoi::{Connector, RecordKey, Tx};

    fn count() {
        #[cfg(test)]
        super::counter::add(|c| c.edits += 1);
    }

    /// The record's length: one walk, counted as an open.
    pub(in super::super) fn len<C: Connector>(tx: &Tx<C>, key: RecordKey) -> Result<u64, Error> {
        #[cfg(test)]
        super::counter::add(|c| c.opens += 1);
        Ok(tx.len(key)?)
    }

    pub(in super::super) fn insert<C: Connector>(
        tx: &mut Tx<C>,
        key: RecordKey,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), Error> {
        count();
        Ok(tx.insert(key, offset, bytes)?)
    }

    pub(in super::super) fn delete<C: Connector>(
        tx: &mut Tx<C>,
        key: RecordKey,
        offset: u64,
        n: u64,
    ) -> Result<(), Error> {
        count();
        Ok(tx.delete(key, offset, n)?)
    }

    /// An explicit append.
    pub(in super::super) fn append<C: Connector>(
        tx: &mut Tx<C>,
        key: RecordKey,
        bytes: &[u8],
    ) -> Result<(), Error> {
        count();
        Ok(tx.append(key, bytes)?)
    }

    /// Overwrites `bytes` at `offset`, which with `bytes` is within the record, through
    /// a writable handle: one walk to open it and one edit.
    pub(in super::super) fn overwrite<C: Connector>(
        tx: &mut Tx<C>,
        key: RecordKey,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), Error> {
        use std::io::{Seek, SeekFrom, Write};
        #[cfg(test)]
        super::counter::add(|c| c.opens += 1);
        count();
        let mut handle = tx.record_mut(key)?;
        handle.seek(SeekFrom::Start(offset))?;
        handle.write_all(bytes)?;
        handle.finish()?;
        Ok(())
    }

    /// Replaces the whole record.
    pub(in super::super) fn put<C: Connector>(
        tx: &mut Tx<C>,
        key: RecordKey,
        bytes: &[u8],
    ) -> Result<(), Error> {
        count();
        Ok(tx.put(key, bytes)?)
    }
}

/// What the library has read on this thread, for the tests' cost checks.
#[cfg(test)]
pub(crate) mod counter {
    use std::cell::Cell;

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Counts {
        /// Records opened: one walk of the tree each.
        pub(crate) opens: u64,
        /// Reads through an opened record.
        pub(crate) reads: u64,
        /// Bytes those reads asked for.
        pub(crate) bytes: u64,
        /// Edits of a transaction's records.
        pub(crate) edits: u64,
    }

    thread_local! {
        static COUNTS: Cell<Counts> = Cell::new(Counts::default());
    }

    pub(super) fn add(f: impl FnOnce(&mut Counts)) {
        COUNTS.with(|counts| {
            let mut c = counts.get();
            f(&mut c);
            counts.set(c);
        });
    }

    /// What was read since the last call, and starts again from nothing.
    pub(crate) fn take() -> Counts {
        COUNTS.with(|counts| counts.replace(Counts::default()))
    }
}
