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
//!               [metadata checksum: u32] [file checksum: u32] [magic: 4 bytes]
//! ```
//!
//! This is version 2. Its metadata checksum is CRC-32C over the header, the
//! dictionary, the chunk table and the footer's four fields before it: everything a
//! server needs to find a chunk. Version 1, which has no metadata checksum and a
//! footer four bytes shorter, is still read.
//!
//! A server opening its directory reads only that metadata
//! ([`SealedBlock::open_metadata`]), and checks the metadata checksum and the
//! structure. The chunks, and the file checksum, are checked later by a scrub on the
//! disk worker, which reads the whole file ([`scrub`]).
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
/// The version written.
const VERSION: u16 = 2;
const HEADER_LEN: usize = 16;
const ROW_LEN: usize = 28;
/// The footer of version 1, which has no metadata checksum.
const FOOTER_LEN_V1: usize = 32;
const FOOTER_LEN: usize = 36;

/// One row of the chunk table, as the disk worker sends it too.
pub(crate) use crate::wire::disk::TableRow as ChunkRow;

/// A sealed file just written and closed, before it has its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Written {
    pub(crate) codec: Codec,
    pub(crate) length: u64,
    pub(crate) checksum: u32,
    pub(crate) rows: Vec<ChunkRow>,
}

/// Writes the sealed file of `allocations`, sorted and distinct ids with their bytes,
/// at `tmp`, syncs it if `sync`, and closes it. It is not renamed.
pub(crate) fn write(
    tmp: &Path,
    block_id: u64,
    allocations: &[(u64, Vec<u8>)],
    chunk_size: usize,
    sync: bool,
) -> io::Result<Written> {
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
    let footer = out.len();
    out.extend_from_slice(&table_offset.to_le_bytes());
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    out.extend_from_slice(&dictionary_offset.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let metadata = metadata_checksum(
        &out[..HEADER_LEN],
        &out[dictionary_offset as usize..footer],
        &out[footer..],
    );
    out.extend_from_slice(&metadata.to_le_bytes());
    let checksum = crc32c(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(&MAGIC);

    write_file(tmp, &out, sync)?;
    Ok(Written {
        codec,
        length: out.len() as u64,
        checksum,
        rows,
    })
}

/// CRC-32C over the header, the dictionary and chunk table (`middle`), and the
/// footer's four fields, which are the first 24 bytes of `footer`.
fn metadata_checksum(header: &[u8], middle: &[u8], footer: &[u8]) -> u32 {
    let crc = crate::wire::crc32c_append(0, &header[..HEADER_LEN]);
    let crc = crate::wire::crc32c_append(crc, middle);
    crate::wire::crc32c_append(crc, &footer[..FOOTER_FIELDS])
}

/// The bytes of the footer's four fields, which the metadata checksum covers.
const FOOTER_FIELDS: usize = 24;

/// Syncs the sealed file at `path` if `sync`, reads it whole, checks it and closes it.
pub(crate) fn check(path: &Path, block_id: u64, sync: bool) -> io::Result<Written> {
    if sync {
        OpenOptions::new().write(true).open(path)?.sync_all()?;
    }
    let bytes = std::fs::read(path)?;
    let (codec, checksum, rows) = parse(&bytes, block_id).map_err(|why| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {why}", path.display()),
        )
    })?;
    Ok(Written {
        codec,
        length: bytes.len() as u64,
        checksum,
        rows,
    })
}

/// Reads the sealed file at `path` whole and checks it, as a scrub does: whether it
/// holds together, matches its file checksum and is the version `length` and
/// `checksum` name. `Ok(false)` if it is damaged, an error if it cannot be read.
pub(crate) fn scrub(path: &Path, block_id: u64, length: u64, checksum: u32) -> io::Result<bool> {
    let bytes = std::fs::read(path)?;
    Ok(
        bytes.len() as u64 == length
            && parse(&bytes, block_id).is_ok_and(|(_, c, _)| c == checksum),
    )
}

/// A sealed block file: its chunk table in memory, its chunks read when needed.
#[derive(Debug)]
pub(crate) struct SealedBlock {
    path: PathBuf,
    /// The file, opened by a read and kept open until `close`. The server closes
    /// the files read least recently past its `max_open_files`.
    file: RefCell<Option<File>>,
    codec: Codec,
    length: u64,
    checksum: u32,
    rows: Vec<ChunkRow>,
}

impl SealedBlock {
    /// Writes the sealed file of `allocations`, sorted and distinct ids with their
    /// bytes, to `tmp`, syncs it if `sync`, and renames it to `path`.
    #[cfg(test)]
    pub(crate) fn build(
        path: &Path,
        tmp: &Path,
        block_id: u64,
        allocations: &[(u64, Vec<u8>)],
        chunk_size: usize,
        sync: bool,
    ) -> io::Result<Self> {
        let written = write(tmp, block_id, allocations, chunk_size, sync)?;
        std::fs::rename(tmp, path)?;
        Ok(Self::from_written(path.to_path_buf(), written))
    }

