//! What the services send each other: addresses, time, ids, the frame layout and the
//! primitives every message is encoded with.
//!
//! Every message travels as a frame of bytes, even between threads of one process, so
//! nothing but bytes can cross between services. A frame is a fixed header followed
//! by the body of one [`Message`]:
//!
//! ```text
//! [version: u8] [kind: u8] [reserved: u16 = 0] [request id: u64] [from: u64]
//! [body length: u32] [body]
//! ```
//!
//! Integers are little-endian. A reply repeats the request id of the message it
//! answers.

use std::fmt;
use std::time::Duration;

pub mod chunk;
pub mod disk;
pub mod message;
pub mod partition;
pub mod retention;
pub mod runs;
pub mod sweep;

pub use message::{BlockState, Message, RejectReason, RewriteEnd};
pub use partition::{
    Bounds, CommitRejection, HeldPartition, LogEntry, NO_GROUP, Outcome, PartitionMeta, TreeCaps,
};
pub use retention::{Keep, KeptSnapshot, MOST_SNAPSHOTS, Retention, RetentionChange, Snapshots};
pub use runs::Run;
pub use sweep::{ListedBlock, ListedPartition, Sweep};

/// The frame format version.
pub const VERSION: u8 = 1;

/// The bytes before a frame's body.
pub const HEADER_LEN: usize = 24;

/// The largest frame, header included.
pub const MAX_FRAME: usize = 2 << 20;

/// The most bytes a [`Message::WriteTo`] or [`Message::Allocation`] can carry and
/// still fit in a frame.
pub const MAX_PAYLOAD: usize = MAX_FRAME - HEADER_LEN - 64;

/// The address of one service or one client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u64);

impl NodeId {
    /// The well-known address of the block lookup service.
    pub const LOOKUP: NodeId = NodeId(0);
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "node {}", self.0)
    }
}

/// Milliseconds since 1970. Services are given the time and never read
/// a clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Time(pub u64);

impl Time {
    /// The time `d` after this one.
    pub fn after(self, d: Duration) -> Time {
        Time(self.0.saturating_add(millis(d)))
    }

    /// How long after `earlier` this is, or zero if it is not later.
    pub fn since(self, earlier: Time) -> Duration {
        Duration::from_millis(self.0.saturating_sub(earlier.0))
    }
}

impl fmt::Display for Time {
    /// The date and the time of day in UTC, to the minute.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let minutes = self.0 / 60_000;
        let (day, minute) = (minutes / 1440, minutes % 1440);
        // Days are counted from 1 March of the year 0, so that a leap day ends its year. An
        // era is 400 years, which always have the same number of days.
        let day = day + 719_468;
        let (era, day) = (day / 146_097, day % 146_097);
        let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
        let day = day - (365 * year + year / 4 - year / 100);
        let month = (5 * day + 2) / 153;
        let day = day - (153 * month + 2) / 5 + 1;
        let (month, turned) = if month < 10 {
            (month + 3, 0)
        } else {
            (month - 9, 1)
        };
        let year = era * 400 + year + turned;
        let (hour, minute) = (minute / 60, minute % 60);
        write!(f, "{year}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
    }
}

/// A duration in whole milliseconds, rounded up so that a short nonzero wait never
/// becomes no wait.
pub fn millis(d: Duration) -> u64 {
    let ms = d.as_millis() + u128::from(!d.subsec_nanos().is_multiple_of(1_000_000));
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// Identifies one allocation: a run of bytes stored in a block by one write. It fills
/// a [`BlockKey`](crate::block_store::BlockKey) exactly:
///
/// ```text
/// [block_id: 64 bits] [client_id: 32 bits] [seq: 32 bits]
///  most significant                  least significant
/// ```
///
/// The derived order is the numeric order of the packed value: by block, then client,
/// then the order that client wrote in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AllocId {
    pub block_id: u64,
    pub client_id: u32,
    pub seq: u32,
}

impl AllocId {
    pub fn from_u128(value: u128) -> Self {
        Self {
            block_id: (value >> 64) as u64,
            client_id: (value >> 32) as u32,
            seq: value as u32,
        }
    }

    pub fn as_u128(self) -> u128 {
        (u128::from(self.block_id) << 64)
            | (u128::from(self.client_id) << 32)
            | u128::from(self.seq)
    }

    /// The id within its block: `client_id` and `seq` packed as `[client_id][seq]`.
    /// Ordering these is ordering by client, then by seq.
    pub fn local(self) -> u64 {
        (u64::from(self.client_id) << 32) | u64::from(self.seq)
    }

    /// The allocation in `block_id` whose id within the block is `local`.
    pub fn from_local(block_id: u64, local: u64) -> Self {
        Self {
            block_id,
            client_id: (local >> 32) as u32,
            seq: local as u32,
        }
    }
}

impl fmt::Display for AllocId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.as_u128())
    }
}

