//! A marker: it looks at the versions of partitions, notes which blocks each version added,
//! and answers questions about them. It does one thing at a time, for the collector.
//!
//! # Its files
//!
//! Each partition has a directory of its own, which holds the links of its versions.
//!
//! ```text
//! <number>.piece          links of the period under way, in the order written
//! <first>-<through>.links the links of a whole period
//! ```
//!
//! A *period* is the versions up to an entry that moves the line. New links are gathered in
//! memory. They are written to a piece when they take too much of it, and when the marker
//! stops. At the end of a period its pieces and what is in memory become one file.
//!
//! Every file says how far the partition had been looked at when it was written. After a
//! crash the marker goes on from the furthest one, and looks at the versions after it again.
//! A link that is noted twice does no harm.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::links::{Link, LinkFile, Merged, Position};
use crate::block_store::{BlockKey, ClientConfig, ClusterBlockStore};
use crate::btree::{BTree, BTreeConfig, BTreeError, Snapshot};
use crate::partition::{PartitionClient, PartitionClientConfig, PartitionError};
use crate::service::names;
use crate::transport::Endpoint;
use crate::wire::sweep::{Checked, Marked, USED_PER_PIECE};
use crate::wire::{Message, NodeId, Sweep, chunk, decode_frame, encode_frame};

/// How long a marker works on one partition before it answers, though more versions wait. It
/// bounds how long the other partitions wait. One large version may take longer.
const WORK: Duration = Duration::from_secs(2);

/// What a marker needs besides its endpoints.
pub(crate) struct MarkerSetup {
    pub(crate) lookup: NodeId,
    /// The sweeper's directory.
    pub(crate) dir: PathBuf,
    /// The bytes of links it holds in memory.
    pub(crate) memory: usize,
    pub(crate) blocks: ClientConfig,
    pub(crate) partitions: PartitionClientConfig,
}

/// Why a marker could not do what it was asked.
#[derive(Debug)]
enum Failure {
    Tree(BTreeError),
    Partition(PartitionError),
    File(io::Error),
}

impl From<BTreeError> for Failure {
    fn from(err: BTreeError) -> Self {
        Failure::Tree(err)
    }
}

impl From<PartitionError> for Failure {
    fn from(err: PartitionError) -> Self {
        Failure::Partition(err)
    }
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        Failure::File(err)
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Tree(err) => write!(f, "a version cannot be read: {err}"),
            Failure::Partition(err) => write!(f, "{err}"),
            Failure::File(err) => write!(f, "the sweeper's files: {err}"),
        }
    }
}

/// What a marker knows of one partition.
#[derive(Debug)]
struct Partition {
    dir: PathBuf,
    /// The files of whole periods, in order.
    periods: Vec<LinkFile>,
    /// The pieces of the period under way, in order.
    pieces: Vec<LinkFile>,
    next_piece: u64,
    /// The first version of the period under way.
    first: u64,
    /// Links in no file yet, in any order.
    memory: Vec<Link>,
    at: Position,
}

impl Partition {
    /// The state that the files in `dir` hold. A missing directory is a partition not
    /// looked at yet.
    fn open(dir: PathBuf) -> io::Result<Self> {
        let mut p = Self {
            dir,
            periods: Vec::new(),
            pieces: Vec::new(),
            next_piece: 1,
            first: 1,
            memory: Vec::new(),
            at: Position::default(),
        };
        let listed = match std::fs::read_dir(&p.dir) {
            Ok(listed) => listed,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(p),
            Err(err) => return Err(err),
        };
        for entry in listed {
            let path = entry?.path();
            match path.extension().and_then(|e| e.to_str()) {
                Some("links") => p.periods.push(LinkFile::open(path)?),
                Some("piece") => p.pieces.push(LinkFile::open(path)?),
                // Left by a crash as it was written, or by a check.
                Some("tmp" | "check") => std::fs::remove_file(path)?,
                _ => {}
            }
        }
        p.periods.sort_by_key(|f| f.first);
        p.pieces.sort_by(|a, b| a.path.cmp(&b.path));
        let mut next = 1;
        for period in &p.periods {
            if period.first != next {
                let why = format!("{}: a period is missing before it", period.path.display());
                return Err(io::Error::new(io::ErrorKind::InvalidData, why));
            }
            next = period.at.through + 1;
        }
        if let Some(last) = p.periods.last() {
            p.at = last.at;
            p.first = last.at.through + 1;
        }
        // Pieces of a period that has its whole file, left by a crash after it was made.
        let first = p.first;
        let (old, pieces): (Vec<_>, Vec<_>) = p.pieces.into_iter().partition(|f| f.first < first);
        p.pieces = pieces;
        for piece in old {
            std::fs::remove_file(piece.path)?;
        }
        if let Some(last) = p.pieces.last() {
            p.at = last.at;
            let number = last.path.file_stem().and_then(|s| s.to_str());
            p.next_piece = number.and_then(|n| n.parse().ok()).unwrap_or(0) + 1;
        }
        Ok(p)
    }