    /// The block whose file at `path` was written as `written` says, read no further.
    pub(crate) fn from_written(path: PathBuf, written: Written) -> Self {
        Self {
            path,
            file: RefCell::new(None),
            codec: written.codec,
            length: written.length,
            checksum: written.checksum,
            rows: written.rows,
        }
    }

    /// Opens a sealed file, checking it whole against its checksum.
    pub(crate) fn open(path: &Path, block_id: u64) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let (codec, checksum, rows) = parse(&bytes, block_id).map_err(|why| invalid(path, why))?;
        Ok(Self {
            path: path.to_path_buf(),
            file: RefCell::new(None),
            codec,
            length: bytes.len() as u64,
            checksum,
            rows,
        })
    }

    /// Opens a sealed file from its metadata alone: the header, the footer, the
    /// dictionary and the chunk table. A version 2 file must match its metadata
    /// checksum, and any file must hold together: the magic, the version, the block
    /// id, the table inside the file, the rows in order and the chunks inside the file.
    /// The chunks are not read, and the file checksum is taken as the footer gives it,
    /// so damage there is found only by reading the whole file. It accepts every file
    /// [`open`](Self::open) does, with the same table.
    pub(crate) fn open_metadata(path: &Path, block_id: u64) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let len = usize::try_from(file.metadata()?.len()).map_err(|_| invalid(path, "too long"))?;
        if len < HEADER_LEN + FOOTER_LEN_V1 {
            return Err(invalid(path, "too short"));
        }
        let header = read_at(&mut file, 0, HEADER_LEN)?;
        let tail = read_at(&mut file, len - FOOTER_LEN, FOOTER_LEN)?;
        let layout = layout(&header, &tail, len, block_id).map_err(|why| invalid(path, why))?;
        let middle = read_at(
            &mut file,
            layout.dictionary,
            layout.footer - layout.dictionary,
        )?;
        let footer = &tail[layout.footer - (len - FOOTER_LEN)..];
        let rows = rows_of(&layout, &header, &middle, footer).map_err(|why| invalid(path, why))?;
        Ok(Self {
            path: path.to_path_buf(),
            file: RefCell::new(None),
            codec: layout.codec,
            length: len as u64,
            checksum: layout.checksum,
            rows,
        })
    }

    /// Closes the file until the next read, so that it can be replaced or deleted.
    pub(crate) fn close(&self) {
        *self.file.borrow_mut() = None;
    }

    /// Whether the file is open.
    #[cfg(test)]
    pub(crate) fn is_open(&self) -> bool {
        self.file.borrow().is_some()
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

fn invalid(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {why}", path.display()),
    )
}

/// `len` bytes of `file` from `offset`.
fn read_at(file: &mut File, offset: usize, len: usize) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset as u64))?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn le_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// Where a sealed file's parts lie, as its header and footer say.
#[derive(Debug)]
struct Layout {
    codec: Codec,
    /// Where the footer starts, which is where the chunk table ends.
    footer: usize,
    table: usize,
    count: usize,
    dictionary: usize,
    /// The metadata checksum, which only version 2 has.
    metadata: Option<u32>,
    /// The file checksum, as the footer gives it.
    checksum: u32,
}

/// Reads the layout of a file `len` bytes long, at least `HEADER_LEN + FOOTER_LEN_V1`
/// (an empty version 1 file),
/// from its header and its last `FOOTER_LEN` bytes (`tail`), and checks that it holds
/// together.
fn layout(header: &[u8], tail: &[u8], len: usize, block_id: u64) -> Result<Layout, &'static str> {
    debug_assert!(len >= HEADER_LEN + FOOTER_LEN_V1 && tail.len() == FOOTER_LEN);
    if header[..4] != MAGIC || tail[FOOTER_LEN - 4..] != MAGIC {
        return Err("bad magic");
    }
    let footer_len = match u16::from_le_bytes([header[4], header[5]]) {
        1 => FOOTER_LEN_V1,
        VERSION => FOOTER_LEN,
        _ => return Err("unknown version"),
    };
    if len < HEADER_LEN + footer_len {
        return Err("too short");
    }
    let codec = Codec::from_u8(header[6]).ok_or("unknown codec")?;
    if le_u64(header, 8) != block_id {
        return Err("another block's file");
    }
    let footer = len - footer_len;
    // The footer's start within the tail.
    let at = FOOTER_LEN - footer_len;
    let table = le_u64(tail, at) as usize;
    let count = le_u32(tail, at + 8) as usize;
    let dictionary = le_u64(tail, at + 12) as usize;
    let dictionary_len = le_u32(tail, at + 20) as usize;
    if count
        .checked_mul(ROW_LEN)
        .and_then(|n| n.checked_add(table))
        != Some(footer)
        || dictionary.checked_add(dictionary_len) != Some(table)
        || dictionary < HEADER_LEN
    {
        return Err("bad footer");
    }
    Ok(Layout {
        codec,
        footer,
        table,
        count,
        dictionary,
        metadata: (footer_len == FOOTER_LEN).then(|| le_u32(tail, at + FOOTER_FIELDS)),
        checksum: le_u32(tail, FOOTER_LEN - 8),
    })
}

