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
use std::io;
use std::time::Duration;

use super::log::{Log, OLD_PIECE};
use super::{Commit, Current, PartitionServer, WorkerHost, split_commit_id};
use crate::lookup::majority;
use crate::service::Outbox;
use crate::wire::{
    Bounds, CommitRejection, LogEntry, Message, NodeId, PartitionMeta, Time, millis,
};

/// The most entries the searches for commits sent again read in one tick, all of them
/// together (`docs/commit-log-plan.md`, section 5): a million, some 8 ms from the old
/// file. Tests take a few, so that a search of several pieces runs.
pub(super) const SEARCH_PIECE: u64 = if cfg!(test) { 16 } else { 1_000_000 };

/// How many spans `max_base_age` is cut into for the times entries were committed: a
/// base's age can come out up to one span too young.
const SPANS: u64 = 1000;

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
    /// The line and the cut the lookup service has asked for. An entry with them is added
    /// before the next queued commit is evaluated.
    pub(super) asked: Bounds,
    /// Commits whose search of the log goes on in `tick`, each with the next entry it
    /// reads, at most `max_queue` of them. Each counts as waiting meanwhile.
    pub(super) searches: Vec<(Commit, u64)>,
    /// What searches may still read until the next tick, which gives them
    /// `SEARCH_PIECE` again.
    pub(super) search_budget: u64,
    /// Each client heard from in the last one to two `max_base_age`s.
    clients: HashMap<u32, Client>,
    /// When the clients not heard from were last forgotten.
    forgot: Time,
    /// When entries whose roots differ from the ones before them were committed.
    changes: Changes,
    pub(super) next_job: u64,
}

/// What a primary keeps of one client.
#[derive(Debug)]
struct Client {
    /// The highest seq given a final answer or queued here: the seq below which a commit
    /// is superseded, also when the later commit was dropped without a final answer
    /// (`Unavailable`).
    latest: u32,
    /// The last final rejection, with its seq, given again to a commit sent again.
    /// Boxed: few clients have one, and a `Message` is as large as an `Evaluate`.
    rejection: Option<Box<(u32, Message)>>,
    /// When a commit of it last arrived, was queued or was rejected.
    heard: Time,
}

/// When each entry whose root differs from the one before it was committed, for a base's
/// age, in at most about `SPANS` times (`docs/commit-log-plan.md`, section 5). For each
/// span of `max_base_age / SPANS` it keeps the last such entry committed in it, with its
/// time, so that a base's age comes out up to one span too young, never too old. Of those
/// older than `max_base_age` it keeps the last, so that a base before it still reads as
/// too old.
#[derive(Debug)]
struct Changes {
    kept: VecDeque<(u64, Time)>,
    /// The span, in milliseconds.
    span: u64,
    max_age: Duration,
}

impl Changes {
    fn new(max_age: Duration) -> Self {
        Self {
            kept: VecDeque::new(),
            span: (millis(max_age) / SPANS).max(1),
            max_age,
        }
    }

    /// The entry at `index` was committed at `at`, and its root differs from the one
    /// before it. `at` never goes down.
    fn push(&mut self, index: u64, at: Time) {
        match self.kept.back_mut() {
            Some(last) if last.1.0 / self.span == at.0 / self.span => *last = (index, at),
            _ => self.kept.push_back((index, at)),
        }
        // Older than `max_age`, but the last of those.
        while self.kept.len() >= 2 && at.since(self.kept[1].1) > self.max_age {
            self.kept.pop_front();
        }
    }

    /// How long ago the first entry after `base` with another root was committed, as
    /// the kept times tell it.
    fn age(&self, base: u64, now: Time) -> Option<Duration> {
        let i = self.kept.partition_point(|&(index, _)| index <= base);
        self.kept.get(i).map(|&(_, at)| now.since(at))
    }
}

/// What a search of the log for a commit found (`docs/commit-log-plan.md`, section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Searched {
    /// The entry of a commit of its client with its seq, or a later one.
    Found(LogEntry),
    /// Neither, up to the head.
    Nothing,
    /// Read so far, up to the entry before this one.
    Stopped(u64),
}