    fn make_dir(&self) -> io::Result<()> {
        names::create_dirs_synced(&self.dir)
    }

    /// Writes the links in memory to a piece. `at` is where the partition is.
    fn write_piece(&mut self, at: Position) -> io::Result<()> {
        if self.memory.is_empty() {
            return Ok(());
        }
        self.make_dir()?;
        self.memory.sort_unstable();
        let path = self.dir.join(format!("{:012}.piece", self.next_piece));
        let links = self.memory.iter().map(|&link| Ok(link));
        let piece = LinkFile::write(path, self.first, at, links)?;
        self.next_piece += 1;
        self.pieces.push(piece);
        self.memory = Vec::new();
        Ok(())
    }

    /// Ends the period at the entry looked at last: its links go to one file. A period with
    /// no links goes on instead, so that a partition at rest gets no files.
    fn end_period(&mut self) -> io::Result<()> {
        if self.memory.is_empty() && self.pieces.is_empty() {
            return Ok(());
        }
        self.make_dir()?;
        self.memory.sort_unstable();
        let name = format!("{:016x}-{:016x}.links", self.first, self.at.through);
        let links = Merged::new(&self.pieces, &self.memory, 0)?;
        let file = LinkFile::write(self.dir.join(name), self.first, self.at, links)?;
        self.periods.push(file);
        self.first = self.at.through + 1;
        self.memory = Vec::new();
        for piece in std::mem::take(&mut self.pieces) {
            std::fs::remove_file(piece.path)?;
        }
        Ok(())
    }

    /// Every link with the id `from` or above, in order, each once.
    fn links(&mut self, from: u128) -> io::Result<Merged<'_>> {
        self.memory.sort_unstable();
        Merged::new(self.periods.iter().chain(&self.pieces), &self.memory, from)
    }
}

fn root_of(at: Position) -> Snapshot {
    Snapshot::at(at.root.map(BlockKey::from_u128))
}

fn length(len: u64) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

struct Marker<E: Endpoint> {
    partitions: PartitionClient<E>,
    /// Reads the versions of every partition. A walk uses none of the tree's settings.
    tree: BTree<ClusterBlockStore<E>>,
    dir: PathBuf,
    /// The most links it holds in memory.
    most: usize,
    known: HashMap<u64, Partition>,
}

