//! Replication and failover, driven message by message: a lookup service and
//! partition servers whose handlers are called directly, so that a test chooses which
//! message arrives, which is lost and which server stops. Workers are played by the
//! harness, which answers each job as `HeadOnly` would.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::support::caps;
use crate::lookup::{LookupConfig, LookupService};
use crate::partition::{CommitRejection, PartitionServer, PartitionServerConfig, WorkerHost};
use crate::service::{Envelope, Outbox, Outgoing, Service};
use crate::test_support::names::pending;
use crate::test_support::{
    TempDir, failing_syncs, partition_server_id, sim_lookup_config, sim_partition_config,
};
use crate::transport::LocalEndpoint;
use crate::wire::{LogEntry, Message, NodeId, Outcome, Time};

const CLIENT: NodeId = NodeId(100);

fn p(i: usize) -> NodeId {
    partition_server_id(i)
}

/// Starts no thread: it records which workers are running, and the harness plays
/// them.
#[derive(Clone, Default)]
struct FakeHost(Arc<Mutex<FakeWorkers>>);

#[derive(Default)]
struct FakeWorkers {
    next: u64,
    running: BTreeMap<NodeId, bool>,
}

impl WorkerHost for FakeHost {
    type Endpoint = LocalEndpoint;

    fn start(&self, _body: Box<dyn FnOnce(LocalEndpoint, LocalEndpoint) + Send>) -> NodeId {
        let mut w = self.0.lock().unwrap();
        w.next += 2;
        let id = NodeId((1 << 32) + w.next);
        w.running.insert(id, true);
        id
    }

    fn stop(&self, worker: NodeId) {
        self.0.lock().unwrap().running.insert(worker, false);
    }
}

impl FakeHost {
    fn is_running(&self, worker: NodeId) -> Option<bool> {
        self.0.lock().unwrap().running.get(&worker).copied()
    }
}

/// A message sent and not yet delivered.
#[derive(Debug, Clone)]
struct Sent {
    from: NodeId,
    out: Outgoing,
}

/// A lookup service and partition servers, with every message in one queue.
struct Net {
    dir: TempDir,
    lookup: Option<LookupService>,
    servers: Vec<Option<PartitionServer<FakeHost>>>,
    host: FakeHost,
    config: PartitionServerConfig,
    queue: Vec<Sent>,
    /// What reached the client: request id and message.
    client: Vec<(u64, Message)>,
    /// Whether the workers never answer, as if hung.
    hung_workers: bool,
    now: u64,
    next_request: u64,
}

impl Net {
    /// `members` partition servers, registered, with each partition held by all.
    fn new(name: &str, members: usize, config: PartitionServerConfig) -> Self {
        let mut net = Self {
            dir: TempDir::new(name),
            lookup: None,
            servers: Vec::new(),
            host: FakeHost::default(),
            config,
            queue: Vec::new(),
            client: Vec::new(),
            hung_workers: false,
            now: 0,
            next_request: 1 << 40,
        };
        net.lookup = Some(net.open_lookup(members));
        for i in 0..members {
            net.servers.push(None);
            net.start(i);
        }
        net.run(300);
        net
    }

    fn open_lookup(&self, members: usize) -> LookupService {
        let config = LookupConfig {
            partition_replication: members,
            ..sim_lookup_config()
        };
        LookupService::open(self.dir.sub("lookup"), config).unwrap()
    }

    /// Stops the lookup service and opens it again from its journal.
    fn restart_lookup(&mut self) {
        let members = self.servers.len();
        self.lookup = None;
        self.queue.retain(|s| s.out.to != NodeId::LOOKUP);
        self.lookup = Some(self.open_lookup(members));
    }

    fn start(&mut self, i: usize) {
        let server = PartitionServer::open(
            self.dir.sub(&format!("partition-{i}")),
            self.config.clone(),
            p(i),
            NodeId::LOOKUP,
            self.host.clone(),
            crate::model::registry(),
        )
        .unwrap();
        self.servers[i] = Some(server);
    }

    /// Stops server `i`: messages to it are lost from now on.
    fn stop(&mut self, i: usize) {
        self.servers[i] = None;
        self.queue.retain(|s| s.out.to != p(i));
    }

    fn server(&self, i: usize) -> &PartitionServer<FakeHost> {
        self.servers[i].as_ref().expect("a running server")
    }

    fn push(&mut self, from: NodeId, out: Vec<Outgoing>) {
        self.queue
            .extend(out.into_iter().map(|out| Sent { from, out }));
    }

    /// Hands one message to its destination and queues what it sends.
    fn hand(&mut self, sent: Sent) {
        let Sent { from, out } = sent;
        let to = out.to;
        let envelope = Envelope {
            from,
            request_id: out.request_id,
            message: out.message,
        };
        let mut outbox = Outbox::new();
        let now = Time(self.now);
        if to == NodeId::LOOKUP {
            if let Some(lookup) = &mut self.lookup {
                lookup.handle(envelope, now, &mut outbox);
                lookup.sync().unwrap();
            }
        } else if let Some(i) = (0..self.servers.len()).find(|&i| p(i) == to) {
            if let Some(server) = &mut self.servers[i] {
                server.handle(envelope, now, &mut outbox);
                server.sync().unwrap();
            }
        } else if to == CLIENT {
            self.client.push((envelope.request_id, envelope.message));
        } else if self.host.is_running(to) == Some(true) && !self.hung_workers {
            // A worker that answers as `HeadOnly` does.
            if let Message::Evaluate {
                job,
                base_root,
                head_root,
                ..
            } = envelope.message
            {
                let outcome = if base_root == head_root {
                    Outcome::Accept
                } else {
                    Outcome::Reject(CommitRejection::Stale)
                };
                outbox.send(from, envelope.request_id, Message::Verdict { job, outcome });
            }
        }
        self.push(to, outbox.take());
    }

    /// Delivers every queued message that `pick` accepts, including those sent as a
    /// result, in the order sent. Returns how many it delivered.
    fn deliver(&mut self, pick: impl Fn(NodeId, NodeId, &Message) -> bool) -> usize {
        let mut delivered = 0;
        while let Some(i) = self
            .queue
            .iter()
            .position(|s| pick(s.from, s.out.to, &s.out.message))
        {
            let sent = self.queue.remove(i);
            self.hand(sent);
            delivered += 1;
            assert!(delivered < 100_000, "messages never stop");
        }
        delivered
    }

    fn deliver_all(&mut self) -> usize {
        self.deliver(|_, _, _| true)
    }

    /// Removes every queued message that `pick` accepts.
    fn lose(&mut self, pick: impl Fn(NodeId, NodeId, &Message) -> bool) {
        self.queue
            .retain(|s| !pick(s.from, s.out.to, &s.out.message));
    }

    /// Moves time on by `ms` and ticks every service, without delivering anything.
    fn tick(&mut self, ms: u64) {
        self.now += ms;
        let now = Time(self.now);
        let mut outbox = Outbox::new();
        if let Some(lookup) = &mut self.lookup {
            lookup.tick(now, &mut outbox);
            lookup.sync().unwrap();
            self.push(NodeId::LOOKUP, outbox.take());
        }
        for i in 0..self.servers.len() {
            if let Some(server) = &mut self.servers[i] {
                server.tick(now, &mut outbox);
                server.sync().unwrap();
                let sent = outbox.take();
                self.push(p(i), sent);
            }
        }
    }

    /// Runs for `ms` in steps of 25 ms, delivering everything.
    fn run(&mut self, ms: u64) {
        for _ in 0..ms.div_ceil(25) {
            self.tick(25);
            self.deliver_all();
        }
    }

    /// Like [`run`](Self::run), losing every message `lost` accepts.
    fn run_losing(&mut self, ms: u64, lost: impl Fn(NodeId, NodeId, &Message) -> bool) {
        for _ in 0..ms.div_ceil(25) {
            self.tick(25);
            self.lose(&lost);
            self.deliver(|from, to, m| !lost(from, to, m));
            self.lose(&lost);
        }
    }

    /// Sends a message from the client and returns its request id.
    fn send(&mut self, to: NodeId, message: Message) -> u64 {
        self.next_request += 1;
        let request_id = self.next_request;
        self.queue.push(Sent {
            from: CLIENT,
            out: Outgoing {
                to,
                request_id,
                message,
            },
        });
        request_id
    }

    /// The replies to request `id` that have reached the client.
    fn replies(&self, id: u64) -> Vec<Message> {
        self.client
            .iter()
            .filter(|(r, _)| *r == id)
            .map(|(_, m)| m.clone())
            .collect()
    }

    /// Asks the lookup service where partition "db" is, delivering everything.
    fn locate(&mut self) -> (u64, u64, Option<NodeId>) {
        let id = self.send(
            NodeId::LOOKUP,
            Message::LocatePartition {
                name: "db".to_string(),
            },
        );
        self.deliver(|_, to, _| to == NodeId::LOOKUP || to == CLIENT);
        match self.replies(id).pop() {
            Some(Message::PartitionLocated {
                partition_id,
                epoch,
                primary,
                ..
            }) => (partition_id, epoch, primary),
            other => panic!("unexpected reply {other:?}"),
        }
    }

    /// Creates partition "db" and delivers everything until its first primary is
    /// ready. Returns the partition id.
    fn create(&mut self) -> u64 {
        let message = Message::CreatePartition {
            name: "db".to_string(),
            kind: "head-only".to_string(),
            caps: caps(),
        };
        let id = self.send(NodeId::LOOKUP, message);
        self.run(200);
        match self.replies(id).pop() {
            Some(Message::PartitionCreated { partition_id }) => partition_id,
            other => panic!("unexpected reply {other:?}"),
        }
    }

    fn log(&self, i: usize, partition_id: u64) -> Vec<LogEntry> {
        self.server(i).log_entries(partition_id).unwrap()
    }

    /// The lookup service asks the primary `to` for the line `line`.
    fn ask_line(&mut self, to: NodeId, partition_id: u64, epoch: u64, line: u64) {
        self.ask_bounds(to, partition_id, epoch, (line, 0));
    }

    /// The lookup service asks the primary `to` for a line and a cut.
    fn ask_bounds(&mut self, to: NodeId, partition_id: u64, epoch: u64, bounds: (u64, u64)) {
        let (line, cut) = bounds;
        let out = Outgoing {
            to,
            request_id: 5,
            message: Message::MoveLine {
                partition_id,
                epoch,
                line,
                cut,
            },
        };
        self.push(NodeId::LOOKUP, vec![out]);
    }
}