/// Reads entries `from..=to` of `log`, no more than `budget` of them (none for 0), for
/// an entry of `commit_id`'s client with its seq or a later one. Those moved out are
/// read from the old file a piece at a time.
pub(super) fn search(
    log: &Log,
    commit_id: u64,
    from: u64,
    to: u64,
    budget: u64,
) -> io::Result<Searched> {
    let (client, seq) = split_commit_id(commit_id);
    let matches = |e: &LogEntry| {
        let (c, s) = split_commit_id(e.commit_id);
        !e.is_no_op() && c == client && s >= seq
    };
    if from > to {
        return Ok(Searched::Nothing);
    }
    if budget == 0 {
        return Ok(Searched::Stopped(from));
    }
    let end = to.min(from.saturating_add(budget - 1));
    let mut index = from;
    while index <= end && index <= log.start() {
        let last = end.min(log.start()).min(index + OLD_PIECE - 1);
        if let Some(entry) = log.read_entries(index, last)?.into_iter().find(matches) {
            return Ok(Searched::Found(entry));
        }
        index = last + 1;
    }
    while index <= end {
        let entry = log.entry(index).expect("entries up to the head exist");
        if matches(entry) {
            return Ok(Searched::Found(*entry));
        }
        index += 1;
    }
    Ok(if end < to {
        Searched::Stopped(end + 1)
    } else {
        Searched::Nothing
    })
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

    /// The line and the cut that the last committed entry holds. A block below the line may be
    /// deleted, and so may what only the versions before the cut use.
    pub(super) fn in_force(&self, log: &Log) -> Bounds {
        log.bounds_at(self.commit)
            .expect("the commit point is not before the log's start")
    }

    /// Whether work whose oldest block is `oldest` wrote to a block below the line, so
    /// that no entry may use it.
    pub(super) fn is_expired(&self, log: &Log, oldest: Option<u64>) -> bool {
        oldest.is_some_and(|block_id| block_id < self.in_force(log).line)
    }

    /// Whether the version that `commit` was built on is not kept any more, so that no merge
    /// can read it. One with the head's root is always there.
    pub(super) fn is_base_gone(&self, log: &Log, commit: &Commit) -> bool {
        commit.base_index < self.in_force(log).cut && commit.base_root != log.root_at(self.commit)
    }

    /// The commits waiting: being evaluated or appended and not yet committed, queued,
    /// or searched for in the log.
    fn waiting(&mut self) -> impl Iterator<Item = &mut Commit> {
        let current = self.current.as_mut().and_then(Current::commit_mut);
        current
            .into_iter()
            .chain(self.queue.iter_mut())
            .chain(self.searches.iter_mut().map(|(commit, _)| commit))
    }

    /// The commit with this id, if it is waiting.
    pub(super) fn find_waiting(&mut self, commit_id: u64) -> Option<&mut Commit> {
        self.waiting().find(|c| c.commit_id == commit_id)
    }

    /// How many clients this primary remembers.
    #[cfg(test)]
    pub(super) fn clients_remembered(&self) -> usize {
        self.clients.len()
    }

    /// The highest seq of `client_id` this primary has given a final answer for or
    /// queued, while it remembers the client.
    pub(super) fn latest_seq(&self, client_id: u32) -> Option<u32> {
        self.clients.get(&client_id).map(|c| c.latest)
    }

    /// The final rejection this primary gave `commit_id`, if the client is remembered
    /// and nothing later of it has been answered or queued.
    pub(super) fn rejection_of(&self, commit_id: u64) -> Option<&Message> {
        let (client_id, seq) = split_commit_id(commit_id);
        let client = self.clients.get(&client_id)?;
        match client.rejection.as_deref() {
            Some((rejected, answer)) if *rejected == seq && client.latest == seq => Some(answer),
            _ => None,
        }
    }

    /// Notes that a commit of `commit_id`'s client was queued (`queued`), or only
    /// arrived: that keeps a client remembered, but does not make one, since a client
    /// with nothing answered or queued changes no answer.
    pub(super) fn heard(&mut self, commit_id: u64, queued: bool, now: Time) {
        let (client_id, seq) = split_commit_id(commit_id);
        if !queued {
            if let Some(client) = self.clients.get_mut(&client_id) {
                client.heard = now;
            }
            return;
        }
        let client = self.clients.entry(client_id).or_insert(Client {
            latest: seq,
            rejection: None,
            heard: now,
        });
        client.heard = now;
        client.latest = client.latest.max(seq);
    }

    /// Forgets the clients not heard from in `max_age`, once every `max_age`, so that
    /// one is kept for one to two of them, but any with a commit waiting.
    pub(super) fn forget(&mut self, max_age: Duration, now: Time) {
        if now < self.forgot.after(max_age) {
            return;
        }
        self.forgot = now;
        let waiting: Vec<u32> = self
            .waiting()
            .map(|c| split_commit_id(c.commit_id).0)
            .collect();
        self.clients
            .retain(|id, c| now < c.heard.after(max_age) || waiting.contains(id));
        // After many clients have gone, the table gives back what it held for them.
        if self.clients.capacity() > 1024 && self.clients.len() * 4 < self.clients.capacity() {
            self.clients.shrink_to(self.clients.len() * 2);
        }
    }

    /// Answers `commit` with `reason` and the current head. A final answer is kept, to
    /// be sent again for a repeated request.
    pub(super) fn reject(
        &mut self,
        log: &Log,
        commit: &Commit,
        reason: CommitRejection,
        now: Time,
        out: &mut Outbox,
    ) {
        let retryable = reason.is_retryable();
        let reply = Message::CommitRejected {
            reason,
            head_index: self.commit,
            head_root: log.root_at(self.commit),
        };
        if !retryable {
            self.keep_rejection(commit.commit_id, &reply, now);
        }
        out.send(commit.client, commit.request_id, reply);
    }

    fn keep_rejection(&mut self, commit_id: u64, answer: &Message, now: Time) {
        let (client_id, seq) = split_commit_id(commit_id);
        let client = self.clients.entry(client_id).or_insert(Client {
            latest: seq,
            rejection: None,
            heard: now,
        });
        client.heard = now;
        client.latest = client.latest.max(seq);
        if client
            .rejection
            .as_deref()
            .is_none_or(|(rejected, _)| *rejected <= seq)
        {
            client.rejection = Some(Box::new((seq, answer.clone())));
        }
    }

    /// How long ago the entry at `base`, whose root is `base_root`, stopped being the
    /// head: since the first committed entry after it with another root was committed.
    /// `None` while it is still the head, and for a base with the head's root.
    pub(super) fn base_age(
        &self,
        base: u64,
        base_root: Option<u128>,
        head_root: Option<u128>,
        now: Time,
    ) -> Option<Duration> {
        if base_root == head_root {
            return None;
        }
        self.changes.age(base, now)
    }

    /// The `Evaluate` for `commit`, against the head, with the roots of the entries
    /// between its base and the head, up to `max_between` of them. Fails if those moved
    /// out cannot be read from the old file.
    pub(super) fn evaluate_message(
        &self,
        log: &Log,
        commit: &Commit,
        job: u64,
        max_between: usize,
    ) -> io::Result<Message> {
        // A base before the cut has the head's root. The versions between the two may be gone,
        // and nothing has changed from the one to the other.
        let from = if commit.base_index < self.in_force(log).cut {
            self.commit
        } else {
            commit.base_index
        };
        Ok(Message::Evaluate {
            job,
            base_index: commit.base_index,
            base_root: commit.base_root,
            head_index: self.commit,
            head_root: log.root_at(self.commit),
            proposal: commit.root,
            between: roots_between(log, from, self.commit, max_between)?,
        })
    }

    /// The `Append` to send `replica`: up to `batch` entries from its next index, read
    /// from the old file where they have moved out. `None` if they cannot be read: the
    /// replica stays behind until another member is primary.
    fn append_for(
        &self,
        log: &Log,
        partition_id: u64,
        replica: NodeId,
        batch: usize,
    ) -> Option<Message> {
        let follower = &self.replicas[&replica];
        let from = follower.next.clamp(1, log.len() + 1);
        let to = from.saturating_add(batch as u64 - 1).min(log.len());
        let previous_epoch = log
            .read_epoch(from - 1)
            .ok()?
            .expect("from is at most the length plus one");
        Some(Message::Append {
            partition_id,
            epoch: self.epoch,
            from,
            previous_epoch,
            commit: self.commit,
            entries: log.read_entries(from, to).ok()?,
        })
    }
}

