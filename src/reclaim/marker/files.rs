//! What a marker knows of one partition, and the files that hold it.
//!
//! ```text
//! <cut>.base              every allocation that the version <cut> uses
//! <version>-<next>.snap   what the snapshot <version> uses and the version <next> does not
//! <first>-<through>.links the links of the versions of a whole period
//! <number>.piece          links of the period under way, in the order written
//! <list>-<number>.run     part of a list that is being sorted
//! ```
//!
//! A *period* is the versions up to an entry that moves the line. New links are gathered in
//! memory. They are written to a piece when they take too much of it, and when the marker
//! stops. At the end of a period its pieces and what is in memory become one file. Periods
//! that ended on the same day, more than a week ago, are joined into one.
//!
//! The *base* is there once the partition's cut has moved. The allocations in use are then
//! those of the base and the links of the versions after it. The files of older periods are
//! removed.
//!
//! The *snapshots* are versions from before the cut that are still kept. They form a chain:
//! each has a file of what it uses and the next newer kept version does not. The next one of
//! the newest snapshot is the base. So all that a snapshot uses is in its own file, in that of
//! a newer one or in the base. When the oldest snapshot is dropped, its file is removed, and
//! no other file changes.
//!
//! The list of snapshots is the lookup service's. A partition is *settled* once its chain has
//! been compared with that list and made complete. Until then nobody is told what is in use,
//! or the blocks of a snapshot that the files lack would be taken for unused.
//!
//! Every file says how far the partition had been looked at when it was written. After a
//! crash the marker goes on from the furthest one, and looks at the versions after it again.
//! A link that is noted twice does no harm. A new file that takes the place of others is
//! written before they are removed. If a crash comes between, they are removed at the next
//! start.

use std::io;
use std::path::{Path, PathBuf};

use crate::reclaim::links::{Link, LinkFile, Merged, Position};
use crate::service::names;
use crate::wire::sweep::{Picked, SnapshotSpan};
use crate::wire::{Keep, KeptSnapshot, Retention, Time};

const DAY: u64 = 24 * 3600 * 1000;
/// How many whole days old periods must be before they are joined.
const JOIN_AFTER: u64 = 7;

/// What a marker knows of one partition.
#[derive(Debug)]
pub(super) struct Partition {
    dir: PathBuf,
    /// The file of the version at the cut, once there is a cut.
    base: Option<LinkFile>,
    /// The files of the snapshots before the cut, in order. The `first` of each is the version
    /// that comes next in the chain.
    snapshots: Vec<LinkFile>,
    /// Whether the snapshots are all those of the lookup service's list.
    pub(super) settled: bool,
    /// The files of whole periods, in order.
    periods: Vec<LinkFile>,
    /// The pieces of the period under way, in order.
    pieces: Vec<LinkFile>,
    next_piece: u64,
    /// Numbers the lists that are sorted, since two may be in use at once.
    next_sort: u64,
    /// The first version of the period under way.
    first: u64,
    /// Links in no file yet, in any order.
    pub(super) memory: Vec<Link>,
    pub(super) at: Position,
}

fn remove_files(files: impl IntoIterator<Item = LinkFile>) -> io::Result<()> {
    files
        .into_iter()
        .try_for_each(|file| std::fs::remove_file(file.path))
}