/// The marker's loop: answers each request that arrives on `jobs`, until `jobs` is closed.
/// It reads through the two other endpoints.
pub(crate) fn run<E: Endpoint>(jobs: E, blocks: E, partitions: E, setup: MarkerSetup) {
    let store = ClusterBlockStore::new(blocks, setup.lookup, setup.blocks);
    let Ok(tree) = BTree::open(store, None, BTreeConfig::default()) else {
        return;
    };
    let mut marker = Marker {
        partitions: PartitionClient::new(partitions, setup.lookup, setup.partitions),
        tree,
        dir: setup.dir,
        most: (setup.memory / size_of::<Link>()).max(1),
        known: HashMap::new(),
    };
    // The last answer, given again to a request that is sent again.
    let mut last: Option<((NodeId, u64), Vec<u8>)> = None;
    while !jobs.is_closed() {
        let Some((sender, frame)) = jobs.recv(Duration::from_secs(3600)) else {
            continue;
        };
        let Ok(frame) = decode_frame(&frame) else {
            continue;
        };
        let Message::Sweep(request) = frame.message else {
            continue;
        };
        let asked = (sender, frame.request_id);
        // The collector numbers its requests upwards. An older one was given up, or answered.
        if matches!(&last, Some(((from, id), _)) if *from == sender && *id > frame.request_id) {
            continue;
        }
        if last.as_ref().is_none_or(|(answered, _)| *answered != asked) {
            let Some(answer) = marker.answer(&jobs, *request) else {
                continue;
            };
            let answer = Message::Sweep(Box::new(answer));
            last = Some((asked, encode_frame(frame.request_id, jobs.id(), &answer)));
        }
        if let Some((_, answer)) = &last {
            jobs.send(sender, answer.clone());
        }
    }
    for p in marker.known.values_mut() {
        // Links that cannot be written are found again after the next start.
        let _ = p.write_piece(p.at);
    }
}

impl<E: Endpoint> Marker<E> {
    fn answer(&mut self, clock: &E, request: Sweep) -> Option<Sweep> {
        let (id, answer) = match request {
            Sweep::Mark { partition_id, name } => {
                (partition_id, self.mark(clock, partition_id, &name))
            }
            Sweep::GetUsed { partition_id, from } => (partition_id, self.used(partition_id, from)),
            Sweep::Check { partition_id } => (partition_id, self.check(partition_id)),
            _ => return None,
        };
        Some(answer.unwrap_or_else(|failure| {
            if let Failure::File(err) = &failure
                && is_damage(err)
            {
                self.forget(id);
            }
            Sweep::Failed(failure.to_string())
        }))
    }

    fn dir_of(&self, partition_id: u64) -> PathBuf {
        self.dir.join(format!("partition-{partition_id}"))
    }

    /// Drops what is known of a partition whose files are damaged. It is then looked at from
    /// its first version again.
    fn forget(&mut self, partition_id: u64) {
        self.known.remove(&partition_id);
        remove_links(&self.dir_of(partition_id));
    }

    fn known(&mut self, partition_id: u64) -> io::Result<&mut Partition> {
        if !self.known.contains_key(&partition_id) {
            let p = Partition::open(self.dir_of(partition_id))?;
            self.known.insert(partition_id, p);
        }
        Ok(self.known.get_mut(&partition_id).expect("just added"))
    }

    fn mark(&mut self, clock: &E, partition_id: u64, name: &str) -> Result<Sweep, Failure> {
        let until = clock.now().after(WORK);
        let from = self.known(partition_id)?.at.through + 1;
        let (mut entries, mut head) = self.partitions.entries(name, from)?;
        if head + 1 < from {
            // The files are of another log than this one.
            self.forget(partition_id);
            (entries, head) = self.partitions.entries(name, 1)?;
        }
        let most = self.most;
        self.known(partition_id)?;
        let p = self.known.get_mut(&partition_id).expect("opened above");
        while !entries.is_empty() {
            for entry in entries {
                let root = entry.root.map(BlockKey::from_u128);
                let (at, mut failed) = (p.at, None);
                let note = |block: BlockKey, len| {
                    p.memory.push((block.as_u128(), length(len)));
                    if p.memory.len() >= most && failed.is_none() {
                        failed = p.write_piece(at).err();
                    }
                };
                self.tree.links_at(root_of(at), Snapshot::at(root), note)?;
                if let Some(err) = failed {
                    return Err(err.into());
                }
                let moved = entry.line > p.at.line;
                p.at = Position {
                    through: entry.index,
                    root: entry.root,
                    version: if entry.root == p.at.root {
                        p.at.version
                    } else {
                        entry.index
                    },
                    line: entry.line,
                };
                if moved {
                    p.end_period()?;
                }
                if clock.now() >= until || clock.is_closed() {
                    break;
                }
            }
            if clock.now() >= until || clock.is_closed() {
                break;
            }
            (entries, head) = self.partitions.entries(name, p.at.through + 1)?;
        }
        let marked = Marked {
            through: p.at.through,
            head,
            version: p.at.version,
            line: p.at.line,
        };
        self.bound_memory()?;
        Ok(Sweep::Marked(marked))
    }

