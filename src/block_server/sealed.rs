//! The sealed block file: a block's final, read-only form.
//!
//! ```text
//! file:         [header] [chunk] [chunk] ... [dictionary] [chunk table] [footer]
//! header:       [magic: 4 bytes] [version: u16] [codec: u8] [reserved: u8] [block_id: u64]
//! chunk table:  one row per chunk:
//!               [first client_id: u32] [first seq: u32] [file offset: u64]
//!               [stored length: u32] [raw length: u32] [checksum: u32]
//! footer:       [chunk table offset: u64] [chunk count: u32]
//!               [dictionary offset: u64] [dictionary length: u32]
//!               [file checksum: u32] [magic: 4 bytes]
//! ```
//!
//! Allocations are sorted by id and packed into chunks of about `chunk_size` raw bytes
//! (see [`chunk`](crate::wire::chunk)); one larger than that gets a chunk to itself.
//! Each chunk is compressed on its own, and its checksum is CRC-32C over the stored
//! bytes. The file checksum is CRC-32C over everything before it. The dictionary is
//! empty until a codec needs one.
//!
//! Only one server builds the file; the others copy it, so every copy is the same byte
//! for byte and a block's sealed version is named by its length and checksum.

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::wire::chunk::{self, Codec};
use crate::wire::crc32c;

const MAGIC: [u8; 4] = *b"DBSB";
const VERSION: u16 = 1;
const HEADER_LEN: usize = 16;
const ROW_LEN: usize = 28;
const FOOTER_LEN: usize = 32;

/// One row of the chunk table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkRow {
    /// The id, within the block, of the chunk's first allocation.
    pub(crate) first: u64,
    pub(crate) offset: u64,
    pub(crate) stored: u32,
    pub(crate) raw: u32,
    pub(crate) checksum: u32,
}

/// A sealed block file: its chunk table in memory, its chunks read when needed.
#[derive(Debug)]
pub(crate) struct SealedBlock {
    path: PathBuf,
    /// The file, opened at the first read and kept open.
    file: RefCell<Option<File>>,
    codec: Codec,
    length: u64,
    checksum: u32,
    rows: Vec<ChunkRow>,
}

impl SealedBlock {
    /// Writes the sealed file of `allocations`, sorted and distinct ids with their
    /// bytes, to `tmp`, syncs it if `sync`, and renames it to `path`.
    pub(crate) fn build(
        path: &Path,
        tmp: &Path,
        block_id: u64,
        allocations: &[(u64, Vec<u8>)],
        chunk_size: usize,
        sync: bool,
    ) -> io::Result<Self> {
        debug_assert!(allocations.windows(2).all(|w| w[0].0 < w[1].0));
        let codec = Codec::None;
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.push(codec.as_u8());
        out.push(0);
        out.extend_from_slice(&block_id.to_le_bytes());

        let mut rows = Vec::new();
        for group in pack(allocations, chunk_size) {
            let list: Vec<(u64, &[u8])> = group.iter().map(|(id, b)| (*id, b.as_slice())).collect();
            let raw = chunk::encode(&list);
            let raw_len = raw.len() as u32;
            let stored = codec.compress(raw);
            rows.push(ChunkRow {
                first: group[0].0,
                offset: out.len() as u64,
                stored: stored.len() as u32,
                raw: raw_len,
                checksum: crc32c(&stored),
            });
            out.extend_from_slice(&stored);
        }
        let dictionary_offset = out.len() as u64;
        let table_offset = out.len() as u64;
        for row in &rows {
            out.extend_from_slice(&((row.first >> 32) as u32).to_le_bytes());
            out.extend_from_slice(&(row.first as u32).to_le_bytes());
            out.extend_from_slice(&row.offset.to_le_bytes());
            out.extend_from_slice(&row.stored.to_le_bytes());
            out.extend_from_slice(&row.raw.to_le_bytes());
            out.extend_from_slice(&row.checksum.to_le_bytes());
        }
        out.extend_from_slice(&table_offset.to_le_bytes());
        out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        out.extend_from_slice(&dictionary_offset.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let checksum = crc32c(&out);
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&MAGIC);

        write_file(tmp, &out, sync)?;
        std::fs::rename(tmp, path)?;
        Ok(Self {
            path: path.to_path_buf(),
            file: RefCell::new(None),
            codec,
            length: out.len() as u64,
            checksum,
            rows,
        })
    }