impl Partition {
    /// The state that the files in `dir` hold. A missing directory is a partition not
    /// looked at yet.
    pub(super) fn open(dir: PathBuf) -> io::Result<Self> {
        let mut p = Self {
            dir,
            base: None,
            snapshots: Vec::new(),
            settled: false,
            periods: Vec::new(),
            pieces: Vec::new(),
            next_piece: 1,
            next_sort: 1,
            first: 1,
            memory: Vec::new(),
            at: Position::default(),
        };
        let listed = match std::fs::read_dir(&p.dir) {
            Ok(listed) => listed,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(p),
            Err(err) => return Err(err),
        };
        let (mut bases, mut periods, mut snapshots) = (Vec::new(), Vec::new(), Vec::new());
        for entry in listed {
            let path = entry?.path();
            match path.extension().and_then(|e| e.to_str()) {
                Some("base") => bases.push(LinkFile::open(path)?),
                Some("snap") => snapshots.push(LinkFile::open(path)?),
                Some("links") => periods.push(LinkFile::open(path)?),
                Some("piece") => p.pieces.push(LinkFile::open(path)?),
                // Left by a crash as it was written.
                Some("tmp" | "run") => std::fs::remove_file(path)?,
                _ => {}
            }
        }
        // Each step below also finds what a crash left of the files that a new one replaced.
        let mut old = Vec::new();
        bases.sort_by_key(|f| f.at.version);
        p.base = bases.pop();
        old.append(&mut bases);
        let (cut, mut next) = match &p.base {
            Some(base) => {
                p.at = base.at;
                (base.at.version, base.at.through + 1)
            }
            None => (0, 1),
        };

        // The chain goes back from the base. Of two files that go before one version, the newer
        // snapshot's is in it, and the other's was made before that snapshot was there.
        snapshots.sort_by_key(|f| f.at.version);
        let mut after = cut;
        for file in snapshots.into_iter().rev() {
            if file.first == after && cut > 0 {
                after = file.at.version;
                p.snapshots.push(file);
            } else {
                old.push(file);
            }
        }
        p.snapshots.reverse();

        // Of files that start with the same version, the longest was made from the others.
        periods.sort_by_key(|f| (f.first, std::cmp::Reverse(f.at.through)));
        for period in periods {
            let joined = (p.periods.last()).is_some_and(|f| period.at.through <= f.at.through);
            if joined || (cut > 0 && period.at.version <= cut) {
                old.push(period);
                continue;
            }
            // The first one after the base may start before the cut, but not after it.
            let follows = match p.periods.is_empty() {
                true => period.first <= next,
                false => period.first == next,
            };
            if !follows {
                let why = format!("{}: a period is missing before it", period.path.display());
                return Err(io::Error::new(io::ErrorKind::InvalidData, why));
            }
            next = period.at.through + 1;
            p.at = period.at;
            p.periods.push(period);
        }
        p.first = next;

        p.pieces.sort_by(|a, b| a.path.cmp(&b.path));
        if let Some(last) = p.pieces.last() {
            let number = last.path.file_stem().and_then(|s| s.to_str());
            p.next_piece = number.and_then(|n| n.parse().ok()).unwrap_or(0) + 1;
            // Pieces of a period that has its whole file, or that ended before the cut.
            if last.at.through < p.at.through
                || (!p.periods.is_empty() && p.pieces[0].first < next)
                || (cut > 0 && last.at.version <= cut)
            {
                old.append(&mut p.pieces);
            } else {
                p.at = last.at;
                p.first = p.pieces[0].first;
            }
        }
        remove_files(old)?;
        Ok(p)
    }

    pub(super) fn make_dir(&self) -> io::Result<()> {
        names::create_dirs_synced(&self.dir)
    }

    /// The version at the cut, as the files have it. Everything before it is left out.
    pub(super) fn base(&self) -> Position {
        self.base.as_ref().map_or(Position::default(), |f| f.at)
    }

    /// The snapshots whose blocks count as used.
    pub(super) fn snapshots(&self) -> SnapshotSpan {
        let oldest = self.snapshots.first().map(|f| f.at).unwrap_or_default();
        SnapshotSpan {
            count: self.snapshots.len() as u64,
            oldest: oldest.version,
            since: oldest.time,
        }
    }

    /// The file of the snapshot `version` that goes before the version `next`, if there is one.
    pub(super) fn snapshot(&self, version: u64, next: u64) -> Option<LinkFile> {
        let is_it = |f: &&LinkFile| (f.at.version, f.first) == (version, next);
        self.snapshots.iter().find(is_it).cloned()
    }

    /// Writes the file of a snapshot that goes before the version `next`. It counts once it is
    /// in the chain given to [`set_snapshots`](Self::set_snapshots).
    pub(super) fn write_snapshot(
        &self,
        snapshot: KeptSnapshot,
        next: u64,
        links: &Sorted,
    ) -> io::Result<LinkFile> {
        self.make_dir()?;
        let version = snapshot.index;
        let path = self.dir.join(format!("{version:016x}-{next:016x}.snap"));
        let at = Position {
            through: version,
            root: snapshot.root,
            version,
            time: snapshot.time,
            ..Position::default()
        };
        LinkFile::write(path, next, at, links.links())
    }

