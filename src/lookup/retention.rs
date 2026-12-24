//! How long each partition keeps its old versions, and the gate that every move of a cut
//! passes.
//!
//! Each partition has a [`Retention`], which the journal holds. A partition gets one as it is
//! created: the one that an administrator set for later partitions, or the one of the service's
//! config if none was ever set.
//!
//! A partition's *cut* is the oldest version it keeps. The sweeper works out a new one from
//! the partition's log and its retention, and asks this service to move it. The retention may
//! have been set anew meanwhile, to keep more. So the sweeper names the retention it used, and
//! this service refuses the cut if the partition has another by now.
//!
//! A cut that is taken is journaled, and goes to the partition's primary with the line (see
//! [`line`](super::line)) until the partition's log holds it.
//!
//! # Snapshots
//!
//! The *snapshots* are the versions before the cut that a partition still keeps. Their list is
//! in this service's journal and nowhere else. A cut comes with the snapshots to add, and the
//! two are one record. So when the log holds a cut, the list is complete up to there, and
//! whoever reads the cut first and the list after it misses no snapshot.
//!
//! The sweeper deletes what only dropped versions used, so a version that was dropped must
//! never come back as a snapshot. That holds because one is added only if it lies between the
//! last cut and the new one. Every version from the last cut on is still kept. A second sweeper
//! that is behind may name older ones, and they are left out.

use super::LookupService;
use super::journal::Record;
use crate::wire::{Keep, KeptSnapshot, Message, Retention};

impl LookupService {
    /// Sets the retention of the partition `name`, or that of partitions made later. With
    /// `only_check` it only says whether it could. `None` if the journal cannot record it, so
    /// that the client asks again.
    pub(super) fn set_retention(
        &mut self,
        name: Option<&str>,
        retention: Retention,
        only_check: bool,
    ) -> Option<Message> {
        let partition_id = match name {
            None => None,
            Some(name) => match self.partitions.id_of(name) {
                None => return Some(Message::NotFound),
                id => id,
            },
        };
        let least = self.config.shortest_window;
        if matches!(retention.versions, Keep::For(window) if window < least) {
            let least = Keep::For(least).millis();
            return Some(Message::RetentionTooShort { least });
        }
        let least = self.config.closest_snapshots;
        if retention.snapshots.is_some_and(|s| s.every < least) {
            let least = Keep::For(least).millis();
            return Some(Message::SnapshotsTooClose { least });
        }
        if !only_check {
            let set = Record::RetentionSet {
                partition_id,
                retention,
            };
            self.record(set).ok()?;
        }
        Some(Message::RetentionIs { retention })
    }

    /// The retention of the partition `name`, or that of partitions made later.
    pub(super) fn retention(&self, name: Option<&str>) -> Message {
        let retention = match name {
            None => Some(self.later_retention()),
            Some(name) => (self.partitions.id_of(name)).map(|id| self.partitions.retention(id)),
        };
        retention.map_or(Message::NotFound, |retention| Message::RetentionIs {
            retention,
        })
    }

    /// The retention that a partition made now gets.
    pub(super) fn later_retention(&self) -> Retention {
        (self.partitions.later_retention()).unwrap_or(self.config.retention)
    }

    /// Takes a cut and the snapshots before it, if they were worked out from the retention
    /// that the partition has now. `None` if the journal cannot record it, so that the sweeper
    /// asks again.
    pub(super) fn move_cut(
        &mut self,
        partition_id: u64,
        cut: u64,
        retention: Retention,
        mut added: Vec<KeptSnapshot>,
        drop_before: u64,
    ) -> Option<Message> {
        let taken = self.partitions.has(partition_id)
            && self.partitions.retention(partition_id) == retention;
        if taken {
            let last = self.partitions.cut(partition_id);
            added.retain(|s| (last..cut).contains(&s.index));
            let oldest = self.partitions.snapshots(partition_id).first();
            let is_new = cut > last || oldest.is_some_and(|s| s.index < drop_before);
            if is_new {
                let moved = Record::CutMoved {
                    partition_id,
                    cut,
                    added,
                    drop_before,
                };
                self.record(moved).ok()?;
            }
        }
        Some(Message::CutTaken { taken })
    }

    /// The snapshots of the partition `name`, and the cut they go with.
    pub(super) fn snapshots(&self, name: &str) -> Message {
        let Some(id) = self.partitions.id_of(name) else {
            return Message::NotFound;
        };
        Message::SnapshotsAre {
            cut: self.partitions.cut(id),
            snapshots: self.partitions.snapshots(id).to_vec(),
        }
    }
}
