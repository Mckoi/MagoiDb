//! Replication and failover: `Append` on both sides, promises and appointments, and
//! when an entry is committed.
//!
//! These are the log rules of the Raft protocol, with the vote replaced by the lookup
//! service's choice. An entry is fixed by its index and epoch, since one epoch has one
//! primary, so a repeated or reordered `Append` changes nothing. An entry is committed
//! once a majority of the members hold it, counting the primary, and it is an entry of
//! the current epoch or comes before one that is committed. A new primary therefore
//! begins its epoch with a no-op entry, and answers `NotReady` until that is committed.

use std::collections::{BTreeMap, HashMap, VecDeque};

use super::log::Log;
use super::{Commit, Current, PartitionServer, WorkerHost, split_commit_id};
use crate::lookup::majority;
use crate::service::Outbox;
use crate::wire::{CommitRejection, LogEntry, Message, NodeId, PartitionMeta, Time};

/// What a primary keeps, in memory only.
#[derive(Debug)]
pub(super) struct Primary {
    pub(super) epoch: u64,
    members: Vec<NodeId>,
    /// Entries `1..=commit` are committed.
    pub(super) commit: u64,
    /// The index of this epoch's no-op entry.
    noop: u64,
    took_over: Time,
    replicas: BTreeMap<NodeId, Follower>,
    pub(super) worker: Option<NodeId>,
    pub(super) queue: VecDeque<Commit>,
    pub(super) current: Option<Current>,
    /// The index of each committed entry that carries a commit id.
    pub(super) committed_ids: HashMap<u64, u64>,
    /// For each client, the last seq given a final answer, and that answer. Every
    /// committed entry counts as its commit's answer, also one an earlier primary added,
    /// so a new primary knows each client's latest commit in the log.
    pub(super) answers: HashMap<u32, (u32, Message)>,
    /// For each client, the highest seq queued here. With `answers` it is the seq below
    /// which a commit is superseded, also when the later commit was dropped without a
    /// final answer (`Unavailable`).
    pub(super) queued: HashMap<u32, u32>,
    /// Each committed entry whose root differs from the one before it, with the time
    /// it was committed. Entries from before this primary took over count as committed
    /// when it did.
    changes: Vec<(u64, Time)>,
    pub(super) next_job: u64,
}

/// What the primary knows of one replica.
#[derive(Debug)]
struct Follower {
    /// The next index to send.
    next: u64,
    /// The replica's log matches this one for this many entries.
    matched: u64,
    last_sent: Option<Time>,
}

impl Primary {
    /// Whether the no-op entry is committed, so the primary can answer clients.
    pub(super) fn is_ready(&self) -> bool {
        self.commit >= self.noop
    }

    /// The commit with this id, if it is queued, being evaluated, or appended and not
    /// yet committed.
    pub(super) fn find_waiting(&mut self, commit_id: u64) -> Option<&mut Commit> {
        let current = self.current.as_mut().map(|c| match c {
            Current::Evaluating { commit, .. } | Current::Appended { commit, .. } => commit,
        });
        current
            .into_iter()
            .chain(self.queue.iter_mut())
            .find(|c| c.commit_id == commit_id)
    }

    /// The highest seq of `client_id` this primary has given a final answer for or
    /// queued.
    pub(super) fn latest_seq(&self, client_id: u32) -> Option<u32> {
        let answered = self.answers.get(&client_id).map(|&(seq, _)| seq);
        answered.max(self.queued.get(&client_id).copied())
    }

    /// Answers `commit` with `reason` and the current head. A final answer is kept, to
    /// be sent again for a repeated request.
    pub(super) fn reject(
        &mut self,
        log: &Log,
        commit: &Commit,
        reason: CommitRejection,
        out: &mut Outbox,
    ) {
        let retryable = reason.is_retryable();
        let reply = Message::CommitRejected {
            reason,
            head_index: self.commit,
            head_root: log.root_at(self.commit),
        };
        if !retryable {
            self.keep_answer(commit.commit_id, &reply);
        }
        out.send(commit.client, commit.request_id, reply);
    }

    fn keep_answer(&mut self, commit_id: u64, answer: &Message) {
        let (client_id, seq) = split_commit_id(commit_id);
        match self.answers.get(&client_id) {
            Some((answered, _)) if *answered > seq => {}
            _ => {
                self.answers.insert(client_id, (seq, answer.clone()));
            }
        }
    }