    /// Takes `chain`, which ends at the base, as the snapshots. The files that are not in it go.
    /// Returns the highest id among those, if there were any.
    pub(super) fn set_snapshots(&mut self, chain: Vec<LinkFile>) -> io::Result<Option<u128>> {
        let mut old = std::mem::replace(&mut self.snapshots, chain);
        old.retain(|f| !self.snapshots.iter().any(|new| new.path == f.path));
        let highest = old.iter().map(|f| f.highest).max();
        remove_files(old)?;
        Ok(highest)
    }

    /// How many versions there are from the base on.
    pub(super) fn versions(&self) -> u64 {
        self.at.changes + 1 - self.base().changes.max(1)
    }

    /// Writes the links in memory to a piece. `at` is where the partition is.
    pub(super) fn write_piece(&mut self, at: Position) -> io::Result<()> {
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
    pub(super) fn end_period(&mut self) -> io::Result<()> {
        if self.memory.is_empty() && self.pieces.is_empty() {
            return Ok(());
        }
        self.make_dir()?;
        self.memory.sort_unstable();
        let links = Merged::new(&self.pieces, &self.memory, 0);
        let file = LinkFile::write(
            self.path_of(self.first, self.at),
            self.first,
            self.at,
            links,
        )?;
        self.periods.push(file);
        self.first = self.at.through + 1;
        self.memory = Vec::new();
        remove_files(std::mem::take(&mut self.pieces))
    }

    fn path_of(&self, first: u64, at: Position) -> PathBuf {
        self.dir
            .join(format!("{first:016x}-{:016x}.links", at.through))
    }

    /// Every allocation in use from the id `from` up to but not including `to`, in order, each
    /// once. Some with a higher id may come after them.
    pub(super) fn links(&mut self, from: u128, to: u128) -> Merged<'_> {
        self.memory.sort_unstable();
        let files = self.base.iter().chain(&self.snapshots);
        let files = files.chain(&self.periods).chain(&self.pieces);
        Merged::new(files.filter(|f| f.lowest < to), &self.memory, from)
    }

    /// Where the cut would fall at `now` with `retention`, if the oldest version kept now is
    /// the one at `from`. It never falls before that.
    ///
    /// It is the last place at which a period ends that keeps enough. The version there must
    /// have been added before the window starts. It was then the newest one, or an older one,
    /// as the window starts, so no version that was the newest within the window is left out.
    ///
    /// Snapshots are not picked here, since that takes the partition's log.
    pub(super) fn pick(&self, retention: &Retention, now: Time, from: Position) -> Picked {
        let left = |at: Position| self.at.changes + 1 - at.changes.max(1);
        let mut cut = from;
        if let Keep::For(window) = retention.versions {
            let ends = self.periods.iter().map(|f| f.at);
            cut = ends
                .take_while(|at| {
                    now >= at.time.after(window) && left(*at) >= retention.at_least.max(1)
                })
                .last()
                .filter(|at| at.version > from.version)
                .unwrap_or(from);
        }
        Picked {
            cut: cut.version,
            since: cut.time,
            left: left(cut),
            gone: left(from) - left(cut),
            snapshots: SnapshotSpan::default(),
        }
    }

    /// Where the version `cut` stands, if a period ends with it or it is the last one. From
    /// there on no older link is needed.
    pub(super) fn end_at(&self, cut: u64) -> Option<Position> {
        let mut ends = self.periods.iter().map(|f| f.at).chain([self.at]).rev();
        ends.find(|at| at.version == cut)
    }

    /// Where the last period stands that ends before the version `cut`.
    pub(super) fn end_before(&self, cut: u64) -> Position {
        let ends = self.periods.iter().map(|f| f.at);
        ends.take_while(|at| at.version < cut)
            .last()
            .unwrap_or(self.base())
    }