/// A commit with id `n` of client 7, proposing root `root` on the entry `base`.
fn commit(partition_id: u64, epoch: u64, n: u32, base: (u64, Option<u128>), root: u128) -> Message {
    Message::Commit {
        partition_id,
        epoch,
        commit_id: (7 << 32) | u64::from(n),
        base_index: base.0,
        base_root: base.1,
        root: Some(root),
        group: 1,
        oldest: None,
    }
}

fn epochs(log: &[LogEntry]) -> Vec<u64> {
    log.iter().map(|e| e.epoch).collect()
}

#[test]
fn an_entry_is_committed_with_one_replica_down_and_not_with_two() {
    let mut net = Net::new("one_replica_down", 3, sim_partition_config());
    let pid = net.create();
    assert_eq!(net.locate(), (pid, 1, Some(p(0))));
    for i in 0..3 {
        assert_eq!(epochs(&net.log(i, pid)), [1], "server {i}");
    }

    net.stop(2);
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    net.deliver_all();
    assert_eq!(
        net.replies(c1),
        [Message::Committed {
            index: 2,
            root: Some(77)
        }]
    );

    net.stop(1);
    let c2 = net.send(p(0), commit(pid, 1, 2, (2, Some(77)), 78));
    net.run(500);
    assert!(net.replies(c2).is_empty());
    // Appended at the primary, never committed.
    assert_eq!(epochs(&net.log(0, pid)), [1, 1, 1]);
    let head = net.send(p(0), Message::GetHead { partition_id: pid });
    net.deliver_all();
    assert_eq!(
        net.replies(head),
        [Message::Head {
            epoch: 1,
            index: 2,
            root: Some(77),
            line: 0,
            cut: 0,
        }]
    );

    // A replica that comes back is caught up, and the entry is committed.
    net.start(1);
    net.run(300);
    assert_eq!(
        net.replies(c2),
        [Message::Committed {
            index: 3,
            root: Some(78)
        }]
    );
}

/// A system is started again with its clock set back, and later with its clock set forward.
/// The times in the log never go down, and every member holds the same ones.
#[test]
fn a_clock_set_back_moves_no_entry_back() {
    let mut net = Net::new("clock_back", 3, sim_partition_config());
    let pid = net.create();
    let commit_one = |net: &mut Net, n: u32| {
        let (_, epoch, primary) = net.locate();
        let primary = primary.unwrap();
        let head = net.send(primary, Message::GetHead { partition_id: pid });
        net.deliver_all();
        let Some(Message::Head { index, root, .. }) = net.replies(head).pop() else {
            panic!("no head");
        };
        let root = commit(pid, epoch, n, (index, root), 100 + u128::from(n));
        let c = net.send(primary, root);
        net.deliver_all();
        assert!(matches!(net.replies(c)[..], [Message::Committed { .. }]));
    };
    net.run(5000);
    commit_one(&mut net, 1);
    let late = net.log(0, pid).last().unwrap().time;
    assert_eq!(late, Time(net.now));

    let mut n = 1;
    for start in [100, late.0 + 60_000] {
        for i in 0..3 {
            net.stop(i);
        }
        net.now = start;
        net.restart_lookup();
        for i in 0..3 {
            net.start(i);
        }
        net.run(1000);
        for _ in 0..3 {
            n += 1;
            commit_one(&mut net, n);
        }
        net.run(100);
        let log = net.log(0, pid);
        assert!(log.is_sorted_by_key(|e| e.time), "{log:?}");
        let last = log.last().unwrap().time;
        if start < late.0 {
            assert_eq!(last, late);
        } else {
            assert!(last.0 >= start);
        }
        assert_eq!((net.log(1, pid), net.log(2, pid)), (log.clone(), log));
    }
}

#[test]
fn a_replica_with_a_stale_tail_removes_it_and_catches_up_in_pieces() {
    let mut net = Net::new("stale_tail", 3, sim_partition_config());
    let pid = net.create();
    // P0 appends an entry that never leaves it, and stops.
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    net.deliver(|_, to, _| to == p(0) || to.0 >= 1 << 32);
    net.lose(|from, _, m| from == p(0) && matches!(m, Message::Append { .. }));
    assert_eq!(epochs(&net.log(0, pid)), [1, 1]);
    net.stop(0);

    // Epoch 2, without P0, and three commits on it.
    net.run(1500);
    let (_, epoch, primary) = net.locate();
    assert_eq!((epoch, primary), (2, Some(p(1))));
    let mut base = (2, None);
    for n in 2..5 {
        let c = net.send(p(1), commit(pid, 2, n, base, 100 + u128::from(n)));
        net.deliver_all();
        let Some(Message::Committed { index, root }) = net.replies(c).pop() else {
            panic!("commit {n} was not committed");
        };
        base = (index, root);
    }
    assert_eq!(epochs(&net.log(1, pid)), [1, 2, 2, 2, 2]);
    assert!(net.replies(c1).is_empty());

    // P0 returns: its entry 2 of epoch 1 goes, and it receives the rest two at a time.
    net.start(0);
    let mut pieces = 0;
    for _ in 0..40 {
        net.tick(25);
        while let Some(i) = net.queue.iter().position(|_| true) {
            let sent = net.queue.remove(i);
            if let Message::Append { entries, .. } = &sent.out.message
                && sent.out.to == p(0)
                && !entries.is_empty()
            {
                assert!(entries.len() <= 2);
                pieces += 1;
            }
            net.hand(sent);
        }
    }
    assert_eq!(net.log(0, pid), net.log(1, pid));
    assert!(pieces >= 2, "{pieces} pieces");
    assert_eq!(net.server(0).primary_epoch(pid), None);
}

/// The primary appends commit 1 and stops: before any replica holds the entry,
/// after a minority does, after a majority does, and after it is committed but
/// before the client is answered. The client then sends the commit to the new
/// primary.
#[test]
fn the_primary_stopping_at_each_point_of_a_commit() {
    // (members, replicas the entry reaches, whether the primary hears they hold it)
    let cases = [(3, 0, false), (5, 1, false), (3, 1, false), (3, 1, true)];
    for (n, (members, reached, acknowledged)) in cases.into_iter().enumerate() {
        let context = format!("case {n}");
        let mut net = Net::new(
            &format!("primary_stops_{n}"),
            members,
            sim_partition_config(),
        );
        let pid = net.create();
        let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
        net.deliver(|_, to, _| to == p(0) || to.0 >= 1 << 32);
        // The entry reaches replicas 1..=reached.
        for r in 1..=reached {
            net.deliver(|from, to, m| {
                from == p(0) && to == p(r) && matches!(m, Message::Append { .. })
            });
        }
        if acknowledged {
            net.deliver(|_, to, _| to == p(0));
        }
        // Only once a majority holds it, and the primary has heard so, is it
        // committed. The answer is lost on its way.
        let answered = net
            .queue
            .iter()
            .filter(|s| s.out.to == CLIENT && s.out.request_id == c1)
            .count();
        assert_eq!(answered, usize::from(acknowledged), "{context}");
        // The rest of what it sent is lost with it.
        net.lose(|from, _, _| from == p(0));
        net.client.clear();
        net.stop(0);

        net.run(1600);
        let (_, epoch, primary) = net.locate();
        let primary = primary.unwrap_or_else(|| panic!("no primary: {context}"));
        assert_eq!(epoch, 2, "{context}");
        // The most advanced log wins, so an entry a replica holds survives.
        let i = (0..members).find(|&i| p(i) == primary).unwrap();
        let again = net.send(primary, commit(pid, 2, 1, (1, None), 77));
        net.deliver_all();
        let reply = net.replies(again);
        if reached > 0 {
            assert_eq!(
                reply,
                [Message::Committed {
                    index: 2,
                    root: Some(77)
                }],
                "{context}"
            );
            assert_eq!(epochs(&net.log(i, pid)), [1, 1, 2], "{context}");
        } else {
            // Lost with the primary, and evaluated afresh: the base is still the
            // head, so it is accepted after the new no-op entry.
            assert_eq!(
                reply,
                [Message::Committed {
                    index: 3,
                    root: Some(77)
                }],
                "{context}"
            );
            assert_eq!(epochs(&net.log(i, pid)), [1, 2, 2], "{context}");
        }
        // Sent once more, it is found in the log: one entry, the same answer.
        let third = net.send(primary, commit(pid, 2, 1, (1, None), 77));
        net.deliver_all();
        assert_eq!(net.replies(third), reply, "{context}");
    }
}

#[test]
fn a_replaced_primary_that_keeps_running_commits_nothing() {
    let mut net = Net::new("replaced_primary", 3, sim_partition_config());
    let pid = net.create();
    // P0 is cut off from every other server, but not from the client. The lookup
    // service appoints P1 in epoch 2.
    let cut = |from: NodeId, to: NodeId, _: &Message| {
        let outside = |n: NodeId| n != p(0) && n != CLIENT && n.0 < 1 << 32;
        (from == p(0) && outside(to)) || (to == p(0) && outside(from))
    };
    net.run_losing(1600, cut);
    let (_, epoch, primary) = net.locate();
    assert_eq!((epoch, primary), (2, Some(p(1))));
    assert_eq!(net.server(0).primary_epoch(pid), Some(1));

    // A commit sent to the old primary: it appends the entry, and no replica takes
    // it.
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    net.run_losing(500, cut);
    assert!(net.replies(c1).is_empty());
    assert_eq!(epochs(&net.log(0, pid)), [1, 1]);

    // Once it can reach them, the replicas refuse its appends and it steps down.
    net.run(300);
    assert_eq!(net.replies(c1), [Message::NotPrimary]);
    assert_eq!(net.server(0).primary_epoch(pid), None);
    // The new primary's log replaced the entry.
    assert_eq!(net.log(0, pid), net.log(1, pid));
    assert_eq!(epochs(&net.log(1, pid)), [1, 2]);
}

