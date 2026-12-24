//! The *sweeper*: it finds out which stored blocks are still in use, and gives back the space
//! of the rest.
//!
//! # What is in use
//!
//! A partition's log names the root of every version it has had. Each version is walked once
//! against the one before it. The blocks that the newer one uses and the older one does not
//! are its *links* ([`BTree::links_at`](crate::btree::BTree::links_at)). An allocation is in
//! use if it is a link of some version.
//!
//! A partition whose [`Retention`] sets a window drops its old versions. Its *cut* is the
//! oldest version it still keeps. What is in use is then all that the version at the cut uses,
//! and the links of the versions after it. The cut is held in the partition's log. Reads of a
//! version before it fail with [`Reclaimed`](crate::partition::PartitionError::Reclaimed).
//! Some versions from before the cut can be kept as *snapshots* ([`Snapshots`]). What each of
//! them uses is in use as well. The lookup service has the list of them.
//!
//! Work that has not committed has written blocks that no version uses yet. Each group of
//! partitions has a *line*, a block id. No work that can still commit has written to a block
//! below it (see [`LookupConfig::unfinished_for`](crate::lookup::LookupConfig)). What lies
//! below the line and is in no link is *dead*, for good. With [`ReclaimConfig::clear`], the
//! block services are asked to write such blocks again without what is dead in them, and to
//! delete those that hold nothing else.
//!
//! # The parts
//!
//! - A [`marker`] serves some of the partitions. It reads their logs and the branches of
//!   their trees, notes the links in files, and answers questions from them.
//! - The [`collector`] leads the work. It asks the lookup service for the partitions and the
//!   blocks, has the markers look at new versions once a minute, adds up what each group
//!   uses once an hour, moves the cuts once a day, and has the unused space given back.
//!
//! Both are clients of the other services, and no commit waits for them. They talk to each
//! other in messages alone. Each runs a blocking loop on a thread of its own, and stops when
//! its endpoints are closed.
//!
//! # Files
//!
//! Everything is kept in one directory, `reclaim/` in the system's directory. It can be made
//! again from the partitions, so a file that is lost or damaged costs time and nothing else.
//!
//! ```text
//! reclaim/partition-<id>/   the links of one partition, the marker's (see `marker`)
//! reclaim/group-<number>    what one group uses, the collector's (see `collector`)
//! ```

use std::fmt;
use std::time::Duration;

pub(crate) mod collector;
mod links;
pub(crate) mod marker;
#[cfg(test)]
mod tests;
mod threads;

pub use threads::Sweeper;
pub(crate) use threads::ask;

pub use crate::wire::sweep::{
    GroupSpace, PartitionRetention, PartitionSpace, Picked, SnapshotSpan, Space,
};
pub use crate::wire::{Keep, KeptSnapshot, Retention, RetentionChange, Snapshots};

/// The sweeper's directory in the system's.
pub(crate) const RECLAIM_DIR: &str = "reclaim";

/// Settings of the sweeper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReclaimConfig {
    /// Whether there is a sweeper at all. Without one, nothing is looked at.
    pub enabled: bool,
    /// How many threads read partitions.
    pub markers: usize,
    /// How long a transaction or an upload may take, from its first write to its commit.
    /// What it wrote is left alone until then.
    pub unfinished_for: Duration,
    /// How often each group's used and unused bytes are added up.
    pub sweep_every: Duration,
    /// How often each partition's oldest versions are dropped, if its retention sets a window.
    /// That walks the oldest version kept whole.
    pub expire_every: Duration,
    /// How often each partition's newest version is walked whole, to check that all it uses
    /// has been noted.
    pub check_every: Duration,
    /// How often the markers look for new versions. The first look is this long after the
    /// start.
    pub look_every: Duration,
    /// The bytes of links a marker holds in memory before it writes them to a file.
    pub memory: usize,
    /// Whether the space of what no version uses is given back. If not, it is only reported.
    pub clear: bool,
    /// How much of a block must be unused, in percent, for it to be written again without
    /// that. A lower number gives back more and writes more. A block of which nothing is
    /// used is always deleted.
    pub rewrite_at: u32,
    /// The bytes a second that a block server reads, on average, of the blocks it writes
    /// again.
    pub rewrite_rate: u64,
    /// The retention of new partitions. It counts only until one has been set for them in the
    /// running system. The system keeps that one, and it wins from then on.
    pub retention: Retention,
}

impl Default for ReclaimConfig {
    /// One marker, 24 hours for unfinished work, a sum an hour, a pass over old versions and a
    /// check a day, a look a minute, and 64 MiB of links in memory. Unused space is given back:
    /// blocks are written again when a quarter of them is unused, at 16 MiB a second. Every
    /// version is kept.
    fn default() -> Self {
        Self {
            enabled: true,
            markers: 1,
            unfinished_for: Duration::from_secs(24 * 3600),
            sweep_every: Duration::from_secs(3600),
            expire_every: Duration::from_secs(24 * 3600),
            check_every: Duration::from_secs(24 * 3600),
            look_every: Duration::from_secs(60),
            memory: 64 << 20,
            clear: true,
            rewrite_at: 25,
            rewrite_rate: 16 << 20,
            retention: Retention::default(),
        }
    }
}

impl ReclaimConfig {
    /// Checks the rules the settings must follow.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.markers == 0 {
            return Err("markers must be at least 1");
        }
        if self.sweep_every.is_zero() || self.look_every.is_zero() {
            return Err("sweep_every and look_every must be longer than zero");
        }
        if self.rewrite_at == 0 || self.rewrite_at > 100 {
            return Err("rewrite_at must be from 1 to 100");
        }
        if self.rewrite_rate == 0 {
            return Err("rewrite_rate must be at least 1");
        }
        Ok(())
    }
}

/// `bytes` in the largest unit that leaves a whole number before the point.
fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KiB", "MiB", "GiB", "TiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} bytes"),
        _ => format!("{size:.1} {}", UNITS[unit]),
    }
}

impl fmt::Display for Space {
    /// One line for each partition, then a few for each group.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "one copy of the data")?;
        for p in &self.partitions {
            let (name, group, live) = (&p.name, p.group, size(p.live));
            write!(
                f,
                "\npartition {name} (group {group}): the newest version uses {live}"
            )?;
            write!(f, "; {} of {} log entries looked at", p.marked, p.head)?;
            write!(f, "\n  keeps {}: ", p.retention)?;
            match p.kept_from {
                0 => write!(f, "all {} versions so far", p.versions)?,
                from => write!(f, "{} versions, from {from} of {} on", p.versions, p.since)?,
            }
            let SnapshotSpan { count, since, .. } = p.snapshots;
            if count > 0 {
                write!(
                    f,
                    "\n  and {count} snapshots from before that, since {since}"
                )?;
            }
        }
        for g in &self.groups {
            write!(f, "\ngroup {}:", g.group)?;
            let rows = [
                ("used by the newest versions", g.live),
                ("used by older versions alone", g.old),
                ("not used, may still be committed", g.unfinished),
                ("not used", g.dead),
                ("given back so far", g.given_back),
            ];
            for (what, bytes) in rows {
                write!(f, "\n  {what:<34}{:>12}", size(bytes))?;
            }
            if let Some(why) = &g.held_by {
                write!(f, "\n  waiting: {why}")?;
            }
            if let Some(why) = &g.stopped {
                write!(f, "\n  STOPPED by a fault: {why}")?;
            }
        }
        Ok(())
    }
}