/// The checksum of an allocation: CRC-32C over its id, its length and its bytes.
pub fn allocation_checksum(id: AllocId, bytes: &[u8]) -> u32 {
    let mut head = [0u8; 20];
    head[..16].copy_from_slice(&id.as_u128().to_le_bytes());
    head[16..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    crc32c_append(crc32c(&head), bytes)
}

/// Why a frame could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// The bytes end before the frame or a field does.
    Truncated,
    /// The frame is longer than its header says, or longer than [`MAX_FRAME`].
    TooLong,
    /// The frame is from a version this code does not speak.
    Version(u8),
    /// No message has this kind.
    UnknownKind(u8),
    /// A field holds a value it cannot hold.
    Invalid(&'static str),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::Truncated => write!(f, "truncated frame"),
            WireError::TooLong => write!(f, "frame too long"),
            WireError::Version(v) => write!(f, "unknown frame version {v}"),
            WireError::UnknownKind(k) => write!(f, "unknown message kind {k}"),
            WireError::Invalid(what) => write!(f, "invalid frame: {what}"),
        }
    }
}

impl std::error::Error for WireError {}

/// A decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub request_id: u64,
    pub from: NodeId,
    pub message: Message,
}

/// Encodes `message` as a frame from `from`.
pub fn encode_frame(request_id: u64, from: NodeId, message: &Message) -> Vec<u8> {
    let mut w = Writer::new();
    w.u8(VERSION);
    w.u8(message.kind());
    w.u16(0);
    w.u64(request_id);
    w.u64(from.0);
    w.u32(0); // the body length, filled in below
    message.encode_body(&mut w);
    let mut bytes = w.into_bytes();
    let body = (bytes.len() - HEADER_LEN) as u32;
    bytes[20..24].copy_from_slice(&body.to_le_bytes());
    debug_assert!(bytes.len() <= MAX_FRAME, "frame of {} bytes", bytes.len());
    bytes
}

/// Decodes a frame. Rejects one that is short, too long, from another version or of
/// an unknown kind, and one whose body does not decode exactly.
pub fn decode_frame(bytes: &[u8]) -> Result<Frame, WireError> {
    if bytes.len() > MAX_FRAME {
        return Err(WireError::TooLong);
    }
    let mut r = Reader::new(bytes);
    let version = r.u8()?;
    if version != VERSION {
        return Err(WireError::Version(version));
    }
    let kind = r.u8()?;
    if r.u16()? != 0 {
        return Err(WireError::Invalid("reserved bits are set"));
    }
    let request_id = r.u64()?;
    let from = NodeId(r.u64()?);
    let body_len = r.u32()? as usize;
    let body = r.rest();
    if body.len() < body_len {
        return Err(WireError::Truncated);
    }
    if body.len() > body_len {
        return Err(WireError::TooLong);
    }
    let mut r = Reader::new(body);
    let message = Message::decode_body(kind, &mut r)?;
    r.finish()?;
    Ok(Frame {
        request_id,
        from,
        message,
    })
}

/// Appends little-endian fields to a buffer.
#[derive(Debug, Default)]
pub struct Writer(Vec<u8>);

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    pub fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    pub fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u128(&mut self, v: u128) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    /// Bytes as they are, with no length.
    pub fn raw(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    /// A `u32` length, then the bytes.
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.u32(bytes.len() as u32);
        self.raw(bytes);
    }

    /// A tag byte, then the value if there is one.
    pub fn option_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.u8(0),
            Some(v) => {
                self.u8(1);
                self.u64(v);
            }
        }
    }

    /// A tag byte, then the value if there is one.
    pub fn option_u128(&mut self, v: Option<u128>) {
        match v {
            None => self.u8(0),
            Some(v) => {
                self.u8(1);
                self.u128(v);
            }
        }
    }

    /// A name or a type: a `u8` length, then its UTF-8 bytes. It must be 1 to 255
    /// bytes long.
    pub fn name(&mut self, name: &str) {
        debug_assert!((1..=partition::MAX_NAME).contains(&name.len()));
        self.u8(name.len() as u8);
        self.raw(name.as_bytes());
    }

    /// A `u32` count, then each id.
    pub fn nodes(&mut self, nodes: &[NodeId]) {
        self.u32(nodes.len() as u32);
        for node in nodes {
            self.u64(node.0);
        }
    }
}

