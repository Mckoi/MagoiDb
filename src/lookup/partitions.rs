//! Partitions, as the lookup service keeps them: the table of partitions, their
//! creation, and the epochs and appointments that name each one's primary.
//!
//! An epoch goes through these steps (section 9 of the partition plan):
//!
//! 1. **Start.** The partition's next epoch is journaled, above every promise a member
//!    has reported. If the journal lost records, an epoch may be started again: the
//!    votes of step 2 keep it from getting a second primary.
//! 2. **Promise.** Every member is sent `Promise`, with a new stamp as its request id,
//!    and answers with its own promise, whether that request got its vote, and its
//!    log's last epoch and length. An answer counts only if it echoes the stamp and is
//!    the member's vote. A member votes once in each epoch, and one that has voted in
//!    the epoch already may have voted in an election lost from the journal: the epoch
//!    starts again above it.
//! 3. **Choose.** Once every member has answered, or `retry_interval` has passed with
//!    a majority, the member with the most advanced log is chosen: the highest last
//!    epoch, then the longest log, then the previous primary, then the member that is
//!    primary for the fewest partitions, then the lowest address. So partitions with
//!    the same members spread their primaries over them. The appointment is
//!    journaled.
//! 4. **Appoint.** Every member is sent `Appoint`, again every `retry_interval` until
//!    each has answered.
//!
//! A new epoch starts when a partition is created, when its primary has been silent
//! for `heartbeat_timeout`, and when its primary registers again without being
//! primary, which means it restarted. An epoch with no appointment when the service
//! starts is abandoned for a new one.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use super::journal::Record;
use super::{LISTED_AT_ONCE, LookupService};
use crate::service::Outbox;
use crate::wire::sweep::SnapshotSpan;
use crate::wire::{
    HeldPartition, KeptSnapshot, ListedPartition, MOST_SNAPSHOTS, Message, NodeId, PartitionMeta,
    Retention, Time, TreeCaps,
};

/// One partition.
#[derive(Debug)]
pub(super) struct Partition {
    meta: PartitionMeta,
    members: Vec<NodeId>,
    /// The latest epoch started.
    epoch: u64,
    /// The primary appointed in `epoch`, once there is one.
    primary: Option<NodeId>,
    /// The primary of the latest epoch that had one.
    last_primary: Option<NodeId>,
    /// The highest promise a member has reported.
    highest_promise: u64,
    /// Steps 2 and 3 of the current epoch, while they last.
    election: Option<Election>,
    /// Members that have not answered the current `Appoint`.
    unacknowledged: BTreeSet<NodeId>,
    last_appoint: Option<Time>,
    retention: Retention,
    /// The oldest version it keeps, but for its snapshots. The partition's log gets it soon
    /// after it is set here.
    cut: u64,
    /// The versions before the cut that it keeps, in order.
    snapshots: Vec<KeptSnapshot>,
}

#[derive(Debug)]
struct Election {
    /// The request id of every `Promise` of this election. A reply that echoes
    /// another answers a request of another election, or of an earlier run of this
    /// service, and is not counted.
    stamp: u64,
    started: Time,
    last_sent: Time,
    /// Each member's answer: its log's last epoch and length.
    replies: BTreeMap<NodeId, (u64, u64)>,
}

/// A partition as the journal holds it, for tools that read a stopped system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PartitionSummary {
    pub(crate) partition_id: u64,
    pub(crate) meta: PartitionMeta,
    pub(crate) members: Vec<NodeId>,
    /// The latest epoch started.
    pub(crate) epoch: u64,
    /// The primary appointed in it, if one was.
    pub(crate) primary: Option<NodeId>,
}

/// A member's answer to `Promise`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Promised {
    /// The request id it echoes.
    pub stamp: u64,
    /// The epoch asked.
    pub epoch: u64,
    /// The member's own promise.
    pub promise: u64,
    /// Whether this request got the member's vote in `epoch`.
    pub fresh: bool,
    /// Its log's last epoch and length.
    pub last: (u64, u64),
}

/// The partitions and the partition servers.
#[derive(Debug, Default)]
pub(super) struct Partitions {
    table: BTreeMap<u64, Partition>,
    names: BTreeMap<String, u64>,
    next_id: u64,
    /// The retention an administrator set for partitions made later.
    later_retention: Option<Retention>,
    /// Each registered partition server and when it was last heard from.
    servers: BTreeMap<NodeId, Time>,
    /// The partition servers seen as lost at the last check.
    lost: BTreeSet<NodeId>,
    /// Where in the list of live partition servers the next partition's members start.
    cursor: usize,
}

