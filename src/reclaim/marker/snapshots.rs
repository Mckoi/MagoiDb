//! The snapshots of a partition: which versions become snapshots, and what they use.
//!
//! The marker only proposes snapshots. The lookup service has the list of those that are kept,
//! and may take part of a proposal. What the marker counts as used goes by that list alone.

use super::files::Sorted;
use super::{Failure, Marker, root_of};
use crate::block_store::BlockKey;
use crate::btree::Snapshot;
use crate::partition::PartitionError;
use crate::reclaim::links::Position;
use crate::transport::Endpoint;
use crate::wire::sweep::SnapshotSpan;
use crate::wire::{
    Keep, KeptSnapshot, LogEntry, MOST_SNAPSHOTS, Retention, Snapshots, Sweep, Time,
};

/// The moments that snapshots are of: the multiples of `every`.
struct Moments {
    every: u64,
    /// The first one from which on snapshots are kept.
    first: u64,
}

impl Moments {
    fn new(rule: &Snapshots, now: Time) -> Self {
        let every = Keep::For(rule.every).millis().max(1);
        let first = match rule.keep {
            Keep::Forever => 0,
            keep => now.0.saturating_sub(keep.millis()).div_ceil(every) * every,
        };
        Self { every, first }
    }

    /// The last moment before `time`, if there is one.
    fn before(&self, time: Time) -> Option<u64> {
        Some(time.0.checked_sub(1)? / self.every * self.every)
    }
}

/// How many of `all`, which are in order, are not needed any more. `cut` is when the oldest
/// version of the window was committed.
fn dropped(all: &[KeptSnapshot], rule: &Snapshots, first: u64, cut: Time) -> usize {
    let of_first = match cut.0 <= first {
        // The version of the first moment is in the window, or it is the one at the cut.
        true => all.len(),
        // It is the last one that was committed by then.
        false => all.partition_point(|s| s.time.0 <= first).saturating_sub(1),
    };
    let most = all.len().saturating_sub(MOST_SNAPSHOTS as usize);
    let at_least = usize::try_from(rule.at_least).unwrap_or(usize::MAX);
    of_first.min(all.len().saturating_sub(at_least)).max(most)
}

impl<E: Endpoint> Marker<E> {
    /// Says where the cut falls with `retention`, which versions before it become snapshots,
    /// and which snapshots go.
    pub(super) fn pick(
        &mut self,
        clock: &E,
        partition_id: u64,
        name: &str,
        retention: &Retention,
    ) -> Result<Sweep, Failure> {
        let now = clock.now();
        let (last, listed) = self.partitions.snapshots(name)?;
        let from = self.oldest_kept(partition_id, name, last)?;
        let mut picked = self.known(partition_id)?.pick(retention, now, from);
        let (mut added, mut drop_before) = (Vec::new(), 0);
        let mut left = listed.clone();
        if retention.versions != Keep::Forever && picked.cut > 0 {
            let mut gone = left.len();
            if let Some(rule) = &retention.snapshots {
                let moments = Moments::new(rule, now);
                if picked.cut > last {
                    added = self.find(clock, name, last, picked.since, rule, &moments)?;
                }
                left.extend(&added);
                gone = dropped(&left, rule, moments.first, picked.since);
            }
            drop_before = left.get(gone).map_or(picked.cut, |s| s.index);
            left.drain(..gone);
            added.retain(|s| s.index >= drop_before);
        }
        let old = listed.iter().filter(|s| s.index < drop_before).count();
        picked.gone = picked.gone.saturating_sub(added.len() as u64) + old as u64;
        picked.snapshots = SnapshotSpan::of(&left);
        Ok(Sweep::Picked {
            picked,
            added,
            drop_before,
        })
    }

    /// Where the oldest version stands that is still kept. That is the marker's base, or the
    /// lookup service's cut, `last`, if that is further on.
    ///
    /// The cut is further on when the sweeper stopped between moving it and taking the version
    /// there as the base, or when another sweeper moved it. A new cut and the snapshots to drop
    /// must be worked out from there. Going by the older base, the marker would take the
    /// snapshots for versions of the window, and would drop them.
    fn oldest_kept(
        &mut self,
        partition_id: u64,
        name: &str,
        last: u64,
    ) -> Result<Position, Failure> {
        let p = self.known(partition_id)?;
        if p.base().version >= last {
            return Ok(p.base());
        }
        if p.at.through < last {
            return Err(Failure::Behind);
        }
        self.position_of(partition_id, name, last)
    }