/// The case the no-op entry exists for. P0 appends an entry in epoch 1 and stops
/// before sending it. P1, primary in epoch 2, adds a different entry at the same index
/// and stops before sending it. P0, primary again in epoch 3, gets its old entry onto
/// a majority: that entry is not committed until P0's epoch 3 entry is.
#[test]
fn an_old_entry_is_committed_only_with_an_entry_of_the_current_epoch() {
    let config = PartitionServerConfig {
        append_batch: 1,
        ..sim_partition_config()
    };
    let mut net = Net::new("no_op_entry", 3, config);
    let pid = net.create();
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    net.deliver(|_, to, _| to == p(0) || to.0 >= 1 << 32);
    net.lose(|from, _, m| from == p(0) && matches!(m, Message::Append { .. }));
    net.stop(0);

    // Epoch 2: P1's no-op entry never leaves it.
    let silent =
        |from: NodeId, _: NodeId, m: &Message| from == p(1) && matches!(m, Message::Append { .. });
    net.run_losing(1600, silent);
    assert_eq!(net.locate().1, 2);
    assert_eq!(epochs(&net.log(1, pid)), [1, 2]);
    net.stop(1);

    // Epoch 3: P0 is back and, with the later log, is chosen. Its entry of epoch 3
    // is held back from P2 for now, while its old entry reaches it.
    net.start(0);
    let new_entry = |_: NodeId, to: NodeId, m: &Message| {
        to == p(2)
            && matches!(m, Message::Append { entries, .. } if entries.iter().any(|e| e.epoch == 3))
    };
    // An entry of epoch 3 is held back from P2 only once P2 would take it: before
    // then it is a probe that P2 refuses.
    for _ in 0..64 {
        net.tick(25);
        loop {
            let held_back = net.log(2, pid).len() == 2;
            let next = net
                .queue
                .iter()
                .position(|s| !(held_back && new_entry(s.from, s.out.to, &s.out.message)));
            match next {
                Some(i) => {
                    let sent = net.queue.remove(i);
                    net.hand(sent);
                }
                None => break,
            }
        }
        net.lose(new_entry);
    }
    let (_, epoch, primary) = net.locate();
    assert_eq!((epoch, primary), (3, Some(p(0))));
    assert_eq!(epochs(&net.log(0, pid)), [1, 1, 3]);
    // The old entry is on a majority, P0 and P2, and is not reported as committed.
    assert_eq!(epochs(&net.log(2, pid)), [1, 1]);
    let head = net.send(p(0), Message::GetHead { partition_id: pid });
    let again = net.send(p(0), commit(pid, 3, 1, (1, None), 77));
    net.deliver_all();
    assert_eq!(net.replies(head), [Message::NotReady]);
    assert_eq!(net.replies(again), [Message::NotReady]);
    // Once the epoch 3 entry is on a majority, both are committed.
    net.run(300);
    let again = net.send(p(0), commit(pid, 3, 1, (1, None), 77));
    net.deliver_all();
    assert_eq!(
        net.replies(again),
        [Message::Committed {
            index: 2,
            root: Some(77)
        }]
    );
    assert!(net.replies(c1).is_empty());
}

/// The lookup service restarts after each step of an appointment. Every time, the
/// partition ends with one ready primary, in an epoch never used before.
#[test]
fn the_lookup_service_restarting_after_each_step_of_an_appointment() {
    // After the epoch starts, after the promises, after the appointment.
    for step in 0..3 {
        let context = format!("step {step}");
        let mut net = Net::new(
            &format!("lookup_restarts_{step}"),
            3,
            sim_partition_config(),
        );
        let id = net.send(
            NodeId::LOOKUP,
            Message::CreatePartition {
                name: "db".to_string(),
                kind: "head-only".to_string(),
                caps: caps(),
            },
        );
        net.deliver(|_, to, _| to == NodeId::LOOKUP || to == CLIENT);
        if step >= 1 {
            net.deliver(|_, to, m| matches!(m, Message::Promise { .. }) || to == NodeId::LOOKUP);
        }
        if step >= 2 {
            net.deliver(|_, _, m| matches!(m, Message::Appoint { .. }));
        }
        assert!(!net.replies(id).is_empty(), "{context}");
        net.restart_lookup();
        net.run(2500);
        let (pid, epoch, primary) = net.locate();
        let primary = primary.unwrap_or_else(|| panic!("no primary: {context}"));
        let i = (0..3).find(|&i| p(i) == primary).unwrap();
        assert_eq!(net.server(i).primary_epoch(pid), Some(epoch), "{context}");
        let others = (0..3).filter(|&j| j != i);
        for j in others {
            assert_eq!(net.server(j).primary_epoch(pid), None, "{context}");
        }
        let log = net.log(i, pid);
        let mut used: Vec<u64> = log.iter().map(|e| e.epoch).collect();
        used.dedup();
        assert!(used.windows(2).all(|w| w[0] < w[1]), "{context}: {used:?}");
        let c = net.send(primary, commit(pid, epoch, 1, (log.len() as u64, None), 9));
        net.deliver_all();
        assert!(
            matches!(net.replies(c).as_slice(), [Message::Committed { .. }]),
            "{context}: {:?}",
            net.replies(c)
        );
    }
}

/// The lookup service's journal loses every record after the partition's creation,
/// so after a restart it starts epoch 1 again. P0, primary in epoch 1, is cut off from
/// the lookup service only. P1 and P2 voted in epoch 1 already, so their answers do not
/// count and the epoch starts again above it: no second primary in epoch 1, and P0 can
/// commit nothing once the others have promised the new epoch.
#[test]
fn an_epoch_is_not_used_twice_after_the_lookup_journal_loses_its_tail() {
    let mut net = Net::new("journal_loses_epochs", 3, sim_partition_config());
    let pid = net.create();
    assert_eq!(net.locate(), (pid, 1, Some(p(0))));

    // Cut the journal after its `PartitionCreated` record (kind 8).
    net.lookup = None;
    net.queue.retain(|s| s.out.to != NodeId::LOOKUP);
    let files: Vec<_> = std::fs::read_dir(net.dir.sub("lookup")).unwrap().collect();
    assert_eq!(files.len(), 1);
    let journal = files.into_iter().next().unwrap().unwrap().path();
    let bytes = std::fs::read(&journal).unwrap();
    let mut pos = 0;
    let mut cut = None;
    while pos + 8 < bytes.len() {
        let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let kind = bytes[pos + 8];
        pos += 8 + len;
        if kind == 8 {
            cut = Some(pos);
        }
    }
    let cut = cut.expect("a PartitionCreated record");
    assert!(cut < bytes.len(), "records after the creation");
    std::fs::write(&journal, &bytes[..cut]).unwrap();
    net.lookup = Some(net.open_lookup(3));

    let apart = |from: NodeId, to: NodeId, _: &Message| {
        (from == p(0) && to == NodeId::LOOKUP) || (from == NodeId::LOOKUP && to == p(0))
    };
    net.run_losing(600, apart);
    let (_, epoch, primary) = net.locate();
    assert!(epoch > 1, "epoch {epoch}");
    let primary = primary.expect("a primary");
    assert_ne!(primary, p(0));
    let i = (0..3).find(|&i| p(i) == primary).unwrap();
    assert_eq!(net.server(i).primary_epoch(pid), Some(epoch));
    for j in (0..3).filter(|&j| j != i) {
        assert_ne!(net.server(j).primary_epoch(pid), Some(epoch));
        assert_ne!(net.server(j).primary_epoch(pid), Some(1), "P{j}");
    }

    // A commit to P0 as primary in epoch 1 is not committed. One to the new primary is.
    let old = net.send(p(0), commit(pid, 1, 1, (1, None), 70));
    let head = net.log(i, pid).len() as u64;
    let new = net.send(primary, commit(pid, epoch, 2, (head, None), 71));
    net.run_losing(300, apart);
    assert!(
        !net.replies(old)
            .iter()
            .any(|m| matches!(m, Message::Committed { .. })),
        "{:?}",
        net.replies(old)
    );
    assert_eq!(
        net.replies(new),
        [Message::Committed {
            index: head + 1,
            root: Some(71)
        }]
    );
    let log = net.log(i, pid);
    assert!(log.iter().all(|e| e.root != Some(70)));
    for j in 0..3 {
        assert_eq!(net.log(j, pid), log, "P{j}");
    }
}

/// Commit 1 is appended and not yet committed when commit 2 of the same client is
/// rejected before it reaches the queue. A copy of commit 1 is not superseded: it is
/// still on its way, and the answer goes to the copy once it is committed.
#[test]
fn a_waiting_commit_is_not_superseded_by_a_later_rejection() {
    let mut net = Net::new("waiting_not_superseded", 3, sim_partition_config());
    let pid = net.create();
    let appends =
        |from: NodeId, _: NodeId, m: &Message| from == p(0) && matches!(m, Message::Append { .. });
    let at_p0 = |_: NodeId, to: NodeId, _: &Message| to == p(0) || to.0 >= 1 << 32 || to == CLIENT;
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    net.deliver(at_p0);
    net.lose(appends);
    assert_eq!(epochs(&net.log(0, pid)), [1, 1]);
    let c2 = net.send(p(0), commit(pid, 1, 2, (5, None), 78));
    net.deliver(at_p0);
    assert_eq!(
        net.replies(c2),
        [Message::CommitRejected {
            reason: CommitRejection::UnknownBase,
            head_index: 1,
            head_root: None
        }]
    );
    let copy = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    net.deliver(at_p0);
    net.lose(appends);
    assert!(net.replies(copy).is_empty(), "{:?}", net.replies(copy));
    net.run(300);
    assert!(net.replies(c1).is_empty());
    assert_eq!(
        net.replies(copy),
        [Message::Committed {
            index: 2,
            root: Some(77)
        }]
    );
}