    /// Writes out the partitions with the most links in memory, until all are within the
    /// bound together.
    fn bound_memory(&mut self) -> io::Result<()> {
        while self.known.values().map(|p| p.memory.len()).sum::<usize>() > self.most {
            let most = (self.known.values_mut()).max_by_key(|p| p.memory.len());
            let most = most.expect("some partition holds links");
            most.write_piece(most.at)?;
        }
        Ok(())
    }

    fn used(&mut self, partition_id: u64, from: u128) -> Result<Sweep, Failure> {
        let mut links = self.known(partition_id)?.links(from)?;
        let used = links.by_ref().take(USED_PER_PIECE);
        let used = used.collect::<io::Result<Vec<Link>>>()?;
        let done = used.len() < USED_PER_PIECE;
        Ok(Sweep::Used { used, done })
    }

    /// Walks the version looked at last, whole, and looks for a block of it that is not
    /// among the links.
    fn check(&mut self, partition_id: u64) -> Result<Sweep, Failure> {
        let most = self.most;
        self.known(partition_id)?;
        let p = self.known.get_mut(&partition_id).expect("opened above");
        let (at, dir) = (p.at, p.dir.clone());
        let mut files: Vec<LinkFile> = Vec::new();
        let mut memory: Vec<Link> = Vec::new();
        let mut failed = None;
        let note = |block: BlockKey, len| {
            memory.push((block.as_u128(), length(len)));
            if memory.len() >= most && failed.is_none() {
                memory.sort_unstable();
                let path = dir.join(format!("{}.check", files.len()));
                let links = memory.iter().map(|&link| Ok(link));
                match LinkFile::write(path, 0, at, links) {
                    Ok(file) => files.push(file),
                    Err(err) => failed = Some(err),
                }
                memory.clear();
            }
        };
        let walked = self.tree.links_at(Snapshot::at(None), root_of(at), note);
        memory.sort_unstable();
        let found = match (walked, failed) {
            (Err(err), _) => Err(err.into()),
            (_, Some(err)) => Err(err.into()),
            _ => compare(p, &files, &memory).map_err(Failure::from),
        };
        for file in files {
            std::fs::remove_file(file.path)?;
        }
        let (missing, bytes) = found?;
        Ok(Sweep::Checked(Checked {
            version: at.version,
            missing,
            bytes,
        }))
    }
}

/// The first block of a walk, given as `files` and `memory`, that is no link of `p`, and the
/// bytes of all of them.
fn compare(
    p: &mut Partition,
    files: &[LinkFile],
    memory: &[Link],
) -> io::Result<(Option<u128>, u64)> {
    let mut links = p.links(0)?;
    let mut link = links.next().transpose()?;
    let mut missing = None;
    let mut bytes = 0;
    for used in Merged::new(files, memory, 0)? {
        let (id, len) = used?;
        bytes += u64::from(len) + chunk::PER_ALLOCATION;
        while link.is_some_and(|(noted, _)| noted < id) {
            link = links.next().transpose()?;
        }
        if link.is_none_or(|(noted, _)| noted != id) {
            missing = missing.or(Some(id));
        }
    }
    Ok((missing, bytes))
}

/// Whether `err` says that a file is damaged or gone, and not that the disk failed or is
/// full.
fn is_damage(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof | io::ErrorKind::NotFound
    )
}

/// Removes the files of links in `dir`, and nothing else that may be there.
fn remove_links(dir: &Path) {
    let Ok(listed) = std::fs::read_dir(dir) else {
        return;
    };
    for path in listed.flatten().map(|entry| entry.path()) {
        let extension = path.extension().and_then(|e| e.to_str());
        if matches!(extension, Some("links" | "piece" | "check" | "tmp")) {
            let _ = std::fs::remove_file(path);
        }
    }
}