    /// The snapshots among the versions from `last` up to the cut, whose version was committed
    /// at `cut`, in order. It goes back from the cut, one version at a time, and stops at the
    /// first that is not needed. The list is whole, or there is none.
    fn find(
        &mut self,
        clock: &E,
        name: &str,
        last: u64,
        cut: Time,
        rule: &Snapshots,
        moments: &Moments,
    ) -> Result<Vec<KeptSnapshot>, Failure> {
        let mut found = Vec::new();
        let mut moment = moments.before(cut);
        while let Some(at) = moment
            && (at >= moments.first || (found.len() as u64) < rule.at_least)
            && (found.len() as u64) < MOST_SNAPSHOTS
        {
            if clock.is_closed() {
                return Err(PartitionError::Unavailable.into());
            }
            let head = match self.partitions.version_at(name, Time(at)) {
                Ok(head) if head.index >= last => head,
                // It was there before the last cut, and was decided on then.
                Ok(_) | Err(PartitionError::NotFound | PartitionError::Reclaimed) => break,
                Err(err) => return Err(err.into()),
            };
            let entry = self.first_with_root(name, last.max(1), head.index)?;
            found.push(KeptSnapshot {
                index: entry.index,
                time: entry.time,
                root: entry.root,
            });
            moment = moments.before(entry.time);
        }
        found.reverse();
        Ok(found)
    }

    /// The first entry from `from` on that has the root of the entry `index`: the one that made
    /// the version. Entries that repeat a root follow it at once.
    fn first_with_root(&mut self, name: &str, from: u64, index: u64) -> Result<LogEntry, Failure> {
        let entry = self.entry(name, index)?;
        let mut found = entry;
        let (mut low, mut high) = (from, index);
        // The entry just before is asked for first. It nearly always has another root.
        let mut middle = index.saturating_sub(1).max(from);
        while low < high {
            let other = self.entry(name, middle)?;
            if other.root == entry.root {
                (found, high) = (other, middle);
            } else {
                low = middle + 1;
            }
            middle = low + (high - low) / 2;
        }
        Ok(found)
    }

    /// Makes the partition's snapshots those of the lookup service's list. With a `base`, that
    /// version becomes the base in the same step. Returns the highest id of an allocation that
    /// may not count as used any more, if there is one.
    ///
    /// The list is read after the cut, so it is complete up to the base. Only the snapshots
    /// whose files are missing, or go before another version than now, are walked.
    pub(super) fn settle(
        &mut self,
        partition_id: u64,
        name: &str,
        base: Option<(Position, Sorted)>,
    ) -> Result<Option<u128>, Failure> {
        let (upto, mut listed) = self.partitions.snapshots(name)?;
        let p = self.known(partition_id)?;
        let at = base.as_ref().map_or(p.base(), |(at, _)| *at);
        if upto < at.version {
            return Err(Failure::Unsettled);
        }
        // Those from the base on are among the versions looked at one by one.
        listed.retain(|s| s.index < at.version);
        // Until the chain and the base are both new, one of them may lack something.
        p.settled = false;
        let mut chain = Vec::with_capacity(listed.len());
        let (mut next, mut next_root) = (at.version, root_of(at));
        for &snapshot in listed.iter().rev() {
            let root = Snapshot::at(snapshot.root.map(BlockKey::from_u128));
            let known = self.known(partition_id)?.snapshot(snapshot.index, next);
            chain.push(match known {
                Some(file) => file,
                None => {
                    let links = self.walk(partition_id, next_root, root)?;
                    (self.known(partition_id)?).write_snapshot(snapshot, next, &links)?
                }
            });
            (next, next_root) = (snapshot.index, root);
        }
        chain.reverse();
        let p = self.known(partition_id)?;
        let mut dropped = None;
        if let Some((at, used)) = base {
            dropped = p.set_base(at, &used)?;
        }
        dropped = dropped.max(p.set_snapshots(chain)?);
        p.settled = true;
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests;
