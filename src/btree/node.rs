//! The tree's nodes in memory, and the encoding of branch blocks.
//!
//! Stored and in-memory nodes share one representation. A branch is a list of
//! [`Entry`] values, and each entry's [`Child`] is either still in the store, a hole,
//! or loaded into memory. A branch read from the store holds only stored children and
//! holes.

use crate::block_store::BlockKey;

use super::BTreeError;

/// Bytes in one encoded entry. It is also what an entry of an in-memory branch counts
/// as toward the memory budget.
pub(crate) const ENTRY_BYTES: usize = 40;

/// Bytes in a branch block's header: level, reserved byte and entry count.
pub(crate) const HEADER_BYTES: usize = 4;

/// Set in an encoded child size to mark a hole. The other 63 bits are its length.
const HOLE_FLAG: u64 = 1 << 63;

/// One entry of a branch: a child, the record bytes under it and the highest record
/// key under it.
#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) child: Child,
    /// Record bytes under the child, holes included.
    pub(crate) size: u64,
    /// The highest record key under the child. For a leaf or hole, its record's key.
    pub(crate) key: u128,
}

/// A bottom-level entry of one version, taken as it is into another: a leaf by its
/// block, or a hole. Its record key is the record it is grafted into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Graft {
    /// The leaf's block, or `None` for a hole.
    pub(crate) block: Option<BlockKey>,
    pub(crate) size: u64,
}

impl Graft {
    /// The entry for this graft in record `key`.
    pub(crate) fn entry(self, key: u128) -> Entry {
        match self.block {
            Some(block) => Entry::stored(block, self.size, key),
            None => Entry::hole(self.size, key),
        }
    }
}

/// The child an entry refers to.
#[derive(Debug)]
pub(crate) enum Child {
    /// A block in the store that is not in memory: a leaf at the bottom level, a
    /// branch above it.
    Stored(BlockKey),
    /// A stretch of the record that reads as zeros and has no block. Only at the
    /// bottom level. Its length is the entry's size.
    Hole,
    /// A leaf in memory.
    Leaf(Box<Leaf>),
    /// A branch in memory.
    Branch(Box<Branch>),
}

/// A leaf held in memory.
#[derive(Debug)]
pub(crate) struct Leaf {
    pub(crate) bytes: Vec<u8>,
    /// The block these bytes are identical to. `None` means the leaf is dirty.
    pub(crate) stored: Option<BlockKey>,
    /// When the leaf was last loaded, edited or written, for memory pressure.
    pub(crate) touched: u64,
    /// Made by an append and not yet written: it starts at or after where its record
    /// ended before, so the flush's tidying leaves the entries before it alone. Cleared
    /// once the leaf is written.
    pub(crate) appended: bool,
}

/// A branch held in memory.
#[derive(Debug)]
pub(crate) struct Branch {
    /// 0 for a bottom branch, whose children are leaves and holes.
    pub(crate) level: u8,
    pub(crate) entries: Vec<Entry>,
    /// The block this branch is identical to. `None` means the branch is dirty.
    pub(crate) stored: Option<BlockKey>,
    /// For a dirty branch: whether a flush has already decided its final, legal
    /// contents. Clean branches are always settled.
    pub(crate) settled: bool,
    /// When the branch was last loaded, edited or written, for memory pressure.
    pub(crate) touched: u64,
    /// Memory this branch and everything in memory beneath it count as.
    pub(crate) mem: usize,
    /// For a dirty branch made by a partial flush: it is a legal block waiting to be
    /// written together with the others that flush made. Only set while the partial
    /// flush runs.
    pub(crate) queued: bool,
}

impl Entry {
    pub(crate) fn stored(block: BlockKey, size: u64, key: u128) -> Self {
        Self {
            child: Child::Stored(block),
            size,
            key,
        }
    }

    pub(crate) fn hole(size: u64, key: u128) -> Self {
        Self {
            child: Child::Hole,
            size,
            key,
        }
    }