impl Partitions {
    pub(super) fn new() -> Self {
        Self {
            next_id: 1,
            ..Self::default()
        }
    }

    /// Applies a journal record.
    pub(super) fn replay(&mut self, record: &Record) {
        match record {
            Record::PartitionCreated {
                partition_id,
                meta,
                members,
                retention,
            } => {
                self.names.insert(meta.name.clone(), *partition_id);
                self.table.insert(
                    *partition_id,
                    Partition {
                        meta: meta.clone(),
                        members: members.clone(),
                        epoch: 0,
                        primary: None,
                        last_primary: None,
                        highest_promise: 0,
                        election: None,
                        unacknowledged: BTreeSet::new(),
                        last_appoint: None,
                        retention: *retention,
                        cut: 0,
                        snapshots: Vec::new(),
                    },
                );
                self.next_id = self.next_id.max(partition_id + 1);
            }
            Record::RetentionSet {
                partition_id: None,
                retention,
            } => self.later_retention = Some(*retention),
            Record::RetentionSet {
                partition_id: Some(id),
                retention,
            } => {
                if let Some(p) = self.table.get_mut(id) {
                    p.retention = *retention;
                }
            }
            Record::CutMoved {
                partition_id,
                cut,
                added,
                drop_before,
            } => {
                if let Some(p) = self.table.get_mut(partition_id) {
                    p.cut = p.cut.max(*cut);
                    p.snapshots.extend(added);
                    p.snapshots.retain(|s| s.index >= *drop_before);
                    // The sweeper keeps to the limit, but two of them may add at once.
                    let most = p.snapshots.len().saturating_sub(MOST_SNAPSHOTS as usize);
                    p.snapshots.drain(..most);
                }
            }
            Record::EpochStarted {
                partition_id,
                epoch,
            } => {
                if let Some(p) = self.table.get_mut(partition_id) {
                    p.epoch = p.epoch.max(*epoch);
                    p.primary = None;
                    p.unacknowledged.clear();
                }
            }
            Record::PrimaryAppointed {
                partition_id,
                epoch,
                primary,
            } => {
                if let Some(p) = self.table.get_mut(partition_id)
                    && p.epoch == *epoch
                {
                    p.primary = Some(*primary);
                    p.last_primary = Some(*primary);
                }
            }
            Record::PartitionMembers {
                partition_id,
                members,
            } => {
                if let Some(p) = self.table.get_mut(partition_id) {
                    p.members = members.clone();
                    // A primary that is no longer a member is no primary.
                    if p.primary.is_some_and(|m| !members.contains(&m)) {
                        p.primary = None;
                    }
                    p.unacknowledged.retain(|m| members.contains(m));
                }
            }
            _ => {}
        }
    }

    /// Every partition, in order, for tools that read a stopped system.
    pub(super) fn summaries(&self) -> Vec<PartitionSummary> {
        self.table
            .iter()
            .map(|(&partition_id, p)| PartitionSummary {
                partition_id,
                meta: p.meta.clone(),
                members: p.members.clone(),
                epoch: p.epoch,
                primary: p.primary,
            })
            .collect()
    }

    /// Whether any partition is in `group`.
    pub(super) fn has_group(&self, group: u32) -> bool {
        self.table.values().any(|p| p.meta.group == group)
    }

    /// The partitions with an id above `after`, as many as one reply lists.
    pub(super) fn list(&self, after: u64) -> Message {
        let mut rest = self.table.range(after.saturating_add(1)..);
        let partitions: Vec<ListedPartition> = (rest.by_ref().take(LISTED_AT_ONCE))
            .map(|(&partition_id, p)| ListedPartition {
                partition_id,
                group: p.meta.group,
                name: p.meta.name.clone(),
                retention: p.retention,
                snapshots: SnapshotSpan::of(&p.snapshots),
            })
            .collect();
        Message::PartitionList {
            partitions,
            done: rest.next().is_none(),
        }
    }

    pub(super) fn id_of(&self, name: &str) -> Option<u64> {
        self.names.get(name).copied()
    }

    pub(super) fn has(&self, partition_id: u64) -> bool {
        self.table.contains_key(&partition_id)
    }

    /// The retention of a partition there is.
    pub(super) fn retention(&self, partition_id: u64) -> Retention {
        self.table[&partition_id].retention
    }

    /// The last cut taken for a partition there is.
    pub(super) fn cut(&self, partition_id: u64) -> u64 {
        self.table[&partition_id].cut
    }

    /// The snapshots of a partition there is, in order.
    pub(super) fn snapshots(&self, partition_id: u64) -> &[KeptSnapshot] {
        &self.table[&partition_id].snapshots
    }