    /// Opens a sealed file, checking it whole against its checksum.
    pub(crate) fn open(path: &Path, block_id: u64) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let (codec, checksum, rows) = parse(&bytes, block_id).map_err(|why| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {why}", path.display()),
            )
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            file: RefCell::new(None),
            codec,
            length: bytes.len() as u64,
            checksum,
            rows,
        })
    }

    /// The same block, after its file was renamed to `path`.
    pub(crate) fn moved_to(mut self, path: PathBuf) -> Self {
        self.close();
        self.path = path;
        self
    }

    /// Closes the file until the next read, so that it can be replaced or deleted.
    pub(crate) fn close(&self) {
        *self.file.borrow_mut() = None;
    }

    pub(crate) fn length(&self) -> u64 {
        self.length
    }

    pub(crate) fn checksum(&self) -> u32 {
        self.checksum
    }

    pub(crate) fn codec(&self) -> Codec {
        self.codec
    }

    /// The chunk that would hold `local`: the last whose first id is not above it.
    pub(crate) fn find(&self, local: u64) -> Option<ChunkRow> {
        let n = self.rows.partition_point(|row| row.first <= local);
        n.checked_sub(1).map(|i| self.rows[i])
    }

    /// A chunk's stored bytes, unchecked.
    pub(crate) fn read_chunk(&self, row: ChunkRow) -> io::Result<Vec<u8>> {
        self.read_range(row.offset, row.stored as usize)
    }

    /// The allocations in a chunk, after checking its checksum.
    pub(crate) fn unpack(&self, row: ChunkRow, stored: &[u8]) -> io::Result<Vec<(u64, Vec<u8>)>> {
        let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
        if crc32c(stored) != row.checksum {
            return Err(bad("a chunk fails its checksum"));
        }
        let raw = self
            .codec
            .decompress(stored, row.raw as usize)
            .map_err(|_| bad("a chunk does not decompress"))?;
        chunk::decode(&raw).map_err(|_| bad("a chunk does not decode"))
    }

    /// The bytes of the allocation `local`, if the block holds it.
    pub(crate) fn read_allocation(&self, local: u64) -> io::Result<Option<Vec<u8>>> {
        let Some(row) = self.find(local) else {
            return Ok(None);
        };
        let stored = self.read_chunk(row)?;
        Ok(self
            .unpack(row, &stored)?
            .into_iter()
            .find(|(id, _)| *id == local)
            .map(|(_, bytes)| bytes))
    }

    /// Up to `len` bytes of the file from `offset`.
    pub(crate) fn read_range(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let len = len.min(self.length.saturating_sub(offset) as usize);
        let mut slot = self.file.borrow_mut();
        if slot.is_none() {
            *slot = Some(File::open(&self.path)?);
        }
        let file = slot.as_mut().expect("opened above");
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0; len];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }
}

/// Splits sorted allocations into chunks of about `chunk_size` raw bytes.
fn pack(allocations: &[(u64, Vec<u8>)], chunk_size: usize) -> Vec<&[(u64, Vec<u8>)]> {
    let mut groups = Vec::new();
    let mut start = 0;
    let mut size = chunk::raw_len([]);
    for (i, (_, bytes)) in allocations.iter().enumerate() {
        let add = chunk::raw_len([bytes.as_slice()]) - chunk::raw_len([]);
        if i > start && size + add > chunk_size {
            groups.push(&allocations[start..i]);
            start = i;
            size = chunk::raw_len([]);
        }
        size += add;
    }
    if start < allocations.len() {
        groups.push(&allocations[start..]);
    }
    groups
}

/// Writes `bytes` as the whole of a new file at `path`, synced if `sync`.
pub(crate) fn write_file(path: &Path, bytes: &[u8], sync: bool) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    if sync {
        file.sync_all()?;
    }
    Ok(())
}

fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn le_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// Checks a whole sealed file and returns its codec, checksum and chunk table.
fn parse(bytes: &[u8], block_id: u64) -> Result<(Codec, u32, Vec<ChunkRow>), &'static str> {
    if bytes.len() < HEADER_LEN + FOOTER_LEN {
        return Err("too short");
    }
    if bytes[..4] != MAGIC || bytes[bytes.len() - 4..] != MAGIC {
        return Err("bad magic");
    }
    if u16::from_le_bytes([bytes[4], bytes[5]]) != VERSION {
        return Err("unknown version");
    }
    let codec = Codec::from_u8(bytes[6]).ok_or("unknown codec")?;
    if le_u64(bytes, 8) != block_id {
        return Err("another block's file");
    }
    let footer = bytes.len() - FOOTER_LEN;
    let checksum = le_u32(bytes, footer + 24);
    if crc32c(&bytes[..bytes.len() - 8]) != checksum {
        return Err("fails its checksum");
    }
    let table = le_u64(bytes, footer) as usize;
    let count = le_u32(bytes, footer + 8) as usize;
    let dictionary = le_u64(bytes, footer + 12) as usize;
    let dictionary_len = le_u32(bytes, footer + 20) as usize;
    if count
        .checked_mul(ROW_LEN)
        .and_then(|n| n.checked_add(table))
        != Some(footer)
        || dictionary.checked_add(dictionary_len) != Some(table)
        || dictionary < HEADER_LEN
    {
        return Err("bad footer");
    }
    let mut rows = Vec::with_capacity(count);
    let mut next = HEADER_LEN as u64;
    for n in 0..count {
        let at = table + n * ROW_LEN;
        let row = ChunkRow {
            first: (u64::from(le_u32(bytes, at)) << 32) | u64::from(le_u32(bytes, at + 4)),
            offset: le_u64(bytes, at + 8),
            stored: le_u32(bytes, at + 16),
            raw: le_u32(bytes, at + 20),
            checksum: le_u32(bytes, at + 24),
        };
        if row.offset != next || rows.last().is_some_and(|r: &ChunkRow| r.first >= row.first) {
            return Err("bad chunk table");
        }
        next = row.offset + u64::from(row.stored);
        rows.push(row);
    }
    if next != dictionary as u64 {
        return Err("bad chunk table");
    }
    Ok((codec, checksum, rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Rng, TempDir};

    fn build(dir: &TempDir, allocations: &[(u64, Vec<u8>)], chunk_size: usize) -> SealedBlock {
        let path = dir.path().join("block.sealed");
        let tmp = dir.path().join("block.tmp");
        let block = SealedBlock::build(&path, &tmp, 7, allocations, chunk_size, false).unwrap();
        assert!(!tmp.exists());
        block
    }

    fn sample(n: usize, most: u64, seed: u64) -> Vec<(u64, Vec<u8>)> {
        let mut rng = Rng::new(seed);
        (0..n)
            .map(|i| {
                let id = ((i as u64 % 3) << 32) | (i as u64 / 3);
                (id, rng.bytes_upto(most))
            })
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_iter()
            .collect()
    }

    #[test]
    fn every_allocation_reads_back() {
        let dir = TempDir::new("sealed_read_back");
        let allocations = sample(100, 60, 1);
        let block = build(&dir, &allocations, 128);
        assert!(block.rows.len() > 10);
        for (id, bytes) in &allocations {
            assert_eq!(block.read_allocation(*id).unwrap().as_ref(), Some(bytes));
        }
        assert_eq!(block.read_allocation(1 << 40).unwrap(), None);
        assert_eq!(block.read_allocation(0x2_0000_0100).unwrap(), None);

        // Reopening finds the same table and checksum.
        let again = SealedBlock::open(&dir.path().join("block.sealed"), 7).unwrap();
        assert_eq!(again.rows, block.rows);
        assert_eq!(
            (again.length, again.checksum),
            (block.length, block.checksum)
        );
        assert_eq!(again.length, std::fs::metadata(&again.path).unwrap().len());
    }

    #[test]
    fn chunks_stay_near_their_size() {
        let dir = TempDir::new("sealed_chunks");
        let allocations = sample(200, 40, 2);
        let block = build(&dir, &allocations, 128);
        for (n, row) in block.rows.iter().enumerate() {
            let entries = block
                .unpack(*row, &block.read_chunk(*row).unwrap())
                .unwrap();
            assert!(row.raw as usize <= 128 || entries.len() == 1, "chunk {n}");
            // A chunk was closed only because the next allocation would not fit.
            if let Some(next) = block.rows.get(n + 1) {
                let next_len = block.read_allocation(next.first).unwrap().unwrap().len();
                assert!(row.raw as usize + 12 + next_len > 128, "chunk {n}");
            }
        }
    }

    #[test]
    fn chunk_boundaries() {
        let dir = TempDir::new("sealed_boundaries");
        // A large allocation between small ones gets a chunk to itself.
        let allocations = vec![(1, vec![1; 10]), (2, vec![2; 500]), (3, vec![3; 10])];
        let block = build(&dir, &allocations, 128);
        assert_eq!(block.rows.len(), 3);
        for (id, bytes) in &allocations {
            assert_eq!(block.read_allocation(*id).unwrap().as_ref(), Some(bytes));
        }

        let one = vec![(5u64 << 32, b"only".to_vec())];
        let block = build(&dir, &one, 128);
        assert_eq!(block.rows.len(), 1);
        assert_eq!(
            block.read_allocation(5 << 32).unwrap(),
            Some(b"only".to_vec())
        );

        let block = build(&dir, &[], 128);
        assert!(block.rows.is_empty());
        assert_eq!(block.read_allocation(0).unwrap(), None);
        let again = SealedBlock::open(&dir.path().join("block.sealed"), 7).unwrap();
        assert!(again.rows.is_empty());
    }

    #[test]
    fn damage_is_detected() {
        let dir = TempDir::new("sealed_damage");
        let allocations = sample(30, 40, 3);
        let block = build(&dir, &allocations, 128);
        let path = dir.path().join("block.sealed");
        let whole = std::fs::read(&path).unwrap();

        // A damaged chunk fails when read, and fails the whole-file check.
        let mut bytes = whole.clone();
        let row = block.rows[1];
        bytes[row.offset as usize + 5] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let first_in_row = row.first;
        assert!(block.read_allocation(first_in_row).is_err());
        assert!(
            block
                .read_allocation(block.rows[0].first)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            SealedBlock::open(&path, 7).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Every byte of the footer is covered.
        for at in whole.len() - FOOTER_LEN..whole.len() {
            let mut bytes = whole.clone();
            bytes[at] ^= 0x10;
            std::fs::write(&path, &bytes).unwrap();
            assert!(SealedBlock::open(&path, 7).is_err(), "byte {at}");
        }
        // A cut file, and another block's file.
        std::fs::write(&path, &whole[..whole.len() - 1]).unwrap();
        assert!(SealedBlock::open(&path, 7).is_err());
        std::fs::write(&path, &whole).unwrap();
        assert!(SealedBlock::open(&path, 8).is_err());
        assert!(SealedBlock::open(&path, 7).is_ok());
    }
}
