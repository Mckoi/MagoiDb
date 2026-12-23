//! A chunk of a sealed block: allocations packed together, compressed as one unit.
//!
//! Before compression a chunk lists what it holds, then holds the bytes in the same
//! order:
//!
//! ```text
//! [count: u32]   count x [client_id: u32] [seq: u32] [length: u32]   the bytes
//! ```
//!
//! So a server can send a chunk as it is stored, and the client can unpack every
//! allocation from it.

use super::{Reader, WireError, Writer};

/// How a chunk is compressed. Only `None` exists so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// Stored as it is.
    None,
}

impl Codec {
    pub fn from_u8(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Codec::None),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Codec::None => 0,
        }
    }

    /// Compresses a raw chunk.
    pub fn compress(self, raw: Vec<u8>) -> Vec<u8> {
        match self {
            Codec::None => raw,
        }
    }

    /// Decompresses a stored chunk, which must come to `raw_len` bytes.
    pub fn decompress(self, stored: &[u8], raw_len: usize) -> Result<Vec<u8>, WireError> {
        let raw = match self {
            Codec::None => stored.to_vec(),
        };
        if raw.len() != raw_len {
            return Err(WireError::Invalid("a chunk has the wrong raw length"));
        }
        Ok(raw)
    }
}

/// What a raw chunk holds beside the allocations' bytes: for each allocation its id and its
/// length, and for the chunk the count.
pub const PER_ALLOCATION: u64 = 12;
pub const PER_CHUNK: u64 = 4;

/// The raw bytes a chunk of these allocations takes.
pub fn raw_len<'a>(allocations: impl IntoIterator<Item = &'a [u8]>) -> usize {
    allocations.into_iter().map(|b| 12 + b.len()).sum::<usize>() + 4
}

/// Packs allocations, given as `(id within the block, bytes)`, into a raw chunk.
pub fn encode(allocations: &[(u64, &[u8])]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(allocations.len() as u32);
    for (id, bytes) in allocations {
        w.u32((id >> 32) as u32);
        w.u32(*id as u32);
        w.u32(bytes.len() as u32);
    }
    for (_, bytes) in allocations {
        w.raw(bytes);
    }
    w.into_bytes()
}

/// Unpacks a raw chunk into `(id within the block, bytes)`.
pub fn decode(raw: &[u8]) -> Result<Vec<(u64, Vec<u8>)>, WireError> {
    let mut r = Reader::new(raw);
    let n = r.count(12)?;
    let mut list = Vec::with_capacity(n);
    for _ in 0..n {
        let id = (u64::from(r.u32()?) << 32) | u64::from(r.u32()?);
        list.push((id, r.u32()? as usize));
    }
    let mut out = Vec::with_capacity(n);
    for (id, len) in list {
        out.push((id, r.raw(len)?.to_vec()));
    }
    r.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_round_trip() {
        let allocations: Vec<(u64, &[u8])> =
            vec![(1, b"one"), (2, b""), ((7 << 32) | 3, b"seven three")];
        let raw = encode(&allocations);
        assert_eq!(raw.len(), raw_len(allocations.iter().map(|a| a.1)));
        let back = decode(&raw).unwrap();
        assert_eq!(back.len(), 3);
        for ((id, bytes), (bid, bback)) in allocations.iter().zip(&back) {
            assert_eq!(id, bid);
            assert_eq!(*bytes, bback.as_slice());
        }
        assert_eq!(decode(&encode(&[])).unwrap(), vec![]);
    }

    #[test]
    fn damaged_chunks_do_not_decode() {
        let raw = encode(&[(1, b"one"), (2, b"two")]);
        for cut in 0..raw.len() {
            assert!(decode(&raw[..cut]).is_err(), "cut at {cut}");
        }
        let mut long = raw.clone();
        long.push(0);
        assert!(decode(&long).is_err());
    }

    #[test]
    fn the_none_codec_checks_the_length() {
        let raw = encode(&[(1, b"one")]);
        let stored = Codec::None.compress(raw.clone());
        assert_eq!(Codec::None.decompress(&stored, raw.len()).unwrap(), raw);
        assert!(Codec::None.decompress(&stored, raw.len() + 1).is_err());
        assert_eq!(Codec::from_u8(Codec::None.as_u8()), Some(Codec::None));
        assert_eq!(Codec::from_u8(1), None);
    }
}
