//! A file of links: ids of allocations with their lengths, sorted by id, each once.
//!
//! ```text
//! file:    [header: 100 bytes] [page] [page] ...
//! header:  [magic: 4 bytes] [first: u64] [through: u64] [version: u64] [line: u64]
//!          [has root: u8] [root: u128] [count: u64] [lowest: u128] [highest: u128]
//!          [reserved: 3 bytes] [checksum: u32]
//! page:    200 x ([id: u128] [length: u32]) [checksum: u32], the last with fewer
//! ```
//!
//! It holds the links of a partition's versions `first..=through`. The checksums are CRC-32C
//! over the bytes before them, the page's own alone. A file is written under a temporary
//! name, synced and renamed, so one with its name is whole. The pages are all of one size,
//! so an id is found by a binary search that reads a few of them.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::service::names;
use crate::wire::{Reader, WireError, Writer, crc32c};

/// An allocation's id and its length.
pub(super) type Link = (u128, u32);

const MAGIC: [u8; 4] = *b"DBLK";
const HEADER_LEN: usize = 100;
const LINK_LEN: usize = 20;
const PER_PAGE: usize = 200;
const PAGE_LEN: usize = PER_PAGE * LINK_LEN + 4;
/// How many pages a scan reads at once.
const READ_AHEAD: usize = 16;

/// How far a partition has been looked at, as a file holds it: the state from which the
/// next version is looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Position {
    /// Entries `1..=through` have been looked at.
    pub(super) through: u64,
    /// The root of the entry `through`.
    pub(super) root: Option<u128>,
    /// The last entry up to `through` whose root differs from the one before it.
    pub(super) version: u64,
    /// The line of the entry `through`.
    pub(super) line: u64,
}

/// A file of links. It is opened anew by each scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinkFile {
    pub(super) path: PathBuf,
    /// The first version whose links it holds.
    pub(super) first: u64,
    /// Where the partition was when the file was written.
    pub(super) at: Position,
    count: u64,
    lowest: u128,
    highest: u128,
}

fn invalid(path: &Path, why: &str) -> io::Error {
    let text = format!("{}: {why}", path.display());
    io::Error::new(io::ErrorKind::InvalidData, text)
}

impl LinkFile {
    /// Writes `links`, which come in order, at `path`. Of links with one id the first is
    /// kept.
    pub(super) fn write(
        path: PathBuf,
        first: u64,
        at: Position,
        links: impl Iterator<Item = io::Result<Link>>,
    ) -> io::Result<Self> {
        let tmp = path.with_extension("tmp");
        let mut out = BufWriter::with_capacity(1 << 16, File::create(&tmp)?);
        out.write_all(&[0; HEADER_LEN])?;
        let mut file = Self {
            path,
            first,
            at,
            count: 0,
            lowest: 0,
            highest: 0,
        };
        let mut page = Vec::with_capacity(PAGE_LEN);
        for link in links {
            let (id, len) = link?;
            if file.count > 0 && id == file.highest {
                continue;
            }
            debug_assert!(file.count == 0 || id > file.highest, "links out of order");
            if file.count == 0 {
                file.lowest = id;
            }
            file.highest = id;
            file.count += 1;
            page.extend_from_slice(&id.to_le_bytes());
            page.extend_from_slice(&len.to_le_bytes());
            if page.len() == PER_PAGE * LINK_LEN {
                write_page(&mut out, &mut page)?;
            }
        }
        if !page.is_empty() {
            write_page(&mut out, &mut page)?;
        }
        let mut inner = out.into_inner().map_err(|err| err.into_error())?;
        inner.seek(SeekFrom::Start(0))?;
        inner.write_all(&file.header())?;
        inner.sync_all()?;
        drop(inner);
        names::rename(&tmp, &file.path)?;
        names::sync_dir(names::dir_of(&file.path), true)?;
        Ok(file)
    }

    fn header(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.raw(&MAGIC);
        for v in [self.first, self.at.through, self.at.version, self.at.line] {
            w.u64(v);
        }
        w.bool(self.at.root.is_some());
        w.u128(self.at.root.unwrap_or(0));
        w.u64(self.count);
        w.u128(self.lowest);
        w.u128(self.highest);
        w.raw(&[0; 3]);
        let mut bytes = w.into_bytes();
        bytes.extend_from_slice(&crc32c(&bytes).to_le_bytes());
        debug_assert_eq!(bytes.len(), HEADER_LEN);
        bytes
    }

    /// Reads the header of the file at `path`, and checks its length.
    pub(super) fn open(path: PathBuf) -> io::Result<Self> {
        let mut file = File::open(&path)?;
        let mut bytes = [0; HEADER_LEN];
        file.read_exact(&mut bytes)?;
        let (body, checksum) = bytes.split_at(HEADER_LEN - 4);
        if checksum != crc32c(body).to_le_bytes() || body[..4] != MAGIC {
            return Err(invalid(&path, "a damaged header"));
        }
        let read = |r: &mut Reader| -> Result<Self, WireError> {
            let first = r.u64()?;
            let (through, version, line) = (r.u64()?, r.u64()?, r.u64()?);
            let has_root = r.bool()?;
            let root = r.u128()?;
            Ok(Self {
                path: path.clone(),
                first,
                at: Position {
                    through,
                    root: has_root.then_some(root),
                    version,
                    line,
                },
                count: r.u64()?,
                lowest: r.u128()?,
                highest: r.u128()?,
            })
        };
        let found = read(&mut Reader::new(&body[4..]))
            .map_err(|_| invalid(&path, "a header that does not fit"))?;
        let pages = found.count.div_ceil(PER_PAGE as u64);
        let want = HEADER_LEN as u64 + found.count * LINK_LEN as u64 + pages * 4;
        if file.metadata()?.len() != want {
            return Err(invalid(&path, "the wrong length"));
        }
        Ok(found)
    }