    /// A new dirty leaf holding `bytes`.
    pub(crate) fn leaf(bytes: Vec<u8>, key: u128, touched: u64) -> Self {
        Self::dirty_leaf(bytes, key, touched, false)
    }

    /// A new dirty leaf holding `bytes`, marked [`appended`](Leaf::appended) or not.
    pub(crate) fn dirty_leaf(bytes: Vec<u8>, key: u128, touched: u64, appended: bool) -> Self {
        Self {
            size: bytes.len() as u64,
            child: Child::Leaf(Box::new(Leaf {
                bytes,
                stored: None,
                touched,
                appended,
            })),
            key,
        }
    }

    /// Whether this is a dirty leaf made by an append.
    pub(crate) fn is_appended_leaf(&self) -> bool {
        matches!(&self.child, Child::Leaf(leaf) if leaf.appended && leaf.stored.is_none())
    }

    /// An entry for an in-memory branch, with its size and key taken from it.
    pub(crate) fn branch(branch: Box<Branch>) -> Self {
        Self {
            size: branch.size(),
            key: branch.last_key(),
            child: Child::Branch(branch),
        }
    }

    pub(crate) fn is_hole(&self) -> bool {
        matches!(self.child, Child::Hole)
    }

    /// Recomputes the size and key from an in-memory child after it changed.
    pub(crate) fn sync(&mut self) {
        match &self.child {
            Child::Leaf(leaf) => self.size = leaf.bytes.len() as u64,
            Child::Branch(branch) => {
                self.size = branch.size();
                self.key = branch.last_key();
            }
            Child::Stored(_) | Child::Hole => {}
        }
    }
}

impl Child {
    /// Memory the child counts as, beyond its entry.
    pub(crate) fn mem(&self) -> usize {
        match self {
            Child::Leaf(leaf) => leaf.bytes.len(),
            Child::Branch(branch) => branch.mem,
            Child::Stored(_) | Child::Hole => 0,
        }
    }

    /// Whether the child is in memory and differs from every block in the store.
    pub(crate) fn is_dirty(&self) -> bool {
        match self {
            Child::Leaf(leaf) => leaf.stored.is_none(),
            Child::Branch(branch) => branch.stored.is_none(),
            Child::Stored(_) | Child::Hole => false,
        }
    }

    /// Whether a flush can leave this child as it is. Only dirty branches that no
    /// flush has planned yet are unsettled.
    pub(crate) fn is_settled(&self) -> bool {
        match self {
            Child::Branch(branch) => branch.stored.is_some() || branch.settled,
            _ => true,
        }
    }

    /// The block the child is stored as, if it is stored and unchanged.
    pub(crate) fn block_key(&self) -> Option<BlockKey> {
        match self {
            Child::Stored(block) => Some(*block),
            Child::Leaf(leaf) => leaf.stored,
            Child::Branch(branch) => branch.stored,
            Child::Hole => None,
        }
    }

    /// The in-memory branch. Panics if the child is anything else, which means the
    /// code failed to load a node it needed.
    pub(crate) fn branch_mut(&mut self) -> &mut Branch {
        match self {
            Child::Branch(branch) => branch,
            _ => panic!("expected a branch in memory"),
        }
    }
}

impl Branch {
    /// A new dirty, unsettled branch.
    pub(crate) fn dirty(level: u8, entries: Vec<Entry>, touched: u64) -> Self {
        let mut branch = Self {
            level,
            entries,
            stored: None,
            settled: false,
            touched,
            mem: 0,
            queued: false,
        };
        branch.refresh_mem();
        branch
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.stored.is_none()
    }

    /// Marks the branch as edited.
    pub(crate) fn mark_dirty(&mut self, touched: u64) {
        self.stored = None;
        self.settled = false;
        self.touched = touched;
    }

    /// Recomputes `mem` from the entries and the children in memory.
    pub(crate) fn refresh_mem(&mut self) {
        self.mem = self.entries.len() * ENTRY_BYTES
            + self.entries.iter().map(|e| e.child.mem()).sum::<usize>();
    }

