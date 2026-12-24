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
//! The metadata checksum is CRC-32C over the header, the dictionary, the chunk table
//! and the footer's four fields before it: everything a server needs to find a chunk.
//! The version is 2, and a file of any other version is refused.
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
use crate::wire::runs::ids_of;
use crate::wire::{Run, crc32c};

const MAGIC: [u8; 4] = *b"DBSB";
/// The version written, and the only one read.
const VERSION: u16 = 2;
const HEADER_LEN: usize = 16;
const ROW_LEN: usize = 28;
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

/// What [`rewrite`] did.
#[derive(Debug)]
pub(crate) enum Rewrite {
    Written(Written),
    /// The file does not hold these ids, which were to be kept. Nothing was written.
    Missing(Vec<u64>),
    /// The file is damaged, or is another version. Nothing was written.
    Damaged,
}

/// Writes a new sealed file at `tmp`, as [`write`] does, that holds only the allocations in
/// `keep`. They come from the sealed file at `path`, which must be the version `length` and
/// `checksum` name. Every kept allocation is found before anything is written.
pub(crate) fn rewrite(
    path: &Path,
    tmp: &Path,
    block_id: u64,
    (length, checksum): (u64, u32),
    keep: &[Run],
    chunk_size: usize,
    sync: bool,
) -> io::Result<Rewrite> {
    let bytes = std::fs::read(path)?;
    let (codec, rows) = match parse(&bytes, block_id) {
        Ok((codec, c, rows)) if (bytes.len() as u64, c) == (length, checksum) => (codec, rows),
        _ => return Ok(Rewrite::Damaged),
    };
    let mut wanted = ids_of(keep).peekable();
    let mut missing = Vec::new();
    let mut kept = Vec::new();
    for row in rows {
        let start = row.offset as usize;
        let stored = &bytes[start..start + row.stored as usize];
        for (id, data) in unpack(codec, row.raw, row.checksum, stored)? {
            // Both lists are in order of id.
            while let Some(absent) = wanted.next_if(|&w| w < id) {
                missing.push(absent);
            }
            if wanted.next_if_eq(&id).is_some() {
                kept.push((id, data));
            }
        }
    }
    missing.extend(wanted);
    if !missing.is_empty() {
        return Ok(Rewrite::Missing(missing));
    }
    write(tmp, block_id, &kept, chunk_size, sync).map(Rewrite::Written)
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
    /// dictionary and the chunk table. The file must match its metadata checksum and
    /// hold together: the magic, the version, the block id, the table inside the
    /// file, the rows in order and the chunks inside the file.
    /// The chunks are not read, and the file checksum is taken as the footer gives it,
    /// so damage there is found only by reading the whole file. It accepts every file
    /// [`open`](Self::open) does, with the same table.
    pub(crate) fn open_metadata(path: &Path, block_id: u64) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let len = usize::try_from(file.metadata()?.len()).map_err(|_| invalid(path, "too long"))?;
        if len < HEADER_LEN + FOOTER_LEN {
            return Err(invalid(path, "too short"));
        }
        let header = read_at(&mut file, 0, HEADER_LEN)?;
        let footer = read_at(&mut file, len - FOOTER_LEN, FOOTER_LEN)?;
        let layout = layout(&header, &footer, len, block_id).map_err(|why| invalid(path, why))?;
        let middle = read_at(
            &mut file,
            layout.dictionary,
            layout.footer - layout.dictionary,
        )?;
        let rows = rows_of(&layout, &header, &middle, &footer).map_err(|why| invalid(path, why))?;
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

    /// The bytes its allocations take in its chunks, before compression.
    pub(crate) fn stored_bytes(&self) -> u64 {
        let chunks = self.rows.iter().map(|row| u64::from(row.raw));
        chunks.map(|raw| raw.saturating_sub(chunk::PER_CHUNK)).sum()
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
        unpack(self.codec, row.raw, row.checksum, stored)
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

/// The allocations in a chunk stored as `stored`, which is `raw` bytes once
/// decompressed with `codec`, after checking it against `checksum`.
pub(crate) fn unpack(
    codec: Codec,
    raw: u32,
    checksum: u32,
    stored: &[u8],
) -> io::Result<Vec<(u64, Vec<u8>)>> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    if crc32c(stored) != checksum {
        return Err(bad("a chunk fails its checksum"));
    }
    let raw = codec
        .decompress(stored, raw as usize)
        .map_err(|_| bad("a chunk does not decompress"))?;
    chunk::decode(&raw).map_err(|_| bad("a chunk does not decode"))
}

/// `len` bytes of the file at `path` from `offset`, opening the file for this read
/// alone and closing it before returning. Fails if the file holds fewer.
pub(crate) fn read_once(path: &Path, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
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
    /// The metadata checksum, as the footer gives it.
    metadata: u32,
    /// The file checksum, as the footer gives it.
    checksum: u32,
}

/// Reads the layout of a file `len` bytes long, at least `HEADER_LEN + FOOTER_LEN`
/// (an empty block's file), from its header and its footer, and checks that it holds
/// together.
fn layout(header: &[u8], footer: &[u8], len: usize, block_id: u64) -> Result<Layout, &'static str> {
    debug_assert!(len >= HEADER_LEN + FOOTER_LEN && footer.len() == FOOTER_LEN);
    if header[..4] != MAGIC || footer[FOOTER_LEN - 4..] != MAGIC {
        return Err("bad magic");
    }
    if u16::from_le_bytes([header[4], header[5]]) != VERSION {
        return Err("unknown version");
    }
    let codec = Codec::from_u8(header[6]).ok_or("unknown codec")?;
    if le_u64(header, 8) != block_id {
        return Err("another block's file");
    }
    let metadata = le_u32(footer, FOOTER_FIELDS);
    let checksum = le_u32(footer, FOOTER_LEN - 8);
    let table = le_u64(footer, 0) as usize;
    let count = le_u32(footer, 8) as usize;
    let dictionary = le_u64(footer, 12) as usize;
    let dictionary_len = le_u32(footer, 20) as usize;
    // Where the footer starts in the file.
    let footer = len - FOOTER_LEN;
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
        metadata,
        checksum,
    })
}

/// Checks the metadata checksum and reads the chunk table.
/// `middle` is the file from the dictionary to the footer, and `footer` the footer.
fn rows_of(
    layout: &Layout,
    header: &[u8],
    middle: &[u8],
    footer: &[u8],
) -> Result<Vec<ChunkRow>, &'static str> {
    if metadata_checksum(header, middle, footer) != layout.metadata {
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
    if len < HEADER_LEN + FOOTER_LEN {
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
mod tests;