    /// The links with the id `from` or above, in order.
    pub(super) fn scan(&self, from: u128) -> io::Result<Scan> {
        let mut scan = Scan {
            path: self.path.clone(),
            file: None,
            page: 0,
            count: self.count,
            links: Vec::new().into_iter(),
        };
        if self.count == 0 || self.highest < from {
            scan.page = scan.pages();
            return Ok(scan);
        }
        scan.file = Some(File::open(&self.path)?);
        if self.lowest < from {
            // The first page whose last id is not below `from`.
            let (mut low, mut high) = (0, scan.pages() - 1);
            while low < high {
                let middle = low + (high - low) / 2;
                let last = scan.read_pages(middle, 1)?.pop();
                if last.is_some_and(|(id, _)| id < from) {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            scan.page = low;
            let mut links = scan.read_pages(low, 1)?;
            scan.page += 1;
            links.retain(|&(id, _)| id >= from);
            scan.links = links.into_iter();
        }
        Ok(scan)
    }
}

fn write_page(out: &mut impl Write, page: &mut Vec<u8>) -> io::Result<()> {
    let checksum = crc32c(page);
    out.write_all(page)?;
    out.write_all(&checksum.to_le_bytes())?;
    page.clear();
    Ok(())
}

/// The links of one file, read a few pages at a time.
#[derive(Debug)]
pub(super) struct Scan {
    path: PathBuf,
    file: Option<File>,
    /// The next page to read.
    page: u64,
    /// The links in the whole file.
    count: u64,
    links: std::vec::IntoIter<Link>,
}

impl Scan {
    fn pages(&self) -> u64 {
        self.count.div_ceil(PER_PAGE as u64)
    }

    /// The links of up to `n` pages from `page` on.
    fn read_pages(&mut self, page: u64, n: usize) -> io::Result<Vec<Link>> {
        let start = page * PER_PAGE as u64;
        let links = (self.count - start).min((n * PER_PAGE) as u64) as usize;
        let mut bytes = vec![0; links * LINK_LEN + links.div_ceil(PER_PAGE) * 4];
        let file = self.file.as_mut().expect("opened by the scan");
        file.seek(SeekFrom::Start(HEADER_LEN as u64 + page * PAGE_LEN as u64))?;
        file.read_exact(&mut bytes)?;
        let mut out = Vec::with_capacity(links);
        for page in bytes.chunks(PAGE_LEN) {
            let (body, checksum) = page.split_at(page.len() - 4);
            if checksum != crc32c(body).to_le_bytes() {
                return Err(invalid(&self.path, "a damaged page"));
            }
            out.extend(body.as_chunks::<LINK_LEN>().0.iter().map(|link| {
                let (id, len) = link.split_at(16);
                (
                    u128::from_le_bytes(id.try_into().expect("16 bytes")),
                    u32::from_le_bytes(len.try_into().expect("4 bytes")),
                )
            }));
        }
        Ok(out)
    }
}

impl Iterator for Scan {
    type Item = io::Result<Link>;

    fn next(&mut self) -> Option<io::Result<Link>> {
        if let Some(link) = self.links.next() {
            return Some(Ok(link));
        }
        if self.page >= self.pages() {
            return None;
        }
        match self.read_pages(self.page, READ_AHEAD) {
            Ok(links) => {
                self.page += READ_AHEAD as u64;
                self.links = links.into_iter();
                self.links.next().map(Ok)
            }
            Err(err) => {
                self.page = self.pages();
                Some(Err(err))
            }
        }
    }
}

/// Links from several places, each in order, brought together in order, each id once.
pub(super) struct Merged<'a> {
    sources: Vec<Box<dyn Iterator<Item = io::Result<Link>> + 'a>>,
    /// The next link of each source that has one.
    next: BinaryHeap<Reverse<(Link, usize)>>,
    last: Option<u128>,
    failed: Option<io::Error>,
}

impl<'a> Merged<'a> {
    /// The links with the id `from` or above in `files`, and in `memory`, which is sorted.
    pub(super) fn new(
        files: impl IntoIterator<Item = &'a LinkFile>,
        memory: &'a [Link],
        from: u128,
    ) -> io::Result<Self> {
        let mut merged = Self {
            sources: Vec::new(),
            next: BinaryHeap::new(),
            last: None,
            failed: None,
        };
        for file in files {
            merged.add(Box::new(file.scan(from)?));
        }
        let start = memory.partition_point(|&(id, _)| id < from);
        merged.add(Box::new(memory[start..].iter().map(|&link| Ok(link))));
        Ok(merged)
    }

    fn add(&mut self, source: Box<dyn Iterator<Item = io::Result<Link>> + 'a>) {
        self.sources.push(source);
        self.advance(self.sources.len() - 1);
    }

    fn advance(&mut self, source: usize) {
        match self.sources[source].next() {
            Some(Ok(link)) => self.next.push(Reverse((link, source))),
            Some(Err(err)) => self.failed = Some(err),
            None => {}
        }
    }
}

impl Iterator for Merged<'_> {
    type Item = io::Result<Link>;

    fn next(&mut self) -> Option<io::Result<Link>> {
        loop {
            if let Some(err) = self.failed.take() {
                self.next.clear();
                return Some(Err(err));
            }
            let Reverse((link, source)) = self.next.pop()?;
            self.advance(source);
            if self.last != Some(link.0) {
                self.last = Some(link.0);
                return Some(Ok(link));
            }
        }
    }
}