/// Checks the metadata checksum, if the file has one, and reads the chunk table.
/// `middle` is the file from the dictionary to the footer, and `footer` the footer.
fn rows_of(
    layout: &Layout,
    header: &[u8],
    middle: &[u8],
    footer: &[u8],
) -> Result<Vec<ChunkRow>, &'static str> {
    if layout
        .metadata
        .is_some_and(|m| metadata_checksum(header, middle, footer) != m)
    {
        return Err("fails its metadata checksum");
    }
    let table = &middle[layout.table - layout.dictionary..];
    let mut rows = Vec::with_capacity(layout.count);
    let mut next = HEADER_LEN as u64;
    for n in 0..layout.count {
        let at = n * ROW_LEN;
        let row = ChunkRow {
            first: (u64::from(le_u32(table, at)) << 32) | u64::from(le_u32(table, at + 4)),
            offset: le_u64(table, at + 8),
            stored: le_u32(table, at + 16),
            raw: le_u32(table, at + 20),
            checksum: le_u32(table, at + 24),
        };
        if row.offset != next || rows.last().is_some_and(|r: &ChunkRow| r.first >= row.first) {
            return Err("bad chunk table");
        }
        next = row.offset + u64::from(row.stored);
        rows.push(row);
    }
    if next != layout.dictionary as u64 {
        return Err("bad chunk table");
    }
    Ok(rows)
}

/// Checks a whole sealed file and returns its codec, checksum and chunk table.
fn parse(bytes: &[u8], block_id: u64) -> Result<(Codec, u32, Vec<ChunkRow>), &'static str> {
    let len = bytes.len();
    if len < HEADER_LEN + FOOTER_LEN_V1 {
        return Err("too short");
    }
    let layout = layout(
        &bytes[..HEADER_LEN],
        &bytes[len - FOOTER_LEN..],
        len,
        block_id,
    )?;
    if crc32c(&bytes[..len - 8]) != layout.checksum {
        return Err("fails its checksum");
    }
    let rows = rows_of(
        &layout,
        &bytes[..HEADER_LEN],
        &bytes[layout.dictionary..layout.footer],
        &bytes[layout.footer..],
    )?;
    Ok((layout.codec, layout.checksum, rows))
}

/// The same file as `v2` in version 1, which has no metadata checksum, as files
/// written before version 2 are.
#[cfg(test)]
pub(crate) fn as_version_one(v2: &[u8]) -> Vec<u8> {
    let footer = v2.len() - FOOTER_LEN;
    let mut v1 = v2[..footer + FOOTER_FIELDS].to_vec();
    v1[4..6].copy_from_slice(&1u16.to_le_bytes());
    let checksum = crc32c(&v1);
    v1.extend_from_slice(&checksum.to_le_bytes());
    v1.extend_from_slice(&MAGIC);
    v1
}

