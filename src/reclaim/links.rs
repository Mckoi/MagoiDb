//! A file of links: ids of allocations with their lengths, sorted by id, each once.
//!
//! ```text
//! file:    [header: 116 bytes] [page] [page] ...
//! header:  [magic: 4 bytes] [first: u64] [through: u64] [version: u64] [line: u64]
//!          [time: u64] [changes: u64]
//!          [has root: u8] [root: u128] [count: u64] [lowest: u128] [highest: u128]
//!          [reserved: 3 bytes] [checksum: u32]
//! page:    200 x ([id: u128] [length: u32]) [checksum: u32], the last with fewer
//! ```
//!
//! It holds the links of a partition's versions `first..=through`, or every allocation that
//! one version uses (see [`marker`](super::marker)). The checksums are CRC-32C
//! over the bytes before them, the page's own alone. A file is written under a temporary
//! name, synced and renamed, so one with its name is whole. The pages are all of one size,
//! so an id is found by a binary search that reads a few of them.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::service::names;
use crate::wire::{LogEntry, Reader, Time, WireError, Writer, crc32c};

/// An allocation's id and its length.
pub(super) type Link = (u128, u32);

const MAGIC: [u8; 4] = *b"DBL2";
const HEADER_LEN: usize = 116;
const LINK_LEN: usize = 20;
const PER_PAGE: usize = 200;
const PAGE_LEN: usize = PER_PAGE * LINK_LEN + 4;
/// How many pages a scan reads at once, if few files are read together.
const READ_AHEAD: usize = 16;
/// How many pages all scans of one [`Merged`] read ahead together at the most, or one for each
/// if there are more files than that. It is 16 MiB.
const READ_AHEAD_TOGETHER: usize = 4096;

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
    /// When the entry `version` was added.
    pub(super) time: Time,
    /// How many entries changed the root, counted from where the partition was first looked
    /// at. Two of these numbers tell how many versions lie between two positions.
    pub(super) changes: u64,
}