/// Reads little-endian fields from a buffer, failing at its end.
#[derive(Debug)]
pub struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    /// How many bytes are left.
    pub fn remaining(&self) -> usize {
        self.bytes.len()
    }

    /// Takes every byte that is left.
    pub fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.bytes)
    }

    /// Fails unless every byte has been read.
    pub fn finish(&self) -> Result<(), WireError> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(WireError::TooLong)
        }
    }

    pub fn raw(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        if self.bytes.len() < n {
            return Err(WireError::Truncated);
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        Ok(self.raw(N)?.try_into().expect("raw returns N bytes"))
    }

    pub fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.array::<1>()?[0])
    }

    pub fn bool(&mut self) -> Result<bool, WireError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(WireError::Invalid("a flag is neither 0 nor 1")),
        }
    }

    pub fn u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub fn u128(&mut self) -> Result<u128, WireError> {
        Ok(u128::from_le_bytes(self.array()?))
    }

    pub fn bytes(&mut self) -> Result<Vec<u8>, WireError> {
        let n = self.u32()? as usize;
        Ok(self.raw(n)?.to_vec())
    }

    pub fn option_u64(&mut self) -> Result<Option<u64>, WireError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u64()?)),
            _ => Err(WireError::Invalid("an option tag is neither 0 nor 1")),
        }
    }

    pub fn option_u128(&mut self) -> Result<Option<u128>, WireError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u128()?)),
            _ => Err(WireError::Invalid("an option tag is neither 0 nor 1")),
        }
    }

    pub fn name(&mut self) -> Result<String, WireError> {
        let n = usize::from(self.u8()?);
        if n == 0 {
            return Err(WireError::Invalid("an empty name"));
        }
        String::from_utf8(self.raw(n)?.to_vec())
            .map_err(|_| WireError::Invalid("a name that is not UTF-8"))
    }

    pub fn nodes(&mut self) -> Result<Vec<NodeId>, WireError> {
        let n = self.count(8)?;
        (0..n).map(|_| Ok(NodeId(self.u64()?))).collect()
    }

    /// A `u32` count of items that take at least `least` bytes each. Fails when the
    /// rest of the buffer cannot hold that many, so a bad count allocates nothing.
    pub fn count(&mut self, least: usize) -> Result<usize, WireError> {
        let n = self.u32()? as usize;
        if n.saturating_mul(least) > self.bytes.len() {
            return Err(WireError::Truncated);
        }
        Ok(n)
    }
}

/// CRC-32C (Castagnoli), as used by iSCSI and ext4.
pub fn crc32c(bytes: &[u8]) -> u32 {
    crc32c_append(0, bytes)
}

/// The CRC-32C of the bytes that gave `crc`, followed by `bytes`.
pub fn crc32c_append(crc: u32, bytes: &[u8]) -> u32 {
    let mut crc = !crc;
    for &b in bytes {
        crc = CRC32C_TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

const CRC32C_TABLE: [u32; 256] = {
    // The Castagnoli polynomial, bit-reversed.
    const POLY: u32 = 0x82f6_3b78;
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_printed_as_a_date() {
        const DAY: u64 = 86_400_000;
        for (ms, printed) in [
            (0, "1970-01-01 00:00 UTC"),
            (58 * DAY, "1970-02-28 00:00 UTC"),
            (59 * DAY - 1, "1970-02-28 23:59 UTC"),
            (59 * DAY, "1970-03-01 00:00 UTC"),
            (951_782_400_000, "2000-02-29 00:00 UTC"),
            (951_868_800_000, "2000-03-01 00:00 UTC"),
            (1_704_067_199_999, "2023-12-31 23:59 UTC"),
            (1_709_210_096_000, "2024-02-29 12:34 UTC"),
            (4_107_542_400_000, "2100-03-01 00:00 UTC"),
        ] {
            assert_eq!(Time(ms).to_string(), printed);
        }
    }

    #[test]
    fn crc32c_check_values() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        assert_eq!(crc32c(&[0u8; 32]), 0x8a91_36aa);
        assert_eq!(crc32c(&[0xffu8; 32]), 0x62a8_ab43);
    }

    #[test]
    fn crc32c_append_matches_one_pass() {
        let data = b"the quick brown fox jumps over the lazy dog";
        for split in 0..=data.len() {
            let (a, b) = data.split_at(split);
            assert_eq!(crc32c_append(crc32c(a), b), crc32c(data));
        }
    }

    #[test]
    fn alloc_id_packs_in_order() {
        let id = AllocId {
            block_id: 0x0102_0304_0506_0708,
            client_id: 0x090a_0b0c,
            seq: 0x0d0e_0f10,
        };
        assert_eq!(id.as_u128(), 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10);
        assert_eq!(AllocId::from_u128(id.as_u128()), id);

        let ids = [
            AllocId {
                block_id: 1,
                client_id: 0,
                seq: 5,
            },
            AllocId {
                block_id: 1,
                client_id: 1,
                seq: 0,
            },
            AllocId {
                block_id: 2,
                client_id: 0,
                seq: 0,
            },
        ];
        for pair in ids.windows(2) {
            assert!(pair[0] < pair[1]);
            assert!(pair[0].as_u128() < pair[1].as_u128());
        }
    }

    #[test]
    fn allocation_checksum_covers_the_id_and_the_bytes() {
        let a = AllocId {
            block_id: 1,
            client_id: 2,
            seq: 3,
        };
        let b = AllocId {
            block_id: 2,
            client_id: 2,
            seq: 3,
        };
        assert_ne!(allocation_checksum(a, b"x"), allocation_checksum(b, b"x"));
        assert_ne!(allocation_checksum(a, b"x"), allocation_checksum(a, b"y"));
        assert_ne!(allocation_checksum(a, b""), allocation_checksum(a, b"\0"));
    }

    #[test]
    fn millis_rounds_up() {
        assert_eq!(millis(Duration::ZERO), 0);
        assert_eq!(millis(Duration::from_nanos(1)), 1);
        assert_eq!(millis(Duration::from_millis(7)), 7);
        assert_eq!(millis(Duration::from_micros(7001)), 8);
    }
}