    /// How long ago the entry at `base` stopped being the head: since the first
    /// committed entry after it with another root was committed. `None` while it is
    /// still the head.
    pub(super) fn base_age(&self, base: u64, now: Time) -> Option<std::time::Duration> {
        let i = self.changes.partition_point(|&(index, _)| index <= base);
        self.changes.get(i).map(|&(_, at)| now.since(at))
    }

    /// The `Evaluate` for `commit`, against the head, with the roots of the entries
    /// between its base and the head, up to `max_between` of them.
    pub(super) fn evaluate_message(
        &self,
        log: &Log,
        commit: &Commit,
        job: u64,
        max_between: usize,
    ) -> Message {
        Message::Evaluate {
            job,
            base_index: commit.base_index,
            base_root: commit.base_root,
            head_index: self.commit,
            head_root: log.root_at(self.commit),
            proposal: commit.root,
            between: roots_between(log, commit.base_index, self.commit, max_between),
        }
    }

    /// The `Append` to send `replica`: up to `batch` entries from its next index.
    fn append_for(&self, log: &Log, partition_id: u64, replica: NodeId, batch: usize) -> Message {
        let follower = &self.replicas[&replica];
        let from = follower.next.clamp(1, log.len() + 1);
        let start = (from - 1) as usize;
        let end = (start + batch).min(log.entries().len());
        Message::Append {
            partition_id,
            epoch: self.epoch,
            from,
            previous_epoch: log
                .epoch_at(from - 1)
                .expect("from is at most the length plus one"),
            entries: log.entries()[start..end].to_vec(),
        }
    }
}

/// The root of each entry after `base` and before `head`, oldest first, leaving out an
/// entry whose root is the root before it; `None` if there are more than `limit`.
pub(super) fn roots_between(
    log: &Log,
    base: u64,
    head: u64,
    limit: usize,
) -> Option<Vec<Option<u128>>> {
    let mut roots = Vec::new();
    for index in base.saturating_add(1)..head {
        let root = log.root_at(index);
        if root == log.root_at(index - 1) {
            continue;
        }
        if roots.len() == limit {
            return None;
        }
        roots.push(root);
    }
    Some(roots)
}

impl<H: WorkerHost> PartitionServer<H> {
    /// Step 2 of an epoch, at a member: records the promise, creating the partition if
    /// it is new here, and answers with its promise, whether this request got its vote,
    /// and its log's last epoch and length.
    pub(super) fn on_promise(
        &mut self,
        partition_id: u64,
        epoch: u64,
        meta: &PartitionMeta,
        out: &mut Outbox,
    ) -> Option<Message> {
        let p = self.partition_or_create(partition_id, meta)?;
        let fresh = p.log.vote(epoch).ok()?;
        let reply = Message::Promised {
            partition_id,
            epoch,
            promise: p.log.promise(),
            fresh,
            last_epoch: p.log.last_epoch(),
            length: p.log.len(),
        };
        self.step_down_if_replaced(partition_id, out);
        Some(reply)
    }