    /// The retention an administrator set for partitions made later, if one did.
    pub(super) fn later_retention(&self) -> Option<Retention> {
        self.later_retention
    }

    /// The partitions of `group`.
    pub(super) fn of_group(&self, group: u32) -> impl Iterator<Item = u64> + '_ {
        (self.table.iter()).filter_map(move |(&id, p)| (p.meta.group == group).then_some(id))
    }

    /// Each partition that has a primary: its id, group and epoch, and the primary.
    pub(super) fn primaries(&self) -> impl Iterator<Item = (u64, u32, u64, NodeId)> + '_ {
        (self.table.iter()).filter_map(|(&id, p)| Some((id, p.meta.group, p.epoch, p.primary?)))
    }

    /// The group a new partition goes to: the one of `1..=groups` with the fewest
    /// partitions, or the first of those if several have as few.
    fn emptiest_group(&self, groups: u32) -> u32 {
        let mut sizes: BTreeMap<u32, usize> = BTreeMap::new();
        for p in self.table.values() {
            *sizes.entry(p.meta.group).or_default() += 1;
        }
        (1..=groups)
            .min_by_key(|group| sizes.get(group).copied().unwrap_or(0))
            .expect("at least one group")
    }

    /// Whether `server` is a known partition server.
    pub(super) fn knows(&self, server: NodeId) -> bool {
        self.servers.contains_key(&server)
    }

    /// Notes a heartbeat. False if the server must register again: it is unknown, or
    /// it was seen as lost.
    pub(super) fn heartbeat(&mut self, server: NodeId, now: Time) -> bool {
        match self.servers.get_mut(&server) {
            Some(last) if !self.lost.contains(&server) => {
                *last = now;
                true
            }
            _ => false,
        }
    }

    /// The stamp of the partition's election, while there is one.
    #[cfg(test)]
    pub(super) fn election_stamp(&self, partition_id: u64) -> Option<u64> {
        self.table[&partition_id].election.as_ref().map(|e| e.stamp)
    }

    /// A partition's primary, epoch and members, for tests and tools.
    pub(super) fn describe(&self, name: &str) -> Option<(u64, u64, Option<NodeId>, Vec<NodeId>)> {
        let id = *self.names.get(name)?;
        let p = &self.table[&id];
        Some((id, p.epoch, p.primary, p.members.clone()))
    }
}

/// The fewest members that make a majority of `n`.
pub(crate) fn majority(n: usize) -> usize {
    n / 2 + 1
}

impl LookupService {
    /// The partition servers heard from within `heartbeat_timeout` of `now`.
    pub(super) fn live_partition_servers(&self, now: Time) -> Vec<NodeId> {
        self.partitions
            .servers
            .iter()
            .filter(|(_, last)| now <= last.after(self.config.heartbeat_timeout))
            .map(|(&id, _)| id)
            .collect()
    }

    fn partition_server_lost(&self, server: NodeId, now: Time) -> bool {
        let last = self
            .partitions
            .servers
            .get(&server)
            .copied()
            .or(self.started)
            .unwrap_or(now);
        now > last.after(self.config.heartbeat_timeout)
    }

    /// Creates a partition, or finds the one of that name.
    pub(super) fn create_partition(
        &mut self,
        name: &str,
        kind: &str,
        caps: TreeCaps,
        now: Time,
        out: &mut Outbox,
    ) -> Option<Message> {
        if let Some(&id) = self.partitions.names.get(name) {
            let meta = &self.partitions.table[&id].meta;
            return Some(if meta.kind == kind && meta.caps == caps {
                Message::PartitionCreated { partition_id: id }
            } else {
                Message::PartitionExists
            });
        }
        let live = self.live_partition_servers(now);
        let n = self.config.partition_replication;
        if live.len() < n {
            return Some(Message::NoServers);
        }
        let start = self.partitions.cursor % live.len();
        let members: Vec<NodeId> = (0..n).map(|i| live[(start + i) % live.len()]).collect();
        let partition_id = self.partitions.next_id;
        let group = self.partitions.emptiest_group(self.config.groups);
        let record = Record::PartitionCreated {
            partition_id,
            meta: PartitionMeta {
                name: name.to_string(),
                kind: kind.to_string(),
                caps,
                group,
                line: self.lines.of(group),
            },
            members,
            retention: self.later_retention(),
        };
        self.record(record).ok()?;
        self.partitions.cursor += 1;
        // The partition exists once journaled. If its first epoch cannot be started
        // now, the next tick starts one.
        let _ = self.start_epoch(partition_id, now, out);
        Some(Message::PartitionCreated { partition_id })
    }