/// Commit 2 of client 7 is appended and not yet committed when commit 1 arrives:
/// commit 1 would be added after it, and is superseded instead. So is a commit below
/// one that was queued and then dropped without a final answer (`Unavailable`), one
/// below a commit being evaluated, and one below a commit queued behind it.
#[test]
fn a_commit_below_a_queued_one_is_superseded() {
    let mut net = Net::new("superseded_by_queued", 3, sim_partition_config());
    let pid = net.create();
    let appends =
        |from: NodeId, _: NodeId, m: &Message| from == p(0) && matches!(m, Message::Append { .. });
    let at_p0 = |_: NodeId, to: NodeId, _: &Message| to == p(0) || to.0 >= 1 << 32 || to == CLIENT;
    let c2 = net.send(p(0), commit(pid, 1, 2, (1, None), 77));
    net.deliver(at_p0);
    net.lose(appends);
    assert_eq!(epochs(&net.log(0, pid)), [1, 1]);
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 78));
    net.deliver(at_p0);
    net.lose(appends);
    assert_eq!(
        net.replies(c1),
        [Message::CommitRejected {
            reason: CommitRejection::Superseded,
            head_index: 1,
            head_root: None
        }]
    );
    net.run(300);
    assert_eq!(
        net.replies(c2),
        [Message::Committed {
            index: 2,
            root: Some(77)
        }]
    );
    assert_eq!(net.log(0, pid).len(), 2);

    // Commit 4 is queued, and dropped as `Unavailable` when its worker hangs.
    net.hung_workers = true;
    let c4 = net.send(p(0), commit(pid, 1, 4, (2, Some(77)), 80));
    for _ in 0..200 {
        net.tick(25);
        net.deliver_all();
    }
    assert!(
        matches!(
            net.replies(c4).as_slice(),
            [Message::CommitRejected {
                reason: CommitRejection::Unavailable,
                ..
            }]
        ),
        "{:?}",
        net.replies(c4)
    );
    net.hung_workers = false;
    let c3 = net.send(p(0), commit(pid, 1, 3, (2, Some(77)), 79));
    net.run(300);
    let superseded = Message::CommitRejected {
        reason: CommitRejection::Superseded,
        head_index: 2,
        head_root: Some(77),
    };
    assert_eq!(net.replies(c3), std::slice::from_ref(&superseded));
    assert_eq!(net.log(0, pid).len(), 2);

    // Commit 6 is being evaluated, its job held back from the worker: commit 5 is
    // superseded. Commit 8 is queued behind it: commit 7 is superseded.
    let held = |_: NodeId, to: NodeId, _: &Message| to == p(0) || to == CLIENT;
    let c6 = net.send(p(0), commit(pid, 1, 6, (2, Some(77)), 81));
    net.deliver(held);
    let c5 = net.send(p(0), commit(pid, 1, 5, (2, Some(77)), 82));
    net.deliver(held);
    assert_eq!(net.replies(c5), std::slice::from_ref(&superseded));
    let c8 = net.send(p(0), commit(pid, 1, 8, (2, Some(77)), 83));
    let c7 = net.send(p(0), commit(pid, 1, 7, (2, Some(77)), 84));
    net.deliver(held);
    assert_eq!(net.replies(c7), [superseded]);
    assert!(net.replies(c6).is_empty() && net.replies(c8).is_empty());
    net.run(300);
    assert_eq!(
        net.replies(c6),
        [Message::Committed {
            index: 3,
            root: Some(81)
        }]
    );
    // On a base that is no longer the head.
    assert!(
        matches!(
            net.replies(c8).as_slice(),
            [Message::CommitRejected {
                reason: CommitRejection::Stale,
                ..
            }]
        ),
        "{:?}",
        net.replies(c8)
    );
    assert_eq!(net.log(0, pid).len(), 3);
}

/// A new primary finds a client's later commit in the log. An earlier commit of that
/// client, never added, is resumed at it after a change of primary, on the base it was
/// first sent on: it is superseded, not evaluated, though its base is still the head's
/// root.
#[test]
fn a_new_primary_supersedes_a_commit_below_the_clients_latest_in_the_log() {
    let mut net = Net::new("superseded_after_failover", 3, sim_partition_config());
    let pid = net.create();
    // Commit 2 of client 7 is committed. Commit 1 never arrived.
    let c2 = net.send(p(0), commit(pid, 1, 2, (1, None), 77));
    net.run(300);
    assert_eq!(
        net.replies(c2),
        [Message::Committed {
            index: 2,
            root: Some(77)
        }]
    );
    net.stop(0);
    net.run(1600);
    let (_, epoch, primary) = net.locate();
    assert_eq!(epoch, 2);
    let primary = primary.expect("a primary");
    let i = (0..3).find(|&i| p(i) == primary).unwrap();
    let head = net.log(i, pid).len() as u64;
    let c1 = net.send(primary, commit(pid, epoch, 1, (1, None), 78));
    net.run(300);
    assert_eq!(
        net.replies(c1),
        [Message::CommitRejected {
            reason: CommitRejection::Superseded,
            head_index: head,
            head_root: Some(77)
        }]
    );
    assert_eq!(net.log(i, pid).len() as u64, head);
}

/// A worker that never answers is stopped after twice `evaluate_timeout`, another is
/// started, and the commit is rejected as `Unavailable`. The next one is evaluated.
#[test]
fn a_hung_worker_is_replaced() {
    let mut net = Net::new("hung_worker", 1, sim_partition_config());
    let pid = net.create();
    let workers = |net: &Net| net.host.0.lock().unwrap().running.clone();
    let first: Vec<NodeId> = workers(&net).keys().copied().collect();
    assert_eq!(first.len(), 1);
    net.hung_workers = true;
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    // Sent again every retry interval, and given up on at twice the time limit.
    let evaluates = |net: &Net| {
        net.queue
            .iter()
            .filter(|s| matches!(s.out.message, Message::Evaluate { .. }))
            .count()
    };
    net.deliver(|_, to, _| to == p(0));
    let mut sent = evaluates(&net);
    for _ in 0..200 {
        net.tick(25);
        sent += evaluates(&net);
        net.deliver_all();
    }
    assert!(sent > 30, "{sent} evaluates");
    assert_eq!(
        net.replies(c1),
        [Message::CommitRejected {
            reason: CommitRejection::Unavailable,
            head_index: 1,
            head_root: None
        }]
    );
    let now = workers(&net);
    assert_eq!(now.len(), 2);
    assert!(!now[&first[0]], "the hung worker was stopped");
    net.hung_workers = false;
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    net.deliver_all();
    assert_eq!(
        net.replies(c1),
        [Message::Committed {
            index: 2,
            root: Some(77)
        }]
    );
}

fn create_message() -> Message {
    Message::CreatePartition {
        name: "db".to_string(),
        kind: "head-only".to_string(),
        caps: caps(),
    }
}

/// P0 answers `Promise` and restarts before its appointment arrives. It does not
/// take an epoch it promised before restarting: it registers again, the lookup
/// service starts another epoch, and that one ends with a ready primary.
#[test]
fn a_server_that_restarted_after_promising_does_not_take_that_epoch() {
    let mut net = Net::new("restart_after_promise", 3, sim_partition_config());
    net.send(NodeId::LOOKUP, create_message());
    net.deliver(|_, to, _| to == NodeId::LOOKUP || to == CLIENT);
    net.deliver(|_, _, m| matches!(m, Message::Promise { .. }));
    net.stop(0);
    net.start(0);
    // Every member answered alike, and the lowest address is appointed.
    net.deliver(|_, to, _| to == NodeId::LOOKUP);
    let (pid, epoch, primary) = net.locate();
    assert_eq!((epoch, primary), (1, Some(p(0))));
    net.deliver(|_, _, m| matches!(m, Message::Appoint { .. }));
    assert_eq!(net.server(0).primary_epoch(pid), None);

    net.run(1000);
    let (_, epoch, primary) = net.locate();
    assert_eq!(epoch, 2);
    let i = (0..3).find(|&i| Some(p(i)) == primary).unwrap();
    assert_eq!(net.server(i).primary_epoch(pid), Some(2));
    let head = net.log(i, pid).len() as u64;
    let c = net.send(p(i), commit(pid, 2, 1, (head, None), 9));
    net.deliver_all();
    assert!(matches!(
        net.replies(c).as_slice(),
        [Message::Committed { .. }]
    ));
}

/// P0, primary in epoch 1, learns of epoch 2 from a replica's `Stale` before its own
/// `Promise` arrives. Chosen again in epoch 2, it takes it: that epoch was first
/// promised in this run, however it learned of it. No epoch is wasted.
#[test]
fn a_primary_that_learns_of_an_epoch_from_a_replica_can_be_chosen_in_it() {
    let mut net = Net::new("stale_before_promise", 3, sim_partition_config());
    let pid = net.create();
    assert_eq!(net.server(0).primary_epoch(pid), Some(1));
    // The lookup service stops hearing from P0 and starts epoch 2. P0's promise and
    // every answer are held back.
    let cut = |from: NodeId, to: NodeId, _: &Message| from == p(0) && to == NodeId::LOOKUP;
    let held = |_: NodeId, to: NodeId, m: &Message| {
        (to == p(0) && matches!(m, Message::Promise { .. }))
            || matches!(m, Message::Promised { .. })
    };
    for _ in 0..56 {
        net.tick(25);
        net.lose(cut);
        net.deliver(|f, t, m| !cut(f, t, m) && !held(f, t, m));
        net.lose(cut);
    }
    // Read without delivering anything to the lookup service.
    let decided = |net: &Net| {
        let (_, epoch, primary, _) = net.lookup.as_ref().unwrap().partition("db").unwrap();
        (epoch, primary)
    };
    assert_eq!(decided(&net), (2, None));
    // A replica answered P0's append with `Stale`, and P0 stepped down.
    assert_eq!(net.server(0).primary_epoch(pid), None);
    // P0 is heard from again, and registers.
    for _ in 0..8 {
        net.tick(25);
        net.deliver(|f, t, m| !held(f, t, m));
    }
    assert_eq!(decided(&net), (2, None));
    // Its promise arrives late, and its answer reaches the lookup service first.
    net.deliver(|_, to, m| to == p(0) && matches!(m, Message::Promise { .. }));
    net.deliver(|from, _, m| from == p(0) && matches!(m, Message::Promised { .. }));
    net.deliver(|_, _, m| matches!(m, Message::Promised { .. }));
    // Every log alike: the previous primary is kept, and takes the epoch.
    net.run(300);
    assert_eq!(net.locate(), (pid, 2, Some(p(0))));
    assert_eq!(net.server(0).primary_epoch(pid), Some(2));
}

/// A log whose creation was cut short is left under its temporary name, from a
/// partition this server never answered for: the server drops it and starts. A log
/// under its temporary name with its first record whole lost its rename in a crash,
/// and is put back in place.
#[test]
fn a_log_left_under_its_temporary_name() {
    let mut net = Net::new("log_cut_in_meta", 3, sim_partition_config());
    let pid = net.create();
    net.stop(2);
    let dir = net.dir.sub("partition-2");
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "no temporary file"
    );
    let path = dir.join(format!("{pid:016x}.log"));
    let whole = std::fs::read(&path).unwrap();
    let torn = dir.join(format!("{:016x}.tmp", 9));
    std::fs::write(&torn, &whole[..12]).unwrap();
    let renamed = path.with_extension("tmp");
    std::fs::rename(&path, &renamed).unwrap();
    net.start(2);
    assert!(!torn.exists());
    assert!(!renamed.exists());
    assert_eq!(std::fs::read(&path).unwrap(), whole);
    assert_eq!(net.log(2, pid), net.log(0, pid));
    assert!(net.server(2).log_entries(9).is_none());
}

/// A log file damaged in its first record, in the payload or in the length before it,
/// stops the server from starting, and is left as it is. Dropping it would bring the
/// member back without the entries it acknowledged.
#[test]
fn a_damaged_log_stops_the_server_from_starting() {
    let mut net = Net::new("log_damaged", 3, sim_partition_config());
    let pid = net.create();
    net.stop(2);
    let path = net.dir.sub("partition-2").join(format!("{pid:016x}.log"));
    let whole = std::fs::read(&path).unwrap();
    // Byte 0 is the low byte of the first record's length, byte 10 is in its payload.
    for at in [0, 10] {
        let mut damaged = whole.clone();
        damaged[at] ^= 1;
        std::fs::write(&path, &damaged).unwrap();
        let opened = PartitionServer::open(
            net.dir.sub("partition-2"),
            net.config.clone(),
            p(2),
            NodeId::LOOKUP,
            net.host.clone(),
            crate::model::registry(),
        );
        let err = opened
            .err()
            .unwrap_or_else(|| panic!("byte {at}: it started"));
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "byte {at}");
        assert_eq!(std::fs::read(&path).unwrap(), damaged, "byte {at}");
    }
    std::fs::write(&path, &whole).unwrap();
    net.start(2);
    assert_eq!(net.log(2, pid), net.log(0, pid));
}