/// The root of each entry after `base` and before `head`, oldest first, leaving out an
/// entry whose root is the root before it; `None` if there are more than `limit`. Those
/// moved out are read from the old file, `limit` and one at a time, so that one read
/// nearly always holds them all.
pub(super) fn roots_between(
    log: &Log,
    base: u64,
    head: u64,
    limit: usize,
) -> io::Result<Option<Vec<Option<u128>>>> {
    struct Roots {
        roots: Vec<Option<u128>>,
        before: Option<u128>,
        limit: usize,
    }
    impl Roots {
        /// Takes the next entry's root. False once there are too many.
        fn take(&mut self, root: Option<u128>) -> bool {
            if root == self.before {
                return true;
            }
            self.before = root;
            if self.roots.len() == self.limit {
                return false;
            }
            self.roots.push(root);
            true
        }
    }
    let mut roots = Roots {
        roots: Vec::new(),
        before: log.read_root(base)?,
        limit,
    };
    let piece = (limit as u64).saturating_add(1);
    let mut index = base.saturating_add(1);
    while index < head && index <= log.start() {
        let to = (head - 1)
            .min(log.start())
            .min(index.saturating_add(piece - 1));
        for entry in log.read_entries(index, to)? {
            if !roots.take(entry.root) {
                return Ok(None);
            }
        }
        index = to + 1;
    }
    for index in index..head {
        if !roots.take(log.root_at(index)) {
            return Ok(None);
        }
    }
    Ok(Some(roots.roots))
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
        let max_base_age = self.config.max_base_age;
        let p = self
            .partitions
            .get_mut(&partition_id)
            .expect("created above");
        let noop = p.log.next_entry(epoch, now);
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
        let start = p.log.start();
        let mut changes = Changes::new(max_base_age);
        if start > 0 {
            // A base before the start counts as out of date from now, unless it has
            // the head's root.
            changes.push(start, now);
        }
        p.primary = Some(Primary {
            epoch,
            members,
            // Every entry moved out is committed.
            commit: start,
            noop: noop.index,
            took_over: now,
            replicas,
            worker: Some(worker),
            queue: VecDeque::new(),
            current: None,
            asked: Bounds::default(),
            searches: Vec::new(),
            search_budget: SEARCH_PIECE,
            clients: HashMap::new(),
            forgot: now,
            changes,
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

    /// A replica's handling of an `Append` of `entries` from `from`, the entry before
    /// them of `previous_epoch`, with the primary's commit point.
    pub(super) fn on_append(
        &mut self,
        partition_id: u64,
        epoch: u64,
        (from, previous_epoch): (u64, u64),
        commit: u64,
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
        // 3. The entry before `from` must be the primary's: the start stands for its
        // entry. One before the start has moved out, so it is committed, and the
        // primary has the same.
        let start = p.log.start();
        if from > start && p.log.epoch_at(from - 1) != Some(previous_epoch) {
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
            .position(|e| e.index > start && p.log.epoch_at(e.index) != Some(e.epoch));
        if let Some(k) = first_new {
            let keep = entries[k].index - 1;
            // 5. Written now, and synced at the sync point before the answer leaves.
            // Moved-out entries are never replaced: `replace_from` refuses.
            p.log.replace_from(keep, &entries[k..]).ok()?;
        }
        // 6. The log matches the primary's this far, and entries up to the primary's
        // commit point are committed.
        let length = from - 1 + entries.len() as u64;
        p.committed = p.committed.max(commit.min(length));
        Some(Message::Appended {
            partition_id,
            epoch,
            length,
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
            if let Some(append) = primary.append_for(&p.log, partition_id, replica, batch) {
                out.send(replica, epoch, append);
            }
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
        if let Some(append) = primary.append_for(&p.log, partition_id, replica, batch) {
            out.send(replica, epoch, append);
        }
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
            if let Some(append) = primary.append_for(&p.log, partition_id, replica, batch) {
                out.send(replica, primary.epoch, append);
            }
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
            if let Some(append) = primary.append_for(&p.log, partition_id, replica, batch) {
                out.send(replica, primary.epoch, append);
            }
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
            if entry.root != p.log.root_at(index - 1) {
                let at = if index <= primary.noop {
                    primary.took_over
                } else {
                    now
                };
                primary.changes.push(index, at);
            }
        }
        primary.commit = candidate;
        match primary.current.take() {
            Some(Current::Appended { commit, index }) if index <= candidate => {
                let reply = Message::Committed {
                    index,
                    root: p.log.root_at(index),
                };
                primary.heard(commit.commit_id, false, now);
                out.send(commit.client, commit.request_id, reply);
            }
            // The lookup service is answered when it asks again.
            Some(Current::Line { index }) if index <= candidate => {}
            waiting => primary.current = waiting,
        }
        self.drive_queue(partition_id, now, out);
    }
}