impl Position {
    /// The position once `entry`, the next one, has been looked at.
    pub(super) fn after(self, entry: &LogEntry) -> Self {
        let next = Self {
            through: entry.index,
            line: entry.line,
            ..self
        };
        if entry.root == self.root {
            return next;
        }
        Self {
            root: entry.root,
            version: entry.index,
            time: entry.time,
            changes: self.changes + 1,
            ..next
        }
    }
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
    pub(super) lowest: u128,
    pub(super) highest: u128,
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
        let at = self.at;
        for v in [
            self.first, at.through, at.version, at.line, at.time.0, at.changes,
        ] {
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
            let (time, changes) = (Time(r.u64()?), r.u64()?);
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
                    time,
                    changes,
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

    /// Whether it holds a link with the id `from` or above.
    fn reaches(&self, from: u128) -> bool {
        self.count > 0 && self.highest >= from
    }

    /// The links with the id `from` or above, in order, read `ahead` pages at a time.
    pub(super) fn scan(&self, from: u128, ahead: usize) -> io::Result<Scan> {
        let mut scan = Scan {
            path: self.path.clone(),
            ahead,
            page: 0,
            count: self.count,
            links: Vec::new().into_iter(),
        };
        if !self.reaches(from) {
            scan.page = scan.pages();
            return Ok(scan);
        }
        if self.lowest < from {
            let mut file = File::open(&self.path)?;
            // The first page whose last id is not below `from`.
            let (mut low, mut high) = (0, scan.pages() - 1);
            while low < high {
                let middle = low + (high - low) / 2;
                let last = scan.read_pages(&mut file, middle, 1)?.pop();
                if last.is_some_and(|(id, _)| id < from) {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            scan.page = low;
            let mut links = scan.read_pages(&mut file, low, 1)?;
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

/// The links of one file, read a few pages at a time. The file is open only during a read, so
/// that any number of scans can be under way.
#[derive(Debug)]
pub(super) struct Scan {
    path: PathBuf,
    /// How many pages it reads at once.
    ahead: usize,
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
    fn read_pages(&self, file: &mut File, page: u64, n: usize) -> io::Result<Vec<Link>> {
        let start = page * PER_PAGE as u64;
        let links = (self.count - start).min((n * PER_PAGE) as u64) as usize;
        let mut bytes = vec![0; links * LINK_LEN + links.div_ceil(PER_PAGE) * 4];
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
        let read = |mut file| self.read_pages(&mut file, self.page, self.ahead);
        match File::open(&self.path).and_then(read) {
            Ok(links) => {
                self.page += self.ahead as u64;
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

/// Where links come from.
enum Source<'a> {
    /// A file not read yet.
    Closed(&'a LinkFile),
    Open(Scan),
    Memory(std::slice::Iter<'a, Link>),
    Ended,
}

/// Links from several places, each in order, brought together in order, each id once.
///
/// A partition can have a file for each day of years. New blocks have higher ids than old
/// ones, so most of the files hold ranges of ids that overlap little. The reading of a file
/// starts when its range is reached and ends with it, so that few are read at a time. The files
/// of snapshots can overlap much more, so with many files each scan reads less ahead.
pub(super) struct Merged<'a> {
    sources: Vec<Source<'a>>,
    /// The first id to give.
    from: u128,
    /// How many pages each scan reads at once.
    ahead: usize,
    /// The next link of each source that has one: its id, its length and the source. A closed
    /// file is there with its lowest id, and comes before a link with the same id.
    next: BinaryHeap<Reverse<(u128, Option<u32>, usize)>>,
    last: Option<u128>,
    failed: Option<io::Error>,
    #[cfg(test)]
    pub(super) most_open: usize,
}

impl<'a> Merged<'a> {
    /// The links with the id `from` or above in `files`, and in `memory`, which is sorted.
    pub(super) fn new(
        files: impl IntoIterator<Item = &'a LinkFile>,
        memory: &'a [Link],
        from: u128,
    ) -> Self {
        let start = memory.partition_point(|&(id, _)| id < from);
        let mut merged = Self {
            sources: vec![Source::Memory(memory[start..].iter())],
            from,
            ahead: READ_AHEAD,
            next: BinaryHeap::new(),
            last: None,
            failed: None,
            #[cfg(test)]
            most_open: 0,
        };
        merged.advance(0);
        for file in files.into_iter().filter(|f| f.reaches(from)) {
            let reached = Reverse((file.lowest.max(from), None, merged.sources.len()));
            merged.next.push(reached);
            merged.sources.push(Source::Closed(file));
        }
        merged.ahead = (READ_AHEAD_TOGETHER / merged.sources.len()).clamp(1, READ_AHEAD);
        merged
    }

    /// Takes the next link of a source.
    fn advance(&mut self, source: usize) {
        if let Source::Closed(file) = &self.sources[source] {
            match file.scan(self.from, self.ahead) {
                Ok(scan) => self.sources[source] = Source::Open(scan),
                Err(err) => {
                    self.failed = Some(err);
                    return;
                }
            }
            #[cfg(test)]
            {
                let open = self.sources.iter().filter(|s| matches!(s, Source::Open(_)));
                self.most_open = self.most_open.max(open.count());
            }
        }
        let next = match &mut self.sources[source] {
            Source::Open(scan) => scan.next(),
            Source::Memory(links) => links.next().map(|&link| Ok(link)),
            Source::Closed(_) | Source::Ended => None,
        };
        match next {
            Some(Ok((id, len))) => self.next.push(Reverse((id, Some(len), source))),
            Some(Err(err)) => self.failed = Some(err),
            None => self.sources[source] = Source::Ended,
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
            let Reverse((id, len, source)) = self.next.pop()?;
            self.advance(source);
            if let Some(len) = len
                && self.last != Some(id)
            {
                self.last = Some(id);
                return Some(Ok((id, len)));
            }
        }
    }
}