    pub(super) fn locate_partition(&self, name: &str) -> Message {
        let Some(&id) = self.partitions.names.get(name) else {
            return Message::NotFound;
        };
        let p = &self.partitions.table[&id];
        Message::PartitionLocated {
            partition_id: id,
            kind: p.meta.kind.clone(),
            caps: p.meta.caps,
            group: p.meta.group,
            epoch: p.epoch,
            primary: p.primary,
            members: p.members.clone(),
        }
    }

    /// Starts the partition's next epoch and sends `Promise` to every member.
    fn start_epoch(&mut self, partition_id: u64, now: Time, out: &mut Outbox) -> io::Result<()> {
        let p = &self.partitions.table[&partition_id];
        let epoch = p.epoch.max(p.highest_promise) + 1;
        self.record(Record::EpochStarted {
            partition_id,
            epoch,
        })?;
        let stamp = self.stamp(now);
        let p = self
            .partitions
            .table
            .get_mut(&partition_id)
            .expect("checked above");
        p.election = Some(Election {
            stamp,
            started: now,
            last_sent: now,
            replies: BTreeMap::new(),
        });
        for &member in &p.members {
            out.send(
                member,
                stamp,
                Message::Promise {
                    partition_id,
                    epoch,
                    meta: p.meta.clone(),
                },
            );
        }
        Ok(())
    }

    /// A member's answer to `Promise`. It counts only if it answers this election's
    /// own request and is the member's vote. A member that has voted in the epoch
    /// already may have voted in an election this service lost from its journal, and
    /// two elections in one epoch could otherwise each count a majority: the epoch
    /// starts again above it, as it does above a later promise.
    pub(super) fn on_promised(
        &mut self,
        from: NodeId,
        partition_id: u64,
        reply: Promised,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(p) = self.partitions.table.get_mut(&partition_id) else {
            return;
        };
        if !p.members.contains(&from) {
            return;
        }
        p.highest_promise = p.highest_promise.max(reply.promise);
        let Some(election) = &mut p.election else {
            return;
        };
        if reply.epoch != p.epoch || reply.stamp != election.stamp {
            return;
        }
        // A member that has promised a later epoch will not follow this one's primary.
        if reply.promise > reply.epoch {
            let _ = self.start_epoch(partition_id, now, out);
            return;
        }
        // A repeat: this member's vote is counted already.
        if election.replies.contains_key(&from) {
            return;
        }
        if !reply.fresh {
            // Also when this election's own answer was lost and a resent `Promise` was
            // answered instead: that costs an epoch, never a second primary.
            let _ = self.start_epoch(partition_id, now, out);
            return;
        }
        election.replies.insert(from, reply.last);
        self.try_choose(partition_id, now, out);
    }

    /// Chooses the primary once enough members have answered.
    fn try_choose(&mut self, partition_id: u64, now: Time, out: &mut Outbox) {
        let retry = self.config.retry_interval;
        let p = &self.partitions.table[&partition_id];
        let Some(election) = &p.election else {
            return;
        };
        let all = election.replies.len() == p.members.len();
        let enough = election.replies.len() >= majority(p.members.len())
            && now >= election.started.after(retry);
        if !all && !enough {
            return;
        }
        let previous = p.last_primary;
        // How many partitions each member is primary for now.
        let primary_for = |member: NodeId| {
            self.partitions
                .table
                .values()
                .filter(|other| other.primary == Some(member))
                .count()
        };
        let (&primary, _) = election
            .replies
            .iter()
            .max_by_key(|&(&member, &(last_epoch, length))| {
                (
                    last_epoch,
                    length,
                    Some(member) == previous,
                    std::cmp::Reverse(primary_for(member)),
                    std::cmp::Reverse(member),
                )
            })
            .expect("a majority is at least one");
        let epoch = p.epoch;
        if self
            .record(Record::PrimaryAppointed {
                partition_id,
                epoch,
                primary,
            })
            .is_err()
        {
            return;
        }
        let p = self
            .partitions
            .table
            .get_mut(&partition_id)
            .expect("checked above");
        p.election = None;
        p.unacknowledged = p.members.iter().copied().collect();
        p.last_appoint = Some(now);
        let members = p.unacknowledged.clone();
        for member in members {
            self.send_appoint(partition_id, member, out);
        }
    }