    /// Step 4 of an epoch. Returns whether to answer `Appointed`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_appoint(
        &mut self,
        partition_id: u64,
        epoch: u64,
        primary: NodeId,
        members: Vec<NodeId>,
        meta: &PartitionMeta,
        now: Time,
        out: &mut Outbox,
    ) -> bool {
        let Some(p) = self.partition_or_create(partition_id, meta) else {
            return false;
        };
        if epoch < p.log.promise() {
            return false;
        }
        if p.log.set_promise(epoch).is_err() {
            return false;
        }
        let promised_here = epoch > p.promised_before;
        let already = p.primary.as_ref().is_some_and(|p| p.epoch == epoch);
        self.step_down_if_replaced(partition_id, out);
        if primary != self.me || already {
            return true;
        }
        if !promised_here {
            // Named primary in an epoch promised before this server restarted: it
            // cannot take it. Registering again tells the lookup service so, and it
            // starts another epoch.
            self.registered = false;
            self.last_register = None;
            return false;
        }
        self.take_over(partition_id, epoch, members, now, out)
    }

    /// Step 5 of an epoch: appends the no-op entry, starts the worker and begins
    /// sending `Append`. Returns whether it took over.
    fn take_over(
        &mut self,
        partition_id: u64,
        epoch: u64,
        members: Vec<NodeId>,
        now: Time,
        out: &mut Outbox,
    ) -> bool {
        let me = self.me;
        let p = self
            .partitions
            .get_mut(&partition_id)
            .expect("created above");
        let noop = LogEntry {
            index: p.log.len() + 1,
            epoch,
            commit_id: 0,
            root: p.log.last_root(),
        };
        if p.log.append(&[noop]).is_err() {
            return false;
        }
        let replicas = members
            .iter()
            .filter(|&&m| m != me)
            .map(|&m| {
                let follower = Follower {
                    next: noop.index,
                    matched: 0,
                    last_sent: None,
                };
                (m, follower)
            })
            .collect();
        let meta = p.log.meta().clone();
        let worker = self.start_worker(&meta);
        let p = self
            .partitions
            .get_mut(&partition_id)
            .expect("created above");
        p.primary = Some(Primary {
            epoch,
            members,
            commit: 0,
            noop: noop.index,
            took_over: now,
            replicas,
            worker: Some(worker),
            queue: VecDeque::new(),
            current: None,
            committed_ids: HashMap::new(),
            answers: HashMap::new(),
            queued: HashMap::new(),
            changes: Vec::new(),
            next_job: 0,
        });
        self.drive_replicas(partition_id, now, out);
        self.advance_commit(partition_id, now, out);
        true
    }

    /// Steps down if this server is primary in an epoch older than its promise.
    fn step_down_if_replaced(&mut self, partition_id: u64, out: &mut Outbox) {
        let replaced = self.partitions.get(&partition_id).is_some_and(|p| {
            p.primary
                .as_ref()
                .is_some_and(|primary| primary.epoch < p.log.promise())
        });
        if replaced {
            self.step_down(partition_id, out);
        }
    }

    /// A replica's handling of an `Append`.
    pub(super) fn on_append(
        &mut self,
        partition_id: u64,
        epoch: u64,
        from: u64,
        previous_epoch: u64,
        entries: &[LogEntry],
        out: &mut Outbox,
    ) -> Option<Message> {
        let p = self.partitions.get_mut(&partition_id)?;
        // 1. From a primary that has been replaced.
        if epoch < p.log.promise() {
            return Some(Message::Stale {
                partition_id,
                promise: p.log.promise(),
            });
        }
        // 2. From a later epoch: promised first.
        p.log.set_promise(epoch).ok()?;
        if p.primary
            .as_ref()
            .is_some_and(|primary| primary.epoch == epoch)
        {
            // Two primaries in one epoch cannot happen: ignore it.
            return None;
        }
        self.step_down_if_replaced(partition_id, out);
        let p = self
            .partitions
            .get_mut(&partition_id)
            .expect("checked above");
        // 3. The entry before `from` must be the primary's.
        if p.log.epoch_at(from - 1) != Some(previous_epoch) {
            return Some(Message::Mismatch {
                partition_id,
                epoch,
                length: p.log.len(),
            });
        }
        // 4. Entries it holds in another epoch go, with everything after them, and
        // entries it lacks are appended.
        let first_new = entries
            .iter()
            .position(|e| p.log.epoch_at(e.index) != Some(e.epoch));
        if let Some(k) = first_new {
            let keep = entries[k].index - 1;
            // 5. Written now, and synced at the sync point before the answer leaves.
            p.log.replace_from(keep, &entries[k..]).ok()?;
        }
        Some(Message::Appended {
            partition_id,
            epoch,
            length: from - 1 + entries.len() as u64,
        })
    }

    /// The primary's handling of `Appended`.
    pub(super) fn on_appended(
        &mut self,
        replica: NodeId,
        partition_id: u64,
        epoch: u64,
        length: u64,
        now: Time,
        out: &mut Outbox,
    ) {
        let batch = self.config.append_batch;
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        if primary.epoch != epoch {
            return;
        }
        let Some(follower) = primary.replicas.get_mut(&replica) else {
            return;
        };
        follower.matched = follower.matched.max(length);
        follower.next = follower.next.max(length + 1);
        // A replica catching up is sent its next piece at once.
        if follower.next <= p.log.len() {
            follower.last_sent = Some(now);
            let append = primary.append_for(&p.log, partition_id, replica, batch);
            out.send(replica, epoch, append);
        }
        self.advance_commit(partition_id, now, out);
    }

    /// The primary's handling of `Mismatch`: back to the replica's length, or one
    /// entry earlier if it is already there.
    pub(super) fn on_mismatch(
        &mut self,
        replica: NodeId,
        partition_id: u64,
        epoch: u64,
        length: u64,
        now: Time,
        out: &mut Outbox,
    ) {
        let batch = self.config.append_batch;
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        if primary.epoch != epoch {
            return;
        }
        let Some(follower) = primary.replicas.get_mut(&replica) else {
            return;
        };
        follower.next = if follower.next > length + 1 {
            length + 1
        } else {
            follower.next.saturating_sub(1)
        }
        .max(follower.matched + 1);
        follower.last_sent = Some(now);
        let append = primary.append_for(&p.log, partition_id, replica, batch);
        out.send(replica, epoch, append);
    }

    /// A replica has promised a later epoch: this primary has been replaced.
    pub(super) fn on_stale(&mut self, partition_id: u64, promise: u64, out: &mut Outbox) {
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        if p.primary
            .as_ref()
            .is_some_and(|primary| primary.epoch < promise)
        {
            let _ = p.log.set_promise(promise);
            self.step_down(partition_id, out);
        }
    }

    /// Sends each replica an `Append` every `retry_interval`, empty if it has
    /// everything. That is the resend for lost frames, and how a replica that has come
    /// back is found and brought up to date.
    pub(super) fn drive_replicas(&mut self, partition_id: u64, now: Time, out: &mut Outbox) {
        let retry = self.config.retry_interval;
        let batch = self.config.append_batch;
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        let due: Vec<NodeId> = primary
            .replicas
            .iter()
            .filter(|(_, f)| f.last_sent.is_none_or(|t| now >= t.after(retry)))
            .map(|(&r, _)| r)
            .collect();
        for replica in due {
            primary
                .replicas
                .get_mut(&replica)
                .expect("listed above")
                .last_sent = Some(now);
            let append = primary.append_for(&p.log, partition_id, replica, batch);
            out.send(replica, primary.epoch, append);
        }
    }

    /// Sends a new last entry to every replica that has the rest.
    pub(super) fn replicate_new_entry(&mut self, partition_id: u64, now: Time, out: &mut Outbox) {
        let batch = self.config.append_batch;
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        let last = p.log.len();
        let ready: Vec<NodeId> = primary
            .replicas
            .iter()
            .filter(|(_, f)| f.next == last)
            .map(|(&r, _)| r)
            .collect();
        for replica in ready {
            primary
                .replicas
                .get_mut(&replica)
                .expect("listed above")
                .last_sent = Some(now);
            let append = primary.append_for(&p.log, partition_id, replica, batch);
            out.send(replica, primary.epoch, append);
        }
    }

    /// Moves the commit point to the highest entry a majority of the members hold, if
    /// that entry is of the current epoch, and answers the commit it reaches.
    pub(super) fn advance_commit(&mut self, partition_id: u64, now: Time, out: &mut Outbox) {
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        let mut held: Vec<u64> = primary
            .replicas
            .values()
            .map(|f| f.matched)
            .chain([p.log.len()])
            .collect();
        held.sort_unstable_by(|a, b| b.cmp(a));
        let needed = majority(primary.members.len().max(held.len()));
        let Some(&candidate) = held.get(needed - 1) else {
            return;
        };
        if candidate <= primary.commit || p.log.epoch_at(candidate) != Some(primary.epoch) {
            return;
        }
        for index in primary.commit + 1..=candidate {
            let entry = *p.log.entry(index).expect("committed entries exist");
            if !entry.is_no_op() {
                primary.committed_ids.insert(entry.commit_id, index);
                let answer = Message::Committed {
                    index,
                    root: entry.root,
                };
                primary.keep_answer(entry.commit_id, &answer);
            }
            if entry.root != p.log.root_at(index - 1) {
                let at = if index <= primary.noop {
                    primary.took_over
                } else {
                    now
                };
                primary.changes.push((index, at));
            }
        }
        primary.commit = candidate;
        if let Some(Current::Appended { index, .. }) = &primary.current
            && *index <= candidate
        {
            let Some(Current::Appended { commit, index }) = primary.current.take() else {
                unreachable!("checked above");
            };
            let reply = Message::Committed {
                index,
                root: p.log.root_at(index),
            };
            primary.keep_answer(commit.commit_id, &reply);
            out.send(commit.client, commit.request_id, reply);
        }
        self.drive_queue(partition_id, now, out);
    }
}