/// A commit with id `seq` of client `client`, proposing `root` on the entry `base`.
fn commit_of(
    partition_id: u64,
    epoch: u64,
    (client, seq): (u64, u32),
    base: (u64, Option<u128>),
    root: Option<u128>,
) -> Message {
    Message::Commit {
        partition_id,
        epoch,
        commit_id: (client << 32) | u64::from(seq),
        base_index: base.0,
        base_root: base.1,
        root,
        group: 1,
        oldest: None,
    }
}

/// Sends `message` to `to`, runs for `ms`, and returns the one reply.
fn answer(net: &mut Net, to: NodeId, message: Message, ms: u64) -> Message {
    let id = net.send(to, message);
    net.run(ms);
    match net.replies(id).as_slice() {
        [reply] => reply.clone(),
        other => panic!("replies {other:?}"),
    }
}

/// The entry a `Committed` reply names.
fn committed(reply: Message) -> (u64, Option<u128>) {
    match reply {
        Message::Committed { index, root } => (index, root),
        other => panic!("not committed: {other:?}"),
    }
}

fn rejected(reply: &Message) -> Option<CommitRejection> {
    match reply {
        Message::CommitRejected { reason, .. } => Some(reason.clone()),
        _ => None,
    }
}

/// P0's `Append`s are all lost, so nothing it adds is committed. Restarted each time,
/// it is chosen again, as the most advanced member, in five epochs, and begins each
/// with a no-op entry: its log holds twice `log_tail` (4 here), and none of those
/// entries moves out, since none is known to be committed. Then it stops, another
/// member is chosen and commits, and started again P0 takes that member's entries in
/// place of its own. Had it moved them out, it could not have.
#[test]
fn uncommitted_entries_stay_in_the_log() {
    let mut net = Net::new("uncommitted_stay", 3, sim_partition_config());
    let pid = net.create();
    let mut head = (1, None);
    for n in 1..=2 {
        head = committed(answer(
            &mut net,
            p(0),
            commit_of(pid, 1, (7, n), head, Some(70 + u128::from(n))),
            300,
        ));
    }
    let appends =
        |from: NodeId, _: NodeId, m: &Message| from == p(0) && matches!(m, Message::Append { .. });
    for round in 0..5 {
        net.stop(0);
        net.start(0);
        net.run_losing(1000, appends);
        let (_, epoch, primary) = net.locate();
        assert_eq!((epoch, primary), (2 + round, Some(p(0))), "round {round}");
    }
    let log = net.log(0, pid);
    assert_eq!(epochs(&log), [1, 1, 1, 2, 3, 4, 5, 6]);
    assert_eq!(net.server(0).log_start(pid), Some(0));

    net.stop(0);
    net.run(1600);
    let (_, epoch, primary) = net.locate();
    let primary = primary.expect("a primary");
    assert_ne!(primary, p(0));
    let i = (0..3).find(|&i| p(i) == primary).unwrap();
    let base = net.log(i, pid).len() as u64;
    committed(answer(
        &mut net,
        primary,
        commit_of(pid, epoch, (7, 3), (base, head.1), Some(73)),
        300,
    ));
    net.start(0);
    net.run(2000);
    assert_eq!(net.log(0, pid), net.log(i, pid));
    assert_eq!(epochs(&net.log(0, pid)), [1, 1, 1, epoch, epoch]);
}

/// P2 is down while twelve commits are added, and the other two members move most of
/// them out to their old files: the primary as it commits them, the replica once its
/// `Append`s tell it they are committed. Started again, P2 is sent them from the
/// primary's old file, and holds the same log.
#[test]
fn a_replica_down_while_its_entries_moved_out_catches_up() {
    let mut net = Net::new("replica_behind_moves", 3, sim_partition_config());
    let pid = net.create();
    net.stop(2);
    let mut head = (1, None);
    for n in 1..=12 {
        head = committed(answer(
            &mut net,
            p(0),
            commit_of(pid, 1, (7, n), head, Some(u128::from(n))),
            100,
        ));
    }
    assert_eq!(head.0, 13);
    net.run(200);
    for i in 0..2 {
        let start = net.server(i).log_start(pid).unwrap();
        assert!((5..=9).contains(&start), "P{i}: {start}");
    }
    net.start(2);
    net.run(2000);
    let log = net.log(0, pid);
    assert_eq!(log.len(), 13);
    assert_eq!(net.log(2, pid), log);
    assert_eq!(net.log(1, pid), log);
}

/// Commit 5 of client 7 is the entry 22, and ten more come after it, so that it has
/// moved out to the old file. Sent again on the base it was first sent on, it is found
/// there: the search reads 16 entries at a time in tests, so it ends in a tick, and a
/// copy sent meanwhile waits with it and gets the answer. An earlier commit of client
/// 7, never added, is superseded. After a change of primary, the new primary finds
/// it in its own old file.
#[test]
fn a_commit_sent_again_is_found_among_the_old_entries() {
    let mut net = Net::new("found_in_old", 3, sim_partition_config());
    let pid = net.create();
    let first = (1, None);
    // Twenty commits of client 8 that leave the root as it is, so that client 7's base
    // is still the head's root.
    for n in 1..=20 {
        committed(answer(
            &mut net,
            p(0),
            commit_of(pid, 1, (8, n), first, None),
            100,
        ));
    }
    let sent = commit_of(pid, 1, (7, 5), first, Some(77));
    let entry = committed(answer(&mut net, p(0), sent.clone(), 100));
    assert_eq!(entry, (22, Some(77)));
    for n in 21..=30 {
        committed(answer(
            &mut net,
            p(0),
            commit_of(pid, 1, (8, n), entry, Some(77)),
            100,
        ));
    }
    net.run(200);
    assert!(net.server(0).log_start(pid).unwrap() > 22);

    let again = net.send(p(0), sent.clone());
    let at_p0 = |_: NodeId, to: NodeId, _: &Message| to == p(0) || to == CLIENT;
    net.deliver(at_p0);
    assert!(net.replies(again).is_empty(), "a search of several pieces");
    let copy = net.send(p(0), sent.clone());
    net.deliver(at_p0);
    assert!(net.replies(copy).is_empty());
    net.tick(25);
    net.deliver(at_p0);
    assert_eq!(
        net.replies(copy),
        [Message::Committed {
            index: 22,
            root: Some(77)
        }]
    );
    assert!(net.replies(again).is_empty());
    let earlier = answer(
        &mut net,
        p(0),
        commit_of(pid, 1, (7, 3), first, Some(73)),
        100,
    );
    assert_eq!(rejected(&earlier), Some(CommitRejection::Superseded));

    net.stop(0);
    net.run(1600);
    let (_, epoch, primary) = net.locate();
    let primary = primary.expect("a primary");
    let i = (0..3).find(|&i| p(i) == primary).unwrap();
    assert!(net.server(i).log_start(pid).unwrap() > 22);
    let sent = commit_of(pid, epoch, (7, 5), first, Some(77));
    assert_eq!(committed(answer(&mut net, primary, sent, 300)), entry);
    let earlier = commit_of(pid, epoch, (7, 4), first, Some(74));
    let earlier = answer(&mut net, primary, earlier, 300);
    assert_eq!(rejected(&earlier), Some(CommitRejection::Superseded));
}

/// A client not heard from in one to two `max_base_age`s (5 seconds here) is forgotten.
/// Its last commit, sent again, is still found in the log, and an earlier one, never
/// added, is still superseded, though its base is too old by then.
#[test]
fn a_client_forgotten_is_still_answered_from_the_log() {
    let mut net = Net::new("client_forgotten", 1, sim_partition_config());
    let pid = net.create();
    let first = (1, None);
    let sent = commit_of(pid, 1, (7, 2), first, Some(77));
    assert_eq!(
        committed(answer(&mut net, p(0), sent.clone(), 100)),
        (2, Some(77))
    );
    assert_eq!(net.server(0).clients_remembered(pid), Some(1));
    net.run(4000);
    assert_eq!(net.server(0).clients_remembered(pid), Some(1));
    net.run(7000);
    assert_eq!(net.server(0).clients_remembered(pid), Some(0));
    assert_eq!(committed(answer(&mut net, p(0), sent, 100)), (2, Some(77)));
    let earlier = answer(
        &mut net,
        p(0),
        commit_of(pid, 1, (7, 1), first, Some(71)),
        100,
    );
    assert_eq!(rejected(&earlier), Some(CommitRejection::Superseded));
    // Another commit on that base is too old.
    let other = answer(
        &mut net,
        p(0),
        commit_of(pid, 1, (9, 1), first, Some(91)),
        100,
    );
    assert_eq!(rejected(&other), Some(CommitRejection::BaseTooOld));
}

/// An entry of the old file damaged on the only member: reading that version is
/// answered `Rejected` with `Io`, which a client takes as unavailable, and so is a
/// commit on it, which is worth sending again. Every other version reads, and a commit
/// on the head is added.
#[test]
fn an_old_entry_that_cannot_be_read_costs_that_version_alone() {
    let mut net = Net::new("old_entry_damaged", 1, sim_partition_config());
    let pid = net.create();
    let mut heads = vec![(1, None)];
    for n in 1..=12 {
        let head = *heads.last().unwrap();
        heads.push(committed(answer(
            &mut net,
            p(0),
            commit_of(pid, 1, (7, n), head, Some(u128::from(n))),
            100,
        )));
    }
    assert!(net.server(0).log_start(pid).unwrap() > 4);
    let old = net.dir.sub("partition-0").join(format!("{pid:016x}.old"));
    let mut bytes = std::fs::read(&old).unwrap();
    bytes[3 * 69 + 20] ^= 4;
    std::fs::write(&old, &bytes).unwrap();
    let get = |net: &mut Net, index: u64| {
        answer(
            net,
            p(0),
            Message::GetEntry {
                partition_id: pid,
                index,
            },
            50,
        )
    };
    assert_eq!(
        get(&mut net, 4),
        Message::Rejected {
            reason: crate::wire::RejectReason::Io
        }
    );
    for (index, root) in heads.iter().filter(|(index, _)| *index != 4) {
        assert_eq!(
            get(&mut net, *index),
            Message::Entry {
                index: *index,
                root: *root
            }
        );
    }
    let on_it = answer(
        &mut net,
        p(0),
        commit_of(pid, 1, (9, 1), heads[3], Some(91)),
        100,
    );
    assert_eq!(rejected(&on_it), Some(CommitRejection::Unavailable));
    let head = *heads.last().unwrap();
    committed(answer(
        &mut net,
        p(0),
        commit_of(pid, 1, (9, 2), head, Some(92)),
        100,
    ));
}