    fn send_appoint(&self, partition_id: u64, member: NodeId, out: &mut Outbox) {
        let p = &self.partitions.table[&partition_id];
        let Some(primary) = p.primary else {
            return;
        };
        out.send(
            member,
            p.epoch,
            Message::Appoint {
                partition_id,
                epoch: p.epoch,
                primary,
                members: p.members.clone(),
                meta: p.meta.clone(),
            },
        );
    }

    pub(super) fn on_appointed(&mut self, from: NodeId, partition_id: u64, epoch: u64) {
        if let Some(p) = self.partitions.table.get_mut(&partition_id)
            && p.epoch == epoch
            && p.primary.is_some()
        {
            p.unacknowledged.remove(&from);
        }
    }

    /// Records a partition server and compares what it holds with the table. A primary
    /// that registers without being primary has restarted, and its partition gets a
    /// new epoch. Every member is sent the current appointment of each of its
    /// partitions.
    pub(super) fn register_partition_server(
        &mut self,
        server: NodeId,
        held: &[HeldPartition],
        now: Time,
        out: &mut Outbox,
        reply_to: (NodeId, u64),
    ) {
        self.partitions.servers.insert(server, now);
        self.partitions.lost.remove(&server);
        let held: BTreeMap<u64, HeldPartition> =
            held.iter().map(|h| (h.partition_id, *h)).collect();
        let mine: Vec<u64> = self
            .partitions
            .table
            .iter()
            .filter(|(_, p)| p.members.contains(&server))
            .map(|(&id, _)| id)
            .collect();
        let mut restart = Vec::new();
        for &id in &mine {
            let p = self.partitions.table.get_mut(&id).expect("listed above");
            let report = held.get(&id);
            if let Some(h) = report {
                p.highest_promise = p.highest_promise.max(h.promise);
            }
            let still_primary = report.is_some_and(|h| h.primary && h.promise == p.epoch);
            let above = report.is_some_and(|h| h.promise > p.epoch);
            if (p.primary == Some(server) && !still_primary) || (above && p.primary.is_some()) {
                restart.push(id);
            }
        }
        out.send(reply_to.0, reply_to.1, Message::PartitionServerRegistered);
        for id in mine {
            if restart.contains(&id) {
                let _ = self.start_epoch(id, now, out);
            } else if self.partitions.table[&id].primary.is_some() {
                let p = self.partitions.table.get_mut(&id).expect("listed above");
                p.unacknowledged.insert(server);
                self.send_appoint(id, server, out);
            }
        }
    }

    /// Notices lost primaries, resends `Promise` and `Appoint`, and starts the epochs
    /// that are due.
    pub(super) fn drive_partitions(&mut self, now: Time, out: &mut Outbox) {
        let lost: BTreeSet<NodeId> = self
            .partitions
            .servers
            .keys()
            .copied()
            .filter(|&s| self.partition_server_lost(s, now))
            .collect();
        self.partitions.lost = lost;
        let retry = self.config.retry_interval;
        let ids: Vec<u64> = self.partitions.table.keys().copied().collect();
        for id in ids {
            let p = &self.partitions.table[&id];
            match (&p.election, p.primary) {
                (Some(election), _) => {
                    if now >= election.last_sent.after(retry) {
                        let epoch = p.epoch;
                        let stamp = election.stamp;
                        let waiting: Vec<NodeId> = p
                            .members
                            .iter()
                            .copied()
                            .filter(|m| !election.replies.contains_key(m))
                            .collect();
                        for member in waiting {
                            out.send(
                                member,
                                stamp,
                                Message::Promise {
                                    partition_id: id,
                                    epoch,
                                    meta: p.meta.clone(),
                                },
                            );
                        }
                        let p = self.partitions.table.get_mut(&id).expect("listed");
                        if let Some(election) = &mut p.election {
                            election.last_sent = now;
                        }
                    }
                    self.try_choose(id, now, out);
                }
                (None, Some(primary)) => {
                    let lost = self.partition_server_lost(primary, now)
                        || self.partitions.lost.contains(&primary);
                    if lost {
                        let _ = self.start_epoch(id, now, out);
                    } else if !p.unacknowledged.is_empty()
                        && p.last_appoint.is_none_or(|t| now >= t.after(retry))
                    {
                        let members: Vec<NodeId> = p.unacknowledged.iter().copied().collect();
                        let p = self.partitions.table.get_mut(&id).expect("listed");
                        p.last_appoint = Some(now);
                        for member in members {
                            self.send_appoint(id, member, out);
                        }
                    }
                }
                // An epoch with no appointment and no election: one this service
                // started before it restarted. It is abandoned for a new one.
                (None, None) => {
                    let _ = self.start_epoch(id, now, out);
                }
            }
        }
    }
}