    /// Total record bytes under this branch.
    pub(crate) fn size(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }

    /// The highest record key under this branch. Panics on an empty branch.
    pub(crate) fn last_key(&self) -> u128 {
        self.entries.last().expect("a branch has entries").key
    }
}

/// Combines every two neighbouring holes of the same record.
pub(crate) fn merge_holes(entries: &mut Vec<Entry>) {
    if !entries.windows(2).any(|w| adjacent_holes(&w[0], &w[1])) {
        return;
    }
    let mut out: Vec<Entry> = Vec::with_capacity(entries.len());
    for entry in entries.drain(..) {
        if let Some(last) = out.last_mut()
            && adjacent_holes(last, &entry)
        {
            last.size += entry.size;
            continue;
        }
        out.push(entry);
    }
    *entries = out;
}

/// Whether two neighbouring entries are holes of the same record.
pub(crate) fn adjacent_holes(a: &Entry, b: &Entry) -> bool {
    a.is_hole() && b.is_hole() && a.key == b.key
}

/// Encodes a branch block. Every child must be stored, clean or a hole.
pub(crate) fn encode_branch(level: u8, entries: &[Entry]) -> Vec<u8> {
    let (out, unstored) = encode_branch_linking(level, entries);
    assert!(
        unstored.is_empty(),
        "a branch is only encoded once its children are stored"
    );
    out
}

/// Encodes a branch whose children may not be stored yet: each such child's reference
/// is left zero, and its offset in the block is returned beside the block, in entry
/// order, for the store to write the child's key into.
pub(crate) fn encode_branch_linking(level: u8, entries: &[Entry]) -> (Vec<u8>, Vec<usize>) {
    let count = u16::try_from(entries.len()).expect("a branch block holds at most 65535 entries");
    let mut out = Vec::with_capacity(HEADER_BYTES + ENTRY_BYTES * entries.len());
    let mut unstored = Vec::new();
    out.push(level);
    out.push(0);
    out.extend_from_slice(&count.to_le_bytes());
    for entry in entries {
        let (child_ref, size) = match &entry.child {
            Child::Hole => (0, entry.size | HOLE_FLAG),
            child => match child.block_key() {
                Some(block) => (block.as_u128(), entry.size),
                None => {
                    unstored.push(out.len());
                    (0, entry.size)
                }
            },
        };
        out.extend_from_slice(&child_ref.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&entry.key.to_le_bytes());
    }
    (out, unstored)
}