/// P1, a replica, knows every entry it holds is committed, and holds seven in memory,
/// one short of a move (`log_tail` 4). Chosen primary, it adds its no-op entry, the
/// eighth, and ticks while its `Append`s are lost. It moves nothing: a primary moves by
/// its own commit point, which starts at its log's start until the no-op is committed.
/// Moved by what it knew as a replica, the entries its commit point had still to walk
/// were gone when the no-op was acknowledged, and the server panicked. Then it commits,
/// and moves.
#[test]
fn a_new_primary_moves_nothing_past_its_own_commit_point() {
    let mut net = Net::new("new_primary_moves", 3, sim_partition_config());
    let pid = net.create();
    let mut head = (1, None);
    for n in 1..=10 {
        head = committed(answer(
            &mut net,
            p(0),
            commit_of(pid, 1, (7, n), head, Some(u128::from(n))),
            100,
        ));
    }
    net.run(300);
    assert_eq!(head.0, 11);
    assert_eq!(net.server(1).log_start(pid), Some(4));
    assert_eq!(net.log(1, pid).len(), 11);

    net.stop(0);
    let appends =
        |from: NodeId, _: NodeId, m: &Message| from == p(1) && matches!(m, Message::Append { .. });
    net.run_losing(1600, appends);
    let (_, epoch, primary) = net.locate();
    assert_eq!((epoch, primary), (2, Some(p(1))));
    assert_eq!(net.log(1, pid).len(), 12, "the no-op entry");
    assert_eq!(net.server(1).log_start(pid), Some(4), "nothing moved");

    net.run(300);
    let head = committed(answer(
        &mut net,
        p(1),
        commit_of(pid, epoch, (7, 11), (12, head.1), Some(11)),
        300,
    ));
    assert_eq!(head.0, 13);
    // Moved once the no-op was committed: all but the last four of twelve.
    assert_eq!(net.server(1).log_start(pid), Some(8));
    assert_eq!(net.log(2, pid), net.log(1, pid));
}

/// A log marked failed, as a move that failed after its rename leaves it, stops the
/// server at the next sync point, though nothing is left to sync: its held messages
/// are dropped, and nothing more is answered.
#[test]
fn a_log_marked_failed_stops_the_server_at_the_next_sync() {
    let mut net = Net::new("log_marked_failed", 1, sim_partition_config());
    let pid = net.create();
    let server = net.servers[0].as_mut().unwrap();
    assert!(server.begin_sync().unwrap().is_none(), "nothing to sync");
    server.fail_log(pid);
    let err = server.begin_sync().unwrap_err();
    assert!(err.to_string().contains("sync of its log failed"), "{err}");
}

/// Searches waiting for the next tick are as many as `max_queue` at most (2 here): a
/// third commit whose search would wait is `Busy`. The two share each tick's budget of
/// 16 entries, 8 each, so the first, 24 entries from the head, is still searching
/// after two ticks; with a whole budget each it would have ended. Both then find
/// nothing of theirs, and are added.
#[test]
fn searches_waiting_are_bounded_and_share_each_tick() {
    let config = PartitionServerConfig {
        max_queue: 2,
        ..sim_partition_config()
    };
    let mut net = Net::new("searches_bounded", 1, config);
    let pid = net.create();
    let first = (1, None);
    // Commits of clients 7 and 8 on the first entry, then forty that keep the root.
    committed(answer(
        &mut net,
        p(0),
        commit_of(pid, 1, (7, 1), first, None),
        100,
    ));
    let c8 = committed(answer(
        &mut net,
        p(0),
        commit_of(pid, 1, (8, 1), first, None),
        100,
    ));
    for n in 1..=40 {
        committed(answer(
            &mut net,
            p(0),
            commit_of(pid, 1, (9, n), first, None),
            100,
        ));
    }
    // Each on a base 40 entries from the head, so that no search ends on arrival. The
    // first takes the tick's budget, the second waits with none, and the third finds
    // no room. Delivered to the worker too, so that a search that ends is answered.
    let at_p0 = |_: NodeId, to: NodeId, _: &Message| to == p(0) || to.0 >= 1 << 32 || to == CLIENT;
    let base = (c8.0, None);
    let again = |net: &mut Net, client: u64| {
        let id = net.send(p(0), commit_of(pid, 1, (client, 2), base, None));
        net.deliver(at_p0);
        id
    };
    let a = again(&mut net, 7);
    let b = again(&mut net, 8);
    let busy = again(&mut net, 10);
    assert!(net.replies(a).is_empty() && net.replies(b).is_empty());
    assert_eq!(
        net.replies(busy).iter().map(rejected).collect::<Vec<_>>(),
        [Some(CommitRejection::Busy)]
    );
    for _ in 0..2 {
        net.tick(25);
        net.deliver(at_p0);
    }
    assert!(net.replies(a).is_empty() && net.replies(b).is_empty());
    net.run(300);
    // Nothing of theirs after the base: evaluated on it, the head's root, and added.
    for id in [a, b] {
        assert!(
            matches!(net.replies(id).as_slice(), [Message::Committed { .. }]),
            "{:?}",
            net.replies(id)
        );
    }
}

/// A client that only sends commits found in the log, or rejected `Busy`, is not
/// remembered: only one with something answered or queued changes an answer.
#[test]
fn a_client_with_nothing_queued_or_rejected_is_not_remembered() {
    let mut net = Net::new("client_not_remembered", 1, sim_partition_config());
    let pid = net.create();
    let first = (1, None);
    let sent = commit_of(pid, 1, (7, 1), first, Some(77));
    committed(answer(&mut net, p(0), sent.clone(), 100));
    net.run(11_000);
    assert_eq!(net.server(0).clients_remembered(pid), Some(0));
    // Sent again, found in the log: still none.
    committed(answer(&mut net, p(0), sent, 100));
    assert_eq!(net.server(0).clients_remembered(pid), Some(0));
}

/// The promises the lookup service asks server 0 for when partitions "a" and "b" are
/// created, taken from the queue.
fn two_promises(net: &mut Net) -> [Envelope; 2] {
    ["a", "b"].map(|name| {
        let create = Message::CreatePartition {
            name: name.to_string(),
            kind: "head-only".to_string(),
            caps: caps(),
        };
        net.send(NodeId::LOOKUP, create);
        net.deliver(|_, to, _| to == NodeId::LOOKUP);
        let at = net
            .queue
            .iter()
            .position(|s| s.out.to == p(0) && matches!(s.out.message, Message::Promise { .. }))
            .expect("a promise asked for");
        let Sent { from, out } = net.queue.remove(at);
        Envelope {
            from,
            request_id: out.request_id,
            message: out.message,
        }
    })
}

/// A new partition's log whose name cannot be made durable stops the server before it
/// answers for the partition: at the end of a sync in flight meanwhile, and at the
/// next to begin.
#[test]
fn a_new_log_whose_name_may_be_lost_stops_the_server() {
    let mut net = Net::new("log_name_failed", 1, sim_partition_config());
    let [first, second] = two_promises(&mut net);
    let dir = net.dir.path().join("partition-0");
    let now = Time(net.now);
    let server = net.servers[0].as_mut().unwrap();
    let mut out = Outbox::new();
    server.handle(first, now, &mut out);
    let job = server.begin_sync().unwrap().expect("a vote to sync");
    failing_syncs::fail(&dir);
    server.handle(second, now, &mut out);
    failing_syncs::heal(&dir);
    assert!(server.end_sync(job.run()).is_err());
    assert!(server.begin_sync().is_err());
}

/// A start makes every name in the server's directory durable before it deletes or
/// renames anything there, and then the name of a log whose creation it finishes.
#[test]
fn a_start_makes_the_names_of_its_logs_durable() {
    let mut net = Net::new("log_names_open", 1, sim_partition_config());
    let pid = net.create();
    net.stop(0);
    let dir = net.dir.path().join("partition-0");
    let log = dir.join(crate::partition::log_file_name(pid));
    let tmp = log.with_extension(crate::partition::TEMPORARY_EXTENSION);
    assert!(pending(&dir).is_empty());

    // The rename undone, and a creation cut short beside it.
    std::fs::rename(&log, &tmp).unwrap();
    let torn = dir.join(crate::partition::log_file_name(pid + 1));
    let torn = torn.with_extension(crate::partition::TEMPORARY_EXTENSION);
    std::fs::write(&torn, b"").unwrap();
    crate::service::names::created(&tmp);
    failing_syncs::fail(&dir);
    let config = sim_partition_config();
    let registry = crate::model::registry();
    let opened = PartitionServer::open(
        &dir,
        config,
        p(0),
        NodeId::LOOKUP,
        net.host.clone(),
        registry,
    );
    failing_syncs::heal(&dir);
    assert!(opened.is_err());
    assert!(tmp.exists() && torn.exists() && !log.exists());

    net.start(0);
    assert!(log.exists() && !tmp.exists() && !torn.exists());
    assert!(pending(&dir).is_empty());
}

/// A commit is refused for good if its blocks were written for another group than the
/// partition's, or for no group. The same proposal is committed when it names the
/// partition's own group.
#[test]
fn a_commit_for_another_group_is_refused() {
    let mut net = Net::new("commit_group", 3, sim_partition_config());
    let pid = net.create();
    for (n, named) in [(1, 0), (2, 2), (3, u32::MAX), (4, 1)] {
        let mut message = commit_of(pid, 1, (7, n), (1, None), Some(77));
        let Message::Commit { group, .. } = &mut message else {
            unreachable!();
        };
        *group = named;
        let reply = answer(&mut net, p(0), message, 200);
        if named == 1 {
            assert_eq!(committed(reply), (2, Some(77)));
        } else {
            assert_eq!(rejected(&reply), Some(CommitRejection::WrongGroup));
            assert_eq!(net.log(0, pid).len(), 1);
        }
    }
    assert!(!CommitRejection::WrongGroup.is_retryable());
}