/// The byte ranges of a whole sealed file's chunks, and of its file checksum.
#[cfg(test)]
pub(crate) fn chunks_and_checksum(
    bytes: &[u8],
) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    let len = bytes.len();
    let block_id = le_u64(bytes, 8);
    let layout = layout(
        &bytes[..HEADER_LEN],
        &bytes[len - FOOTER_LEN..],
        len,
        block_id,
    )
    .expect("a whole sealed file");
    (HEADER_LEN..layout.dictionary, len - 8..len - 4)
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

    /// A version 2 file whose chunk table is damaged, with its file checksum made to
    /// match again, still fails on its metadata checksum.
    #[test]
    fn the_metadata_checksum_covers_the_chunk_table() {
        let dir = TempDir::new("sealed_metadata");
        let allocations = sample(30, 40, 2);
        let block = build(&dir, &allocations, 128);
        let path = dir.path().join("block.sealed");
        let mut bytes = std::fs::read(&path).unwrap();
        assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), 2);
        // A chunk's stored length, in the table.
        let footer = bytes.len() - FOOTER_LEN;
        let table = le_u64(&bytes, footer) as usize;
        bytes[table + 16] ^= 1;
        let n = bytes.len();
        let checksum = crc32c(&bytes[..n - 8]);
        bytes[n - 8..n - 4].copy_from_slice(&checksum.to_le_bytes());
        assert_eq!(parse(&bytes, 7), Err("fails its metadata checksum"));
        drop(block);
    }

    /// A version 1 file, which has no metadata checksum, is still read.
    #[test]
    fn a_version_one_file_is_still_read() {
        let dir = TempDir::new("sealed_v1");
        let allocations = sample(30, 40, 3);
        build(&dir, &allocations, 128);
        let path = dir.path().join("block.sealed");
        let v1 = as_version_one(&std::fs::read(&path).unwrap());
        let checksum = le_u32(&v1, v1.len() - 8);
        std::fs::write(&path, &v1).unwrap();
        let block = SealedBlock::open(&path, 7).unwrap();
        assert_eq!(
            (block.length(), block.checksum()),
            (v1.len() as u64, checksum)
        );
        for (id, bytes) in &allocations {
            assert_eq!(block.read_allocation(*id).unwrap().as_ref(), Some(bytes));
        }
    }

    /// Opening from the metadata alone finds what reading the whole file finds, in
    /// both versions.
    #[test]
    fn the_metadata_alone_opens_what_the_whole_file_opens() {
        let dir = TempDir::new("sealed_metadata_open");
        let path = dir.path().join("block.sealed");
        for (n, allocations) in [sample(60, 50, 4), sample(1, 10, 5), Vec::new()]
            .into_iter()
            .enumerate()
        {
            build(&dir, &allocations, 128);
            let v2 = std::fs::read(&path).unwrap();
            for bytes in [v2.clone(), as_version_one(&v2)] {
                std::fs::write(&path, &bytes).unwrap();
                // An empty block's version 1 file is 48 bytes, shorter than any
                // version 2 file, and both open it.
                let whole = SealedBlock::open(&path, 7).unwrap();
                let metadata = SealedBlock::open_metadata(&path, 7).unwrap();
                assert_eq!(metadata.rows, whole.rows, "set {n}");
                assert_eq!(
                    (metadata.length, metadata.checksum, metadata.codec),
                    (whole.length, whole.checksum, whole.codec),
                    "set {n}"
                );
                for (id, bytes) in &allocations {
                    assert_eq!(metadata.read_allocation(*id).unwrap().as_ref(), Some(bytes));
                }
                assert!(scrub(&path, 7, whole.length, whole.checksum).unwrap());
                assert!(!scrub(&path, 7, whole.length, whole.checksum ^ 1).unwrap());
                assert!(!scrub(&path, 8, whole.length, whole.checksum).unwrap());
            }
        }
    }

    /// In version 2, damage to any byte outside the chunks is found from the metadata
    /// alone, except in the file checksum, which only reading the whole file can
    /// check. Damage inside a chunk is left to the scrub.
    #[test]
    fn the_metadata_alone_finds_damage_outside_the_chunks() {
        let dir = TempDir::new("sealed_metadata_damage");
        let allocations = sample(40, 40, 6);
        let block = build(&dir, &allocations, 128);
        let path = dir.path().join("block.sealed");
        let whole = std::fs::read(&path).unwrap();
        let (length, checksum) = (block.length, block.checksum);
        let chunks = HEADER_LEN
            ..block
                .rows
                .last()
                .map_or(HEADER_LEN, |r| (r.offset + u64::from(r.stored)) as usize);
        let file_checksum = whole.len() - 8..whole.len() - 4;
        for at in 0..whole.len() {
            let mut bytes = whole.clone();
            bytes[at] ^= 0x10;
            std::fs::write(&path, &bytes).unwrap();
            let opened = SealedBlock::open_metadata(&path, 7);
            if chunks.contains(&at) || file_checksum.contains(&at) {
                let opened = opened.unwrap_or_else(|e| panic!("byte {at}: {e}"));
                assert_eq!(opened.rows, block.rows, "byte {at}");
            } else {
                assert!(opened.is_err(), "byte {at}");
            }
            assert!(!scrub(&path, 7, length, checksum).unwrap(), "byte {at}");
        }

        // Version 1 has no metadata checksum: a damaged row's chunk checksum passes
        // the structural check, and only the scrub finds it.
        let mut v1 = as_version_one(&whole);
        let table = le_u64(&v1, v1.len() - FOOTER_LEN_V1) as usize;
        v1[table + 24] ^= 1;
        std::fs::write(&path, &v1).unwrap();
        let opened = SealedBlock::open_metadata(&path, 7).unwrap();
        assert!(!scrub(&path, 7, opened.length, opened.checksum).unwrap());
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