    /// Takes `used`, the sorted list of what the version at `at` uses, as the base. Older
    /// links go. Returns the highest id among those, if there were any.
    ///
    /// A period in which other versions follow the one at `at` stays whole.
    pub(super) fn set_base(&mut self, at: Position, used: &Sorted) -> io::Result<Option<u128>> {
        self.make_dir()?;
        let path = self.dir.join(format!("{:016x}.base", at.version));
        let base = LinkFile::write(path, 0, at, used.links())?;
        let mut old: Vec<LinkFile> = self.base.replace(base).into_iter().collect();
        let gone = (self.periods).partition_point(|f| f.at.version <= at.version);
        old.extend(self.periods.drain(..gone));
        let mut highest = None;
        if self.at.version <= at.version {
            old.append(&mut self.pieces);
            highest = self.memory.iter().map(|link| link.0).max();
            self.memory = Vec::new();
            self.at = at;
            self.first = at.through + 1;
        }
        highest = highest.max(old.iter().map(|f| f.highest).max());
        remove_files(old)?;
        Ok(highest)
    }

    /// Joins the files of the periods that ended on the same day, for the days that ended more
    /// than a week before `now`.
    pub(super) fn join_periods(&mut self, now: Time) -> io::Result<()> {
        let day = |f: &LinkFile| f.at.time.0 / DAY;
        let before = (now.0 / DAY).saturating_sub(JOIN_AFTER);
        let mut start = 0;
        while start < self.periods.len() && day(&self.periods[start]) < before {
            let of_day = day(&self.periods[start]);
            let days = self.periods[start..]
                .iter()
                .take_while(|f| day(f) == of_day);
            let end = start + days.count();
            if end > start + 1 {
                let files = &self.periods[start..end];
                let (first, at) = (files[0].first, files[files.len() - 1].at);
                let path = self.path_of(first, at);
                let joined = LinkFile::write(path, first, at, Merged::new(files, &[], 0))?;
                remove_files(self.periods.splice(start..end, [joined]))?;
            }
            start += 1;
        }
        Ok(())
    }

    /// A list to be sorted, in the partition's directory.
    pub(super) fn sorter(&mut self, most: usize) -> io::Result<Sorter> {
        self.make_dir()?;
        self.next_sort += 1;
        Ok(Sorter {
            number: self.next_sort,
            dir: self.dir.clone(),
            most,
            sorted: Sorted::default(),
            failed: None,
        })
    }
}

/// Sorts a list of links that may be too long for memory.
pub(super) struct Sorter {
    dir: PathBuf,
    /// The list's number, which no other list of this run of the marker has.
    number: u64,
    /// The most links it holds in memory.
    most: usize,
    sorted: Sorted,
    failed: Option<io::Error>,
}

/// A sorted list, part of it in files, which are removed with it.
#[derive(Debug, Default)]
pub(super) struct Sorted {
    files: Vec<LinkFile>,
    memory: Vec<Link>,
}

impl Sorter {
    pub(super) fn push(&mut self, link: Link) {
        let sorted = &mut self.sorted;
        sorted.memory.push(link);
        if sorted.memory.len() >= self.most && self.failed.is_none() {
            sorted.memory.sort_unstable();
            let name = format!("{}-{}.run", self.number, sorted.files.len());
            let path = self.dir.join(name);
            let links = sorted.memory.iter().map(|&link| Ok(link));
            match LinkFile::write(path, 0, Position::default(), links) {
                Ok(file) => sorted.files.push(file),
                Err(err) => self.failed = Some(err),
            }
            sorted.memory.clear();
        }
    }

    pub(super) fn finish(mut self) -> io::Result<Sorted> {
        self.sorted.memory.sort_unstable();
        match self.failed {
            Some(err) => Err(err),
            None => Ok(self.sorted),
        }
    }
}

impl Sorted {
    pub(super) fn links(&self) -> Merged<'_> {
        Merged::new(&self.files, &self.memory, 0)
    }
}

impl Drop for Sorted {
    fn drop(&mut self) {
        // One that cannot be removed goes at the next start.
        let _ = remove_files(self.files.drain(..));
    }
}

/// Removes a partition's files in `dir`, and nothing else that may be there. They are gone
/// for good when it returns, also after a power loss.
pub(super) fn remove_all(dir: &Path) -> io::Result<()> {
    let listed = match std::fs::read_dir(dir) {
        Ok(listed) => listed,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in listed {
        let path = entry?.path();
        let extension = path.extension().and_then(|e| e.to_str());
        if matches!(
            extension,
            Some("base" | "snap" | "links" | "piece" | "run" | "tmp")
        ) {
            std::fs::remove_file(path)?;
        }
    }
    names::sync_dir(dir, true)
}

#[cfg(test)]
mod tests;