/// The lookup service asks for a line. The entry that moves it waits for the commit being
/// evaluated, goes ahead of the queued ones, and repeats the root. Each answer to the service
/// gives the line of the last committed entry. Later entries repeat the line, a new primary's
/// included.
#[test]
fn a_line_is_added_between_commits_and_kept() {
    let mut net = Net::new("line_entry", 3, sim_partition_config());
    let pid = net.create();
    let ask = |net: &mut Net, to: NodeId, epoch: u64, line: u64| {
        net.ask_line(to, pid, epoch, line);
    };
    let is_answer = |m: &Message| matches!(m, Message::LineMoved { .. });
    let answers = |net: &mut Net| -> Vec<Message> {
        let (found, rest) = (net.queue.drain(..)).partition(|s| is_answer(&s.out.message));
        net.queue = rest;
        let found: Vec<Sent> = found;
        found.into_iter().map(|s| s.out.message).collect()
    };
    let moved = |line| Message::LineMoved {
        partition_id: pid,
        line,
        cut: 0,
    };
    let lines = |net: &Net, i: usize| -> Vec<(u64, Option<u128>)> {
        net.log(i, pid).iter().map(|e| (e.line, e.root)).collect()
    };

    // One commit is being evaluated and one is queued.
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    let c2 = net.send(p(0), commit(pid, 1, 2, (2, Some(77)), 78));
    net.deliver(|_, to, _| to == p(0));
    ask(&mut net, p(0), 1, 40);
    net.deliver(|from, to, _| from == NodeId::LOOKUP && to == p(0));
    assert_eq!(lines(&net, 0), [(0, None)]);
    // The verdict comes, and no replica answers: the line's entry waits for the commit.
    let held = |_: NodeId, to: NodeId, m: &Message| to != p(1) && to != p(2) && !is_answer(m);
    net.deliver(held);
    assert_eq!(lines(&net, 0), [(0, None), (0, Some(77))]);
    net.deliver(|_, _, m| !is_answer(m));
    assert_eq!(net.replies(c1).len(), 1);
    assert_eq!(answers(&mut net), [moved(0)]);
    let log = [(0, None), (0, Some(77)), (40, Some(77))];
    assert_eq!(lines(&net, 0)[..3], log);
    net.run(500);
    assert_eq!(net.replies(c2).len(), 1);

    // The same line again, and a lower one: answered, and no entry is added.
    let length = net.log(0, pid).len();
    for line in [40, 12] {
        ask(&mut net, p(0), 1, line);
        net.deliver(|_, _, m| !is_answer(m));
        assert_eq!(answers(&mut net), [moved(40)]);
    }
    // Another epoch's request is not for this primary.
    ask(&mut net, p(0), 2, 90);
    net.deliver(|_, _, m| !is_answer(m));
    assert_eq!((answers(&mut net), net.log(0, pid).len()), (vec![], length));

    // A higher line whose entry reaches no replica. The answers give the one before, and so
    // does an answer to one that is higher still.
    for line in [50, 50, 60] {
        ask(&mut net, p(0), 1, line);
        net.deliver(held);
    }
    assert_eq!(net.log(0, pid).len(), length + 1);
    assert_eq!(answers(&mut net), [moved(40), moved(40), moved(40)]);

    // The primary stops, and the next one's entries have the committed line.
    net.lose(|_, to, _| to == p(1) || to == p(2));
    net.stop(0);
    net.run(5000);
    let (_, epoch, primary) = net.locate();
    assert!(epoch > 1 && primary != Some(p(0)));
    let log = net.log(1, pid);
    assert_eq!(log.last().unwrap().line, 40);
    assert!(log.is_sorted_by_key(|e| e.line));
    assert_eq!(net.log(2, pid), log);
}

/// `message`, a commit, with `block` as the oldest block it wrote to.
fn from_block(message: Message, block: u64) -> Message {
    match message {
        Message::Commit {
            partition_id,
            epoch,
            commit_id,
            base_index,
            base_root,
            root,
            group,
            ..
        } => Message::Commit {
            partition_id,
            epoch,
            commit_id,
            base_index,
            base_root,
            root,
            group,
            oldest: Some(block),
        },
        other => panic!("not a commit: {other:?}"),
    }
}

/// The line is the first block that is safe. A commit whose oldest block is below it is
/// refused for good, and adds nothing. The head gives the line to clients.
#[test]
fn a_commit_from_below_the_line_is_refused() {
    let mut net = Net::new("commit_expired", 3, sim_partition_config());
    let pid = net.create();
    net.ask_line(p(0), pid, 1, 40);
    net.run(200);
    let base = (2, None);
    for (n, block) in [(1, 0), (2, 39)] {
        let message = from_block(commit(pid, 1, n, base, 77), block);
        let reply = answer(&mut net, p(0), message, 200);
        assert_eq!(rejected(&reply), Some(CommitRejection::Expired));
        assert_eq!(net.log(0, pid).len(), 2);
    }
    assert!(!CommitRejection::Expired.is_retryable());
    let kept = from_block(commit(pid, 1, 3, base, 77), 40);
    assert_eq!(committed(answer(&mut net, p(0), kept, 200)).0, 3);
    // A commit that wrote nothing, such as one of an empty tree, has no oldest block.
    let nothing = commit_of(pid, 1, (7, 4), (3, Some(77)), None);
    assert_eq!(committed(answer(&mut net, p(0), nothing, 200)), (4, None));
    let head = Message::GetHead { partition_id: pid };
    let reply = answer(&mut net, p(0), head, 200);
    assert!(matches!(reply, Message::Head { line: 40, .. }));

    // It is refused as it arrives, and does not wait for the commit being evaluated.
    net.hung_workers = true;
    net.send(p(0), from_block(commit(pid, 1, 5, (4, None), 78), 40));
    let late = net.send(
        p(0),
        from_block(commit_of(pid, 1, (8, 1), (4, None), None), 39),
    );
    net.deliver(|_, to, _| to == p(0) || to == CLIENT);
    let replies: Vec<_> = net.replies(late).iter().map(rejected).collect();
    assert_eq!(replies, [Some(CommitRejection::Expired)]);
}

/// The line moves after commits have arrived. The one being evaluated was checked against
/// the old line and is added before the new one. One that is queued is checked again once
/// the line has moved, and so is one that arrives before the line's entry is committed.
#[test]
fn a_line_that_moves_while_a_commit_waits_refuses_it() {
    let mut net = Net::new("line_while_waiting", 3, sim_partition_config());
    let pid = net.create();
    let c1 = net.send(p(0), from_block(commit(pid, 1, 1, (1, None), 77), 30));
    let c2 = net.send(p(0), from_block(commit(pid, 1, 2, (1, None), 78), 30));
    net.deliver(|_, to, _| to == p(0));
    net.ask_line(p(0), pid, 1, 40);
    net.deliver(|from, to, _| from == NodeId::LOOKUP && to == p(0));
    // The first commit's entry is committed. The line's is added, and reaches no replica.
    let line_held = |_: NodeId, to: NodeId, m: &Message| {
        let line = |e: &LogEntry| e.line == 40;
        let holds = matches!(m, Message::Append { entries, .. } if entries.iter().any(line));
        !((to == p(1) || to == p(2)) && holds)
    };
    net.deliver(line_held);
    assert_eq!(net.log(0, pid).last().unwrap().line, 40);
    assert_eq!(net.replies(c1).len(), 1);
    let c3 = net.send(
        p(0),
        from_block(commit_of(pid, 1, (8, 1), (2, Some(77)), None), 39),
    );
    net.deliver(line_held);
    assert_eq!((net.replies(c2), net.replies(c3)), (vec![], vec![]));
    net.run(300);
    committed(net.replies(c1).pop().unwrap());
    for id in [c2, c3] {
        let replies: Vec<_> = net.replies(id).iter().map(rejected).collect();
        assert_eq!(replies, [Some(CommitRejection::Expired)]);
    }
    assert_eq!(net.log(0, pid).len(), 3);
}

/// A commit that was added before the line moved is answered `Committed` when it is sent
/// again, however far the line has moved since. A new primary answers it so too.
#[test]
fn a_commit_that_was_added_is_never_expired() {
    let mut net = Net::new("added_not_expired", 3, sim_partition_config());
    let pid = net.create();
    let sent = |epoch: u64| from_block(commit(pid, epoch, 1, (1, None), 77), 30);
    let entry = committed(answer(&mut net, p(0), sent(1), 200));
    net.ask_line(p(0), pid, 1, 40);
    net.run(200);
    assert_eq!(net.log(0, pid).last().unwrap().line, 40);
    assert_eq!(committed(answer(&mut net, p(0), sent(1), 200)), entry);

    net.stop(0);
    net.run(3000);
    let (_, epoch, primary) = net.locate();
    let primary = primary.expect("a primary");
    assert_ne!(primary, p(0));
    assert_eq!(
        committed(answer(&mut net, primary, sent(epoch), 200)),
        entry
    );
}

/// The primary stops just after the line's entry is committed. The next primary refuses a
/// commit from below that line, though the lookup service has not asked it for any: the
/// line comes from the log.
#[test]
fn a_new_primary_keeps_to_the_line_in_its_log() {
    let mut net = Net::new("line_then_primary", 3, sim_partition_config());
    let pid = net.create();
    net.ask_line(p(0), pid, 1, 40);
    net.deliver_all();
    net.stop(0);
    net.run(3000);
    let (_, epoch, primary) = net.locate();
    let primary = primary.expect("a primary");
    assert_ne!(primary, p(0));
    let old = from_block(commit(pid, epoch, 1, (2, None), 77), 39);
    let reply = answer(&mut net, primary, old, 200);
    assert_eq!(rejected(&reply), Some(CommitRejection::Expired));
}

/// The primary stops just before the line's entry leaves it, with a commit from below the
/// line in the log of one replica and not yet committed. The next primary commits that
/// commit. It takes the line only after that, so everything before the line's entry was
/// added before the clean-up looks at the partition.
#[test]
fn an_entry_a_new_primary_commits_comes_before_the_line() {
    let mut net = Net::new("primary_then_line", 3, sim_partition_config());
    let pid = net.create();
    let sent = |epoch: u64| from_block(commit(pid, epoch, 1, (1, None), 77), 30);
    let first = net.send(p(0), sent(1));
    // It reaches P1's log, and P1's answer is lost.
    net.deliver(|from, to, m| {
        to != p(2) && !(from == p(1) && matches!(m, Message::Appended { .. }))
    });
    net.lose(|_, _, _| true);
    assert_eq!(net.log(1, pid).last().unwrap().root, Some(77));
    assert!(net.replies(first).is_empty());
    net.ask_line(p(0), pid, 1, 40);
    net.deliver(|from, to, _| from == NodeId::LOOKUP && to == p(0));
    net.stop(0);

    // P1 is chosen. Asked for the line before it is ready, it does nothing.
    let lost =
        |_: NodeId, to: NodeId, m: &Message| to == p(2) && matches!(m, Message::Append { .. });
    net.run_losing(3000, lost);
    let (_, epoch, primary) = net.locate();
    assert_eq!(primary, Some(p(1)));
    net.ask_line(p(1), pid, epoch, 40);
    net.deliver(|from, to, _| from == NodeId::LOOKUP && to == p(1));
    assert_eq!(net.log(1, pid).last().unwrap().line, 0);
    net.run(500);
    net.ask_line(p(1), pid, epoch, 40);
    net.run(500);
    let log: Vec<_> = (net.log(1, pid).iter()).map(|e| (e.root, e.line)).collect();
    assert_eq!(log[1..], [(Some(77), 0), (Some(77), 0), (Some(77), 40)]);
    // Its client learns that it was added.
    let again = answer(&mut net, p(1), sent(epoch), 200);
    assert_eq!(committed(again), (2, Some(77)));
    let next = from_block(commit(pid, epoch, 2, (2, Some(77)), 78), 30);
    let reply = answer(&mut net, p(1), next, 200);
    assert_eq!(rejected(&reply), Some(CommitRejection::Expired));
}

