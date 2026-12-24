//! The daily pass over old versions: it moves the partitions' cuts up.
//!
//! A partition's *retention* says how long it keeps its versions, and its *cut* is the oldest
//! one it keeps. For each partition of the group that is due:
//!
//! 1. The marker says where the cut falls with the retention, which versions before it are to
//!    be kept as snapshots, and which snapshots go.
//! 2. The lookup service is asked to move the cut there and to change its list of snapshots. It
//!    refuses if the retention has been set anew since the partitions were listed. Then the
//!    next look works out another.
//! 3. The collector waits until a committed entry of the partition's log holds the cut. The
//!    versions before it can be read no more from then on.
//! 4. The marker stops counting what only those versions use.
//!
//! The sums of the blocks that the old versions used are then out of date. The collector
//! counts them again before it clears anything (see
//! [`add_up`](Collector::add_up)).
//!
//! A pass that ends part way does no harm. The partition stays due, and everything done so far
//! is found done.

use super::{Collector, Dropped, LINE_LOOK, LINE_WAIT, LastPass, Stop, oldest_of};
use crate::transport::Endpoint;
use crate::wire::sweep::{Marked, PartitionRetention, Picked, SnapshotSpan};
use crate::wire::{Keep, KeptSnapshot, Message, Retention, RetentionChange, Sweep};

impl<E: Endpoint> Collector<E> {
    /// The pass over the partitions of `group` that are due. A partition that cannot be done
    /// does not keep the others waiting.
    pub(super) fn expire(&mut self, group: u32) -> Result<(), Stop> {
        let mut held = Ok(());
        for id in self.of_group(group) {
            let Some(Ok(marked)) = self.marked.get(&id).cloned() else {
                continue;
            };
            let retention = self.partitions[&id].retention;
            let last = self.groups[&group].partitions.get(&id).and_then(|p| p.pass);
            let every = self.setup.config.expire_every;
            let is_due = last.is_none_or(|pass| pass.retention != retention)
                || self.is_due(last.map(|pass| pass.at), every)
                || self.is_behind_with(id, &marked);
            if !is_due {
                continue;
            }
            match self.expire_partition(group, id, retention) {
                Err(Stop::Closed) => return Err(Stop::Closed),
                result => held = held.and(result),
            }
        }
        held
    }

    fn expire_partition(&mut self, group: u32, id: u64, retention: Retention) -> Result<(), Stop> {
        if retention.versions != Keep::Forever {
            self.move_cut(id, retention)?;
        }
        let name = self.partitions[&id].name.clone();
        let ask = Sweep::Rebase {
            partition_id: id,
            name,
        };
        let Sweep::Rebased { marked, dropped } = self.ask_marker(id, ask)? else {
            return Err(self.no_answer(id));
        };
        self.note_dropped(group, id, &marked, dropped);
        self.marked.insert(id, Ok(marked));
        let at = self.endpoint.now();
        let state = self.groups.get_mut(&group).expect("read by the look");
        state.partitions.entry(id).or_default().pass = Some(LastPass { retention, at });
        Ok(())
    }

    /// Notes how far the allocations reach that the partition's marker has just stopped
    /// counting: up to `highest`, if there are any. It is now at `marked`.
    ///
    /// That is of use only if everything dropped since the last count is covered. The marker
    /// may have gone further on before, by itself or before a stop. How far that reached is not
    /// known, so nothing is noted then, and all blocks are counted again.
    fn note_dropped(&mut self, group: u32, id: u64, marked: &Marked, highest: Option<u128>) {
        let before = match self.marked.get(&id) {
            Some(Ok(before)) => Some(oldest_of(before)),
            _ => None,
        };
        let counted = self.groups[&group].partitions.get(&id);
        let counted = counted.map_or((0, 0), |of| of.counted);
        let known = match self.dropped.remove(&id) {
            _ if before == Some(counted) => Some(0),
            dropped => dropped
                .filter(|d| before == Some(d.left))
                .map(|d| d.highest),
        };
        if let Some(known) = known {
            let dropped = Dropped {
                highest: highest.map_or(known, |id| id.max(known)),
                left: oldest_of(marked),
            };
            self.dropped.insert(id, dropped);
        }
    }

    /// Whether another sweeper has moved the partition's cut or dropped a snapshot of it, and
    /// its marker still counts what is gone.
    pub(super) fn is_behind_with(&self, id: u64, marked: &Marked) -> bool {
        let listed = self.partitions[&id].snapshots;
        marked.cut > marked.base || marked.snapshots.is_behind(listed)
    }

    /// Moves the partition's cut to where `retention` puts it, and waits until its log holds
    /// that.
    fn move_cut(&mut self, id: u64, retention: Retention) -> Result<(), Stop> {
        let (picked, added, drop_before) = self.pick_cut(id, retention)?;
        let is_there = |c: &Self| matches!(c.marked.get(&id), Some(Ok(m)) if m.cut >= picked.cut);
        let SnapshotSpan { count, oldest, .. } = self.partitions[&id].snapshots;
        if is_there(self) && (count == 0 || oldest >= drop_before) {
            return Ok(());
        }
        let ask = Message::MoveCut {
            partition_id: id,
            cut: picked.cut,
            retention,
            added,
            drop_before,
        };
        match self.ask(self.setup.lookup, &ask)? {
            Message::CutTaken { taken: true } => {}
            // It is due again at the next look, with the retention it has then.
            Message::CutTaken { taken: false } => return Ok(()),
            _ => return Err(Stop::Held(self.of(id, "its cut cannot be moved"))),
        }
        let until = self.endpoint.now().after(LINE_WAIT);
        while !is_there(self) {
            if self.endpoint.now() >= until {
                return Err(Stop::Held(
                    self.of(id, "its log has not got the new cut yet"),
                ));
            }
            self.pause(LINE_LOOK)?;
            self.mark(id)?;
        }
        Ok(())
    }

    /// Where the cut falls, the snapshots to add, and the index before which snapshots go.
    fn pick_cut(
        &mut self,
        id: u64,
        retention: Retention,
    ) -> Result<(Picked, Vec<KeptSnapshot>, u64), Stop> {
        let ask = Sweep::PickCut {
            partition_id: id,
            name: self.partitions[&id].name.clone(),
            retention,
        };
        match self.ask_marker(id, ask)? {
            Sweep::Picked {
                picked,
                added,
                drop_before,
            } => Ok((picked, added, drop_before)),
            _ => Err(self.no_answer(id)),
        }
    }

    /// What the partition `name`, or every partition, would keep with `change` made to its
    /// retention. All versions are looked at first.
    pub(super) fn try_retention(
        &mut self,
        name: Option<&str>,
        change: &RetentionChange,
    ) -> Result<Vec<PartitionRetention>, Stop> {
        self.list_partitions()?;
        self.mark_all()?;
        let named = self
            .partitions
            .values()
            .filter(|p| name.is_none_or(|n| p.name == n));
        let partitions: Vec<_> = named.cloned().collect();
        let mut retentions = Vec::new();
        for p in partitions {
            if let Some(Err(why)) = self.marked.get(&p.partition_id) {
                return Err(Stop::Held(why.clone()));
            }
            let retention = change.of(p.retention);
            retentions.push(PartitionRetention {
                picked: self.pick_cut(p.partition_id, retention)?.0,
                name: p.name,
                retention,
            });
        }
        Ok(retentions)
    }
}
