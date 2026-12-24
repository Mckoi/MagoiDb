//! A marker: it looks at the versions of partitions, notes which blocks each version added,
//! and answers questions about them. It does one thing at a time, for the collector.
//!
//! It keeps what it knows of each partition in files (see [`files`]).
//!
//! # What it counts as used
//!
//! The *cut* of a partition is the oldest version it keeps. The marker reads it from the
//! partition's last committed entry, and never works out one of its own. So it cannot run
//! ahead of what the partition's primary has promised its clients. A partition whose cut has
//! never moved is looked at from its first version on. If it has moved, the marker walks the
//! version at the cut whole, and goes on from there.
//!
//! A new cut does not count until the marker is told to [`Rebase`](Sweep::Rebase). It then
//! walks the version at the cut, and leaves out the links of everything before it. That takes
//! as long as the version is large, so it is done once a day and not each time it could be.
//!
//! Some versions from before the cut are kept as snapshots. The lookup service has the list,
//! and the marker counts what each version on it uses. See [`snapshots`] for how they are
//! picked and held.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

mod files;
mod snapshots;

use files::{Partition, Sorted, remove_all};

use super::links::{Link, Position};
use crate::block_store::{BlockKey, ClientConfig, ClusterBlockStore};
use crate::btree::{BTree, BTreeConfig, BTreeError, Snapshot};
use crate::partition::{PartitionClient, PartitionClientConfig, PartitionError};
use crate::transport::Endpoint;
use crate::wire::sweep::{Checked, Marked, USED_PER_PIECE};
use crate::wire::{LogEntry, Message, NodeId, Sweep, chunk, decode_frame, encode_frame};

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
    /// The marker has not compared its snapshots with the lookup service's list yet, or that
    /// list does not go up to the marker's base.
    Unsettled,
    /// The lookup service has a cut that the marker has not looked at yet.
    Behind,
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
            Failure::Unsettled => write!(f, "its snapshots are not known yet"),
            Failure::Behind => write!(f, "it has not been looked at up to its cut yet"),
        }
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
            Sweep::PickCut {
                partition_id,
                name,
                retention,
            } => (
                partition_id,
                self.pick(clock, partition_id, &name, &retention),
            ),
            Sweep::Rebase { partition_id, name } => {
                (partition_id, self.rebase(clock, partition_id, &name))
            }
            Sweep::GetUsed {
                partition_id,
                from,
                to,
            } => (partition_id, self.used(partition_id, from, to)),
            Sweep::Check { partition_id } => (partition_id, self.check(partition_id)),
            Sweep::Forget { partition_id } => {
                let forgotten = self.forget(partition_id).map(|()| Sweep::Forgotten);
                (partition_id, forgotten.map_err(Failure::from))
            }
            _ => return None,
        };
        Some(answer.unwrap_or_else(|failure| {
            if let Failure::File(err) = &failure
                && is_damage(err)
            {
                // What cannot be removed is found damaged again.
                let _ = self.forget(id);
            }
            Sweep::Failed(failure.to_string())
        }))
    }

    fn dir_of(&self, partition_id: u64) -> PathBuf {
        self.dir.join(format!("partition-{partition_id}"))
    }

    /// Drops what is known of a partition, and its files. It is then looked at from its oldest
    /// version again.
    fn forget(&mut self, partition_id: u64) -> io::Result<()> {
        self.known.remove(&partition_id);
        remove_all(&self.dir_of(partition_id))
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
        let mut log = self.partitions.entries(name, from)?;
        if log.head + 1 < from {
            // The files are of another log than this one.
            self.forget(partition_id)?;
            log = self.partitions.entries(name, 1)?;
        }
        if log.cut > self.known(partition_id)?.at.through {
            // What it would go on from is not kept any more.
            self.start_at_cut(partition_id, name, log.cut)?;
            log = self.partitions.entries(name, log.cut + 1)?;
        }
        if !self.known(partition_id)?.settled {
            self.settle(partition_id, name, None)?;
        }
        let most = self.most;
        let p = self.known.get_mut(&partition_id).expect("opened above");
        while !log.entries.is_empty() {
            for entry in log.entries {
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
                p.at = at.after(&entry);
                if p.at.line > at.line {
                    p.end_period()?;
                }
                if clock.now() >= until || clock.is_closed() {
                    break;
                }
            }
            if clock.now() >= until || clock.is_closed() {
                break;
            }
            log = self.partitions.entries(name, p.at.through + 1)?;
        }
        let marked = marked(p, log.head, log.cut);
        self.bound_memory()?;
        Ok(Sweep::Marked(marked))
    }

    /// The entry `index` of the log, which is there.
    fn entry(&mut self, name: &str, index: u64) -> Result<LogEntry, Failure> {
        let log = self.partitions.some_entries(name, index, 1)?;
        let entry = log.entries.into_iter().next();
        Ok(entry.ok_or(PartitionError::Unavailable)?)
    }

    /// Everything that the version `new` uses and the version `old` does not, sorted.
    fn walk(&mut self, partition_id: u64, old: Snapshot, new: Snapshot) -> Result<Sorted, Failure> {
        let most = self.most;
        let mut sorter = self.known(partition_id)?.sorter(most)?;
        let note = |block: BlockKey, len| sorter.push((block.as_u128(), length(len)));
        let walked = self.tree.links_at(old, new, note);
        let sorted = sorter.finish()?;
        walked?;
        Ok(sorted)
    }

    /// Forgets the partition, and starts it again at its oldest version, `cut`.
    fn start_at_cut(&mut self, partition_id: u64, name: &str, cut: u64) -> Result<(), Failure> {
        self.forget(partition_id)?;
        let entry = self.entry(name, cut)?;
        let at = Position {
            version: cut,
            changes: 1,
            time: entry.time,
            ..Position::default().after(&entry)
        };
        let used = self.walk(partition_id, Snapshot::at(None), root_of(at))?;
        self.settle(partition_id, name, Some((at, used)))?;
        Ok(())
    }

    /// Where the version `cut` stands, which has been looked at.
    fn position_of(
        &mut self,
        partition_id: u64,
        name: &str,
        cut: u64,
    ) -> Result<Position, Failure> {
        let p = self.known(partition_id)?;
        let mut at = p.end_at(cut).unwrap_or_else(|| p.end_before(cut));
        // Another sweeper may have moved the cut to where no period of this one ends.
        while at.version < cut && at.through < cut {
            let entry = self.entry(name, at.through + 1)?;
            at = at.after(&entry);
        }
        at.version = cut;
        Ok(at)
    }

    /// Leaves out what only the versions before the partition's cut use, and joins the files of
    /// old periods.
    fn rebase(&mut self, clock: &E, partition_id: u64, name: &str) -> Result<Sweep, Failure> {
        let (head, bounds) = self.partitions.head_and_bounds(name)?;
        let cut = bounds.cut;
        let p = self.known(partition_id)?;
        let mut base = None;
        if p.base().version < cut && cut <= p.at.through {
            let at = self.position_of(partition_id, name, cut)?;
            let used = self.walk(partition_id, Snapshot::at(None), root_of(at))?;
            base = Some((at, used));
        }
        let dropped = self.settle(partition_id, name, base)?;
        let now = clock.now();
        let p = self.known(partition_id)?;
        p.join_periods(now)?;
        let marked = marked(p, head.index, cut);
        Ok(Sweep::Rebased { marked, dropped })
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

    fn used(&mut self, partition_id: u64, from: u128, to: u128) -> Result<Sweep, Failure> {
        let p = self.known(partition_id)?;
        if !p.settled {
            return Err(Failure::Unsettled);
        }
        let line = p.at.line;
        let past = |link: &io::Result<Link>| link.as_ref().is_ok_and(|&(id, _)| id >= to);
        let used = p.links(from, to).take_while(|link| !past(link));
        let used = used.take(USED_PER_PIECE);
        let used = used.collect::<io::Result<Vec<Link>>>()?;
        let done = used.len() < USED_PER_PIECE;
        Ok(Sweep::Used { used, line, done })
    }

    /// Walks the version looked at last, whole, and looks for a block of it that is not
    /// among the links.
    fn check(&mut self, partition_id: u64) -> Result<Sweep, Failure> {
        let at = self.known(partition_id)?.at;
        let used = self.walk(partition_id, Snapshot::at(None), root_of(at))?;
        let (missing, bytes) = compare(self.known(partition_id)?, &used)?;
        Ok(Sweep::Checked(Checked {
            version: at.version,
            missing,
            bytes,
        }))
    }
}

/// How far the partition has been looked at. Its log ends at `head` and holds `cut`.
fn marked(p: &Partition, head: u64, cut: u64) -> Marked {
    Marked {
        through: p.at.through,
        head,
        version: p.at.version,
        line: p.at.line,
        cut,
        base: p.base().version,
        since: p.base().time,
        versions: p.versions(),
        snapshots: p.snapshots(),
    }
}

/// The first allocation of `used` that is not noted for `p`, and the bytes of all of them.
fn compare(p: &mut Partition, used: &Sorted) -> io::Result<(Option<u128>, u64)> {
    let mut links = p.links(0, u128::MAX);
    let mut link = links.next().transpose()?;
    let mut missing = None;
    let mut bytes = 0;
    for used in used.links() {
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