/// A merged tree names the oldest block that the worker wrote it to. One from below the
/// line is not added. The client's own blocks are safe, so its commit may be sent again,
/// and a new merge of it is added.
#[test]
fn a_merged_tree_from_below_the_line_is_not_added() {
    let mut net = Net::new("merged_expired", 3, sim_partition_config());
    let pid = net.create();
    net.ask_line(p(0), pid, 1, 40);
    net.run(200);
    net.hung_workers = true;
    let sent = || from_block(commit(pid, 1, 1, (2, None), 77), 41);
    let mut merged = |oldest: u64| {
        let id = net.send(p(0), sent());
        net.deliver(|_, to, _| to == p(0));
        let is_job = |s: &Sent| matches!(s.out.message, Message::Evaluate { .. });
        let job = net.queue.iter().position(is_job).expect("a job");
        let job = net.queue.remove(job);
        let Message::Evaluate { job: number, .. } = job.out.message else {
            unreachable!();
        };
        let verdict = Message::Verdict {
            job: number,
            outcome: Outcome::Merged {
                root: Some(90),
                oldest: Some(oldest),
            },
        };
        let out = Outgoing {
            to: p(0),
            request_id: number,
            message: verdict,
        };
        net.push(job.out.to, vec![out]);
        net.run(200);
        net.replies(id).pop().expect("an answer")
    };
    assert_eq!(rejected(&merged(39)), Some(CommitRejection::Unavailable));
    assert_eq!(committed(merged(40)), (3, Some(90)));
}

/// Asks the primary `to` for a cut, and lets the entry that holds it be committed.
fn cut(net: &mut Net, to: NodeId, pid: u64, epoch: u64, cut: u64) {
    net.ask_bounds(to, pid, epoch, (0, cut));
    net.run(300);
}

/// The cut goes into the log as the line does, and every later entry repeats it. The versions
/// before it are answered `Reclaimed`, by index and by time. The entries themselves are still
/// given. A cut past the head is not of this log and is left out.
#[test]
fn versions_before_the_cut_are_not_given() {
    let mut net = Net::new("cut_entry", 3, sim_partition_config());
    let pid = net.create();
    for (n, base) in [(1, (1, None)), (2, (2, Some(77))), (3, (3, Some(78)))] {
        let message = commit(pid, 1, n, base, 76 + u128::from(n));
        committed(answer(&mut net, p(0), message, 200));
        net.run(1000);
    }
    net.ask_bounds(p(0), pid, 1, (40, 3));
    net.run(300);
    let last = *net.log(0, pid).last().unwrap();
    assert_eq!((last.index, last.root), (5, Some(79)));
    assert_eq!((last.line, last.cut), (40, 3));
    // A lower one changes nothing, and neither does one that no version has.
    for bounds in [(0, 2), (0, 9)] {
        net.ask_bounds(p(0), pid, 1, bounds);
        net.run(300);
        assert_eq!(net.log(0, pid).len(), 5);
    }
    let after = net.log(0, pid);
    let entry = |index| Message::GetEntry {
        partition_id: pid,
        index,
    };
    for index in 0..3 {
        let root = [None, None, Some(77)][index as usize];
        let reply = answer(&mut net, p(0), entry(index), 50);
        assert_eq!(reply, Message::Reclaimed { index, root });
    }
    for (index, root) in [(3, 78), (4, 79), (5, 79)] {
        let root = Some(root);
        let reply = answer(&mut net, p(0), entry(index), 50);
        assert_eq!(reply, Message::Entry { index, root });
    }
    assert_eq!(answer(&mut net, p(0), entry(6), 50), Message::NotFound);
    let at = |time| Message::GetVersion {
        partition_id: pid,
        time,
    };
    let early = answer(&mut net, p(0), at(after[1].time), 50);
    let (index, root) = (2, Some(77));
    assert_eq!(early, Message::Reclaimed { index, root });
    let kept = answer(&mut net, p(0), at(after[2].time), 50);
    assert!(matches!(kept, Message::Entry { index: 3, .. }));
    let entries = Message::GetEntries {
        partition_id: pid,
        from: 1,
        most: u64::MAX,
    };
    let reply = answer(&mut net, p(0), entries, 50);
    let (head, cut) = (5, 3);
    assert_eq!(
        reply,
        Message::Entries {
            head,
            cut,
            entries: after
        }
    );
    let head = answer(&mut net, p(0), Message::GetHead { partition_id: pid }, 50);
    assert!(matches!(
        head,
        Message::Head {
            line: 40,
            cut: 3,
            ..
        }
    ));

    // A new primary repeats it.
    net.stop(0);
    net.run(3000);
    let (_, _, primary) = net.locate();
    let i = (0..3).find(|&i| Some(p(i)) == primary).unwrap();
    assert_eq!(net.log(i, pid).last().unwrap().cut, 3);
    let reply = answer(&mut net, p(i), entry(2), 50);
    assert_eq!(reply, Message::Reclaimed { index, root });
    let two = Message::GetEntries {
        partition_id: pid,
        from: 2,
        most: 2,
    };
    let Message::Entries { entries, .. } = answer(&mut net, p(i), two, 50) else {
        panic!("no entries");
    };
    assert_eq!(entries.iter().map(|e| e.index).collect::<Vec<_>>(), [2, 3]);
}

/// A commit built on a version before the cut is `BaseTooOld`, also at a new primary, which
/// does not know how long ago the base was replaced. One whose base has the head's root is
/// added all the same. A commit that was added before is still `Committed`.
#[test]
fn a_commit_on_a_version_before_the_cut_is_refused() {
    let mut net = Net::new("cut_base", 3, sim_partition_config());
    let pid = net.create();
    let first = |epoch| commit(pid, epoch, 1, (1, None), 77);
    let entry = committed(answer(&mut net, p(0), first(1), 200));
    let second = commit_of(pid, 1, (7, 2), (2, Some(77)), None);
    committed(answer(&mut net, p(0), second, 200));
    cut(&mut net, p(0), pid, 1, 3);
    net.stop(0);
    net.run(3000);
    let (_, epoch, primary) = net.locate();
    let primary = primary.unwrap();
    let late = commit(pid, epoch, 3, (2, Some(77)), 80);
    let reply = answer(&mut net, primary, late, 200);
    assert_eq!(rejected(&reply), Some(CommitRejection::BaseTooOld));
    // The head is the empty tree again, as the first entry was. The worker is not told of the
    // versions in between, since they are gone.
    let same = commit_of(pid, epoch, (7, 4), (1, None), Some(81));
    net.hung_workers = true;
    net.send(primary, same.clone());
    net.deliver(|_, to, _| to == primary);
    let told: Vec<usize> = (net.queue.iter())
        .filter_map(|s| match &s.out.message {
            Message::Evaluate { between, .. } => between.as_ref().map(Vec::len),
            _ => None,
        })
        .collect();
    assert_eq!(told, [0]);
    // While that one is evaluated, a late one is refused as it arrives.
    let late = commit_of(pid, epoch, (8, 1), (2, Some(77)), Some(80));
    let late = net.send(primary, late);
    net.deliver(|_, to, _| to == primary || to == CLIENT);
    let replies: Vec<_> = net.replies(late).iter().map(rejected).collect();
    assert_eq!(replies, [Some(CommitRejection::BaseTooOld)]);
    net.hung_workers = false;
    assert_eq!(committed(answer(&mut net, primary, same, 200)).1, Some(81));
    assert_eq!(
        committed(answer(&mut net, primary, first(epoch), 200)),
        entry
    );
}

/// The cut moves past the base of a commit that waits in the queue. The commit is refused
/// when its turn comes, and is not given to a worker that could not read its base.
#[test]
fn a_cut_that_moves_while_a_commit_waits_refuses_it() {
    let mut net = Net::new("cut_while_waiting", 3, sim_partition_config());
    let pid = net.create();
    let c1 = net.send(p(0), commit(pid, 1, 1, (1, None), 77));
    let c2 = net.send(p(0), commit_of(pid, 1, (8, 1), (1, None), Some(78)));
    net.deliver(|_, to, _| to == p(0));
    // Only the first commit's entry can be the cut, and it is not there when this is asked.
    net.ask_bounds(p(0), pid, 1, (0, 2));
    net.deliver(|from, to, _| from == NodeId::LOOKUP && to == p(0));
    net.ask_bounds(p(0), pid, 1, (40, 1));
    net.deliver(|from, to, _| from == NodeId::LOOKUP && to == p(0));
    let is_first = |m: &Message| {
        matches!(
            m,
            Message::Evaluate {
                base_index: 1,
                job: 1,
                ..
            }
        )
    };
    assert!(net.queue.iter().any(|s| is_first(&s.out.message)));
    let held = |_: NodeId, to: NodeId, m: &Message| {
        let line = |e: &LogEntry| e.line == 40;
        let holds = matches!(m, Message::Append { entries, .. } if entries.iter().any(line));
        !((to == p(1) || to == p(2)) && holds)
    };
    // The first commit is added, and the line's entry waits for the replicas. The cut can be
    // asked for by now.
    net.deliver(held);
    assert_eq!(net.replies(c1).len(), 1);
    net.ask_bounds(p(0), pid, 1, (0, 2));
    net.deliver(|from, to, _| from == NodeId::LOOKUP && to == p(0));
    net.run(300);
    let replies: Vec<_> = net.replies(c2).iter().map(rejected).collect();
    assert_eq!(replies, [Some(CommitRejection::BaseTooOld)]);
    assert_eq!(net.log(0, pid).last().unwrap().cut, 2);
}