/// Decodes the branch block stored as `block`.
///
/// This checks the encoding only: the header, the length, and that holes are well
/// formed. The limits on entry counts and key order are checked by the verifiers.
pub(crate) fn decode_branch(block: BlockKey, bytes: &[u8]) -> Result<Branch, BTreeError> {
    let corrupt = BTreeError::Corrupt;
    if bytes.len() < HEADER_BYTES {
        return Err(corrupt("a branch block is shorter than its header"));
    }
    let level = bytes[0];
    if bytes[1] != 0 {
        return Err(corrupt("a branch block has a nonzero reserved byte"));
    }
    let count = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
    if count == 0 {
        return Err(corrupt("a branch block has no entries"));
    }
    if bytes.len() != HEADER_BYTES + ENTRY_BYTES * count {
        return Err(corrupt(
            "a branch block's length does not match its entry count",
        ));
    }
    let mut entries = Vec::with_capacity(count);
    for raw in bytes[HEADER_BYTES..].as_chunks::<ENTRY_BYTES>().0 {
        let child_ref = u128::from_le_bytes(raw[0..16].try_into().unwrap());
        let size = u64::from_le_bytes(raw[16..24].try_into().unwrap());
        let key = u128::from_le_bytes(raw[24..40].try_into().unwrap());
        if size & HOLE_FLAG != 0 {
            let length = size & !HOLE_FLAG;
            if level != 0 {
                return Err(corrupt("a hole above the bottom level"));
            }
            if child_ref != 0 {
                return Err(corrupt("a hole with a nonzero child ref"));
            }
            if length == 0 {
                return Err(corrupt("a hole of length 0"));
            }
            entries.push(Entry::hole(length, key));
        } else {
            if size == 0 {
                return Err(corrupt("an entry of size 0"));
            }
            entries.push(Entry::stored(BlockKey::from_u128(child_ref), size, key));
        }
    }
    Ok(Branch {
        level,
        mem: entries.len() * ENTRY_BYTES,
        entries,
        stored: Some(block),
        settled: true,
        touched: 0,
        queued: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u128) -> BlockKey {
        BlockKey::from_u128(n)
    }

    fn sample() -> Vec<Entry> {
        vec![
            Entry::stored(key(11), 500, 5),
            Entry::hole(1 << 40, 10),
            Entry::stored(key(u128::MAX), 4096, 10),
            Entry::hole(1, 30),
        ]
    }

    fn same(a: &[Entry], b: &[Entry]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b).all(|(x, y)| {
                x.size == y.size
                    && x.key == y.key
                    && x.is_hole() == y.is_hole()
                    && x.child.block_key() == y.child.block_key()
            })
    }

    #[test]
    fn bottom_branch_round_trips() {
        let entries = sample();
        let bytes = encode_branch(0, &entries);
        assert_eq!(bytes.len(), 4 + 40 * entries.len());
        let branch = decode_branch(key(99), &bytes).unwrap();
        assert_eq!(branch.level, 0);
        assert_eq!(branch.stored, Some(key(99)));
        assert!(same(&branch.entries, &entries));
        assert_eq!(branch.mem, 40 * entries.len());
    }

    #[test]
    fn upper_branch_round_trips() {
        let entries = vec![
            Entry::stored(key(1), 8692, 10),
            Entry::stored(key(2), 6596, 30),
        ];
        let branch = decode_branch(key(3), &encode_branch(7, &entries)).unwrap();
        assert_eq!(branch.level, 7);
        assert!(same(&branch.entries, &entries));
    }

    #[test]
    fn encoding_is_little_endian_with_the_hole_flag() {
        let bytes = encode_branch(0, &[Entry::hole(3, 0x0102)]);
        assert_eq!(&bytes[..4], &[0, 0, 1, 0]);
        assert_eq!(&bytes[4..20], &[0; 16]);
        assert_eq!(&bytes[20..28], &[3, 0, 0, 0, 0, 0, 0, 0x80]);
        assert_eq!(&bytes[28..30], &[0x02, 0x01]);
    }

    #[test]
    fn decode_rejects_bad_blocks() {
        let good = encode_branch(0, &sample());
        let check = |bytes: &[u8]| {
            assert!(matches!(
                decode_branch(key(1), bytes),
                Err(BTreeError::Corrupt(_))
            ))
        };
        check(&good[..3]);
        check(&good[..good.len() - 1]);
        check(&[0, 0, 0, 0]);
        let mut reserved = good.clone();
        reserved[1] = 1;
        check(&reserved);
        // A hole above the bottom level.
        let mut upper = good.clone();
        upper[0] = 1;
        check(&upper);
        // A hole with a child ref.
        let mut hole_ref = encode_branch(0, &[Entry::hole(3, 1)]);
        hole_ref[4] = 1;
        check(&hole_ref);
        // An empty hole and an empty child.
        check(&encode_branch(0, &[Entry::hole(0, 1)]));
        check(&encode_branch(0, &[Entry::stored(key(5), 0, 1)]));
    }

    #[test]
    fn merge_holes_combines_only_same_record_neighbours() {
        let mut entries = vec![
            Entry::hole(1, 7),
            Entry::hole(2, 7),
            Entry::hole(4, 8),
            Entry::stored(key(1), 3, 8),
            Entry::hole(5, 8),
            Entry::hole(6, 8),
        ];
        merge_holes(&mut entries);
        let sizes: Vec<u64> = entries.iter().map(|e| e.size).collect();
        assert_eq!(sizes, [3, 4, 3, 11]);
    }
}
