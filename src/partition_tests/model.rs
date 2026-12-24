//! The model test with faults: several clients commit to one `named` partition,
//! some on hosted threads so that their transactions truly interleave, while the
//! network drops, delays, duplicates and reorders frames, and partition servers,
//! block servers and the lookup service stop and restart. A client resumes a commit
//! that ended in doubt, but not always before its next one, so that an earlier commit
//! is resumed after a later one. Some edits replace a record and some append to it,
//! so that appends from the same base are merged one after the other. After every
//! round the log and the head are checked against what the clients were told.
//!
//! The partition's line moves all the time, a fraction of a second behind the clients, so
//! that it passes blocks of transactions and commits still on their way. Every entry must
//! be of a commit that wrote nothing below the line held by the entry before it.
//!
//! The test's own waits, for the partition to open, for its head and for the clients
//! to end a round, are each bounded by [`PATIENCE`] of simulated time: the faults all
//! heal, so a wait that long means the partition is stuck, and the test fails saying
//! what it waited for instead of running for ever.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::support::{create, locate, rk};
use crate::block_store::{BlockKey, BlockStoreError, ClusterBlockStore};
use crate::btree::{BTree, BTreeError, RecordKey, Snapshot};
use crate::engine::Shape;
use crate::lookup::LookupConfig;
use crate::model::{self, named};
use crate::partition::{
    CommitError, CommitRejection, Head, PartitionClient, PartitionError, read_log, tree_config,
};
use crate::test_support::{
    Rng, SimCluster, partition_server_id, sim_client_config, sim_lookup_config,
    sim_partition_client_config, single_lookup_config, tiny_server_config,
};
use crate::transport::Endpoint;
use crate::transport::sim::{SimConfig, SimEndpoint};
use crate::wire::{LogEntry, Message, NodeId, Time, decode_frame, encode_frame};

/// Records are keyed `0..KEYS`, so commits often touch the same ones.
const KEYS: u128 = 6;

/// How long, in simulated time, the test waits for the partition or for its clients
/// before it fails. The longest such wait over seeds 0 to 99 was 4.5 seconds.
const PATIENCE: Duration = Duration::from_secs(60);

/// Fails the test once a wait that began at `since` has lasted longer than
/// [`PATIENCE`]. `what` says what was waited for.
fn check_patience(now: Time, since: Time, what: impl FnOnce() -> String) {
    let waited = now.since(since);
    assert!(
        waited <= PATIENCE,
        "waited {waited:?} of simulated time for {}",
        what()
    );
}

/// One commit's edit of one record.
#[derive(Debug, Clone)]
enum Edit {
    /// The record's new bytes, empty for a removed record.
    Set(Vec<u8>),
    /// Bytes appended, declared from `from`, the record's length in the base.
    Append { bytes: Vec<u8>, from: u64 },
}

/// What one commit changed.
type Changes = BTreeMap<u128, Edit>;

/// The records of one version.
type Contents = BTreeMap<u128, Vec<u8>>;

/// Everything the clients proposed and were told.
#[derive(Debug, Default)]
struct History {
    /// Every commit sent, by commit id.
    changes: BTreeMap<u64, Changes>,
    /// The index of the entry each commit sent was built on, by commit id.
    bases: BTreeMap<u64, u64>,
    /// The oldest block each commit sent wrote to, by commit id.
    oldest: BTreeMap<u64, Option<u64>>,
    /// Commits answered `Committed`, with their index.
    committed: Vec<(u64, u64)>,
    rejected: BTreeSet<u64>,
    in_doubt: BTreeSet<u64>,
    /// How many transactions ended each way: committed, rejected, in doubt, not sent;
    /// of the committed, how many were merged; of the rejected, how many were
    /// superseded; how many appends landed after bytes another commit appended
    /// since their base; and, of the rejected, how many were from below the line.
    counts: [u64; 8],
}

/// A client's partition client and tree.
struct Client {
    partitions: PartitionClient<SimEndpoint>,
    tree: BTree<ClusterBlockStore<SimEndpoint>>,
    group: u32,
    rng: Rng,
    /// Commits that ended in doubt, to resume.
    pending: Vec<crate::partition::PendingCommit>,
}

impl Client {
    /// Opens the partition, asking again while it is unavailable. `None` if the
    /// endpoint was closed first, as a stopped hosted thread's is: no simulated time
    /// passes for it, so nothing else would end the wait.
    fn new(partition: SimEndpoint, blocks: SimEndpoint, seed: u64) -> Option<Self> {
        // A short commit timeout, so that commits end in doubt during failovers.
        let config = crate::partition::PartitionClientConfig {
            commit_timeout: Duration::from_millis(800),
            ..sim_partition_client_config()
        };
        let clock = partition.clone();
        let started = clock.now();
        let mut partitions = PartitionClient::new(partition, NodeId::LOOKUP, config);
        let info = loop {
            match partitions.open("db") {
                Ok(info) => break info,
                Err(PartitionError::Unavailable) if clock.is_closed() => return None,
                Err(PartitionError::Unavailable) => {
                    check_patience(clock.now(), started, || {
                        format!("client {seed} to open the partition")
                    });
                }
                Err(err) => panic!("open: {err}"),
            }
        };
        let store = ClusterBlockStore::new(blocks, NodeId::LOOKUP, sim_client_config());
        let tree = BTree::open(store, None, tree_config(info.caps)).unwrap();
        Some(Self {
            partitions,
            tree,
            group: info.group,
            rng: Rng::new(seed),
            pending: Vec::new(),
        })
    }

    /// One transaction: resume a commit in doubt, or read the head, change one or two
    /// records, flush and commit. A new commit may go ahead of commits in doubt, up to
    /// two of them, and which one is resumed is chosen at random. Does nothing if a
    /// step fails before the commit is sent.
    fn transaction(&mut self, history: &Mutex<History>) {
        if !self.pending.is_empty() && (self.pending.len() >= 2 || self.rng.one_in(2)) {
            let i = self.rng.below(self.pending.len() as u64) as usize;
            let pending = self.pending.remove(i);
            let id = pending.commit_id();
            let root = pending.root();
            let result = self.partitions.resume(pending);
            self.settle(id, root, result, history);
            return;
        }
        let Ok(head) = self.partitions.head("db") else {
            return;
        };
        self.tree.reopen(head.root);
        self.tree.store().begin_work(self.group);
        let mut picked: BTreeMap<u128, Option<Vec<u8>>> = BTreeMap::new();
        for _ in 0..1 + self.rng.below(2) {
            let key = self.rng.below(KEYS as u64) as u128;
            let edit = if self.rng.one_in(3) {
                let n = 1 + self.rng.below(20) as usize;
                Some(self.rng.bytes(n))
            } else {
                None
            };
            picked.insert(key, edit);
        }
        // Each record is edited once, so its length before its edit is the base's.
        let mut changes = Changes::new();
        let mut declared = Vec::new();
        let mut applied = true;
        for (key, append) in picked {
            let Ok(len) = self.tree.record_len(rk(key)) else {
                applied = false;
                break;
            };
            let (edit, change, result) = match append {
                Some(bytes) => {
                    let result = self.tree.append(rk(key), &bytes);
                    let edit = Edit::Append { bytes, from: len };
                    (edit, model::Change::Appended { from: len }, result)
                }
                None => {
                    let bytes = if self.rng.one_in(8) {
                        Vec::new()
                    } else {
                        let n = 1 + self.rng.below(40) as usize;
                        self.rng.bytes(n)
                    };
                    let result = self.tree.replace(rk(key), 0, len, &bytes);
                    (Edit::Set(bytes), model::Change::Replaced, result)
                }
            };
            changes.insert(key, edit);
            declared.push((rk(key), change));
            if result.is_err() {
                applied = false;
                break;
            }
        }
        let flushed = applied
            && named::write_metadata(&mut self.tree, head.index, &declared).is_ok()
            && self.tree.flush().is_ok();
        if !flushed {
            self.tree.discard();
            history.lock().unwrap().counts[3] += 1;
            return;
        }
        let root = self.tree.root();
        let Ok(id) = self.partitions.next_commit_id() else {
            history.lock().unwrap().counts[3] += 1;
            return;
        };
        {
            let mut h = history.lock().unwrap();
            h.changes.insert(id, changes);
            h.bases.insert(id, head.index);
            h.oldest.insert(id, self.tree.store().written().oldest);
        }
        let result = self
            .partitions
            .commit("db", head, root, self.tree.store().written());
        self.settle(id, root, result, history);
    }

    fn settle(
        &mut self,
        id: u64,
        proposed: Option<BlockKey>,
        result: Result<Head, CommitError>,
        history: &Mutex<History>,
    ) {
        let mut h = history.lock().unwrap();
        match result {
            Ok(head) => {
                h.committed.push((id, head.index));
                h.in_doubt.remove(&id);
                h.counts[0] += 1;
                h.counts[4] += u64::from(head.root != proposed);
            }
            Err(CommitError::Rejected { reason, .. }) => {
                h.rejected.insert(id);
                h.in_doubt.remove(&id);
                h.counts[1] += 1;
                h.counts[5] += u64::from(reason == CommitRejection::Superseded);
                h.counts[7] += u64::from(reason == CommitRejection::Expired);
            }
            Err(CommitError::InDoubt(pending)) => {
                h.in_doubt.insert(id);
                h.counts[2] += 1;
                self.pending.push(pending);
            }
            Err(CommitError::Partition(err)) => panic!("commit {id:x}: {err}"),
        }
    }
}

/// Reads every record of the version `root` as a map, missing records left out.
fn contents(tree: &BTree<ClusterBlockStore<SimEndpoint>>, root: Option<u128>) -> Contents {
    let at = Snapshot::at(root.map(BlockKey::from_u128));
    let mut out = Contents::new();
    for key in 0..KEYS {
        let len = patiently(|| tree.record_len_at(at, rk(key)));
        if len > 0 {
            out.insert(key, patiently(|| tree.read_at(at, rk(key), 0, len)));
        }
    }
    out
}

/// Runs a read again while it fails `Unavailable`, as `check` does for the head: on
/// the faulty network every request of a read can be lost. Any other error, or ten
/// failures in a row, fails the test.
fn patiently<T>(read: impl Fn() -> Result<T, BTreeError>) -> T {
    for _ in 0..10 {
        match read() {
            Ok(value) => return value,
            Err(BTreeError::Store(BlockStoreError::Unavailable)) => {}
            Err(err) => panic!("read: {err}"),
        }
    }
    panic!("read: unavailable ten times in a row")
}

/// Checks the log of the current primary and its head against the history.
/// `checked` is how many entries earlier rounds checked in full.
fn check(
    c: &mut SimCluster,
    reader: &mut Client,
    history: &Mutex<History>,
    checked: &mut u64,
    context: &str,
) {
    let started = c.network.now();
    let head = loop {
        match reader.partitions.head("db") {
            Ok(head) => break head,
            Err(PartitionError::Unavailable) => {
                check_patience(c.network.now(), started, || {
                    format!("the partition's head: {context}")
                });
            }
            Err(err) => panic!("head: {err}: {context}"),
        }
    };
    let probe = c.endpoint();
    let (pid, _, primary) = locate(&probe, "db");
    let i = (0..c.partition_servers.len())
        .find(|&i| partition_server_id(i) == primary)
        .unwrap();
    let path = c.partition_server_dir(i).join(format!("{pid:016x}.log"));
    let (_, log) = read_log(&path).unwrap();
    assert!(log.len() as u64 >= head.index, "{context}");
    let committed: &[LogEntry] = &log[..head.index as usize];
    let h = history.lock().unwrap();

    // Every commit answered `Committed` is in the log exactly once, where it was
    // said to be: none is lost by a change of primary.
    let mut seen = BTreeSet::new();
    // The last seq of each client in the log so far.
    let mut last_seq: BTreeMap<u64, u64> = BTreeMap::new();
    let mut line = 0;
    for entry in committed {
        assert!(entry.line >= line, "entry {}: {context}", entry.index);
        let before = std::mem::replace(&mut line, entry.line);
        if entry.is_no_op() {
            continue;
        }
        // A block below the line may be deleted before this entry is looked at.
        assert!(
            h.oldest[&entry.commit_id].is_none_or(|block| block >= before),
            "entry {} wrote below the line {before}: {context}",
            entry.index
        );
        assert!(
            seen.insert(entry.commit_id),
            "{:x} twice: {context}",
            entry.commit_id
        );
        assert!(h.changes.contains_key(&entry.commit_id), "{context}");
        // Nothing from a rejected commit is in the head.
        assert!(!h.rejected.contains(&entry.commit_id), "{context}");
        // A client's commits are added in the order it made them: an earlier one
        // resumed after a later one is superseded, not added after it.
        let (client, seq) = (entry.commit_id >> 32, entry.commit_id & 0xffff_ffff);
        let last = last_seq.insert(client, seq);
        assert!(
            last.is_none_or(|last| last < seq),
            "{:x} after seq {last:?}: {context}",
            entry.commit_id
        );
    }
    for &(id, index) in &h.committed {
        assert!(index <= head.index, "{context}");
        assert_eq!(committed[index as usize - 1].commit_id, id, "{context}");
    }
    assert_eq!(
        head.root.map(BlockKey::as_u128),
        committed.last().and_then(|e| e.root)
    );

    // Each entry's tree is the one before with its commit's changes, and its write
    // set names exactly those records, an append from the record's length in the
    // entry before, where its bytes landed. So the head is the model with the log's
    // commits applied in order, appends after whatever was committed first, and a
    // commit in doubt is wholly in or wholly out. An append lands only after a record
    // that still starts with the bytes its base had: one whose base's bytes another
    // commit replaced or cut is a conflict, not a merge.
    let mut model = Contents::new();
    // The records as of each entry, by index, from the empty partition at 0.
    let mut versions = vec![model.clone()];
    for entry in &committed[..*checked as usize] {
        if !entry.is_no_op() {
            apply(&mut model, &h.changes[&entry.commit_id]);
        }
        versions.push(model.clone());
    }
    let changes = h.changes.clone();
    let bases = h.bases.clone();
    drop(h);
    let mut landed_later = 0;
    for entry in &committed[*checked as usize..] {
        if entry.is_no_op() {
            versions.push(model.clone());
            continue;
        }
        let ctx = format!("entry {}: {context}", entry.index);
        let declared = &changes[&entry.commit_id];
        let base = &versions[bases[&entry.commit_id] as usize];
        let expected: Vec<(RecordKey, model::Change)> = declared
            .iter()
            .map(|(&key, edit)| {
                let change = match edit {
                    Edit::Set(_) => model::Change::Replaced,
                    Edit::Append { from, .. } => {
                        let record = model.get(&key).map_or(&[][..], Vec::as_slice);
                        let kept = base.get(&key).map_or(&[][..], Vec::as_slice);
                        assert_eq!(kept.len() as u64, *from, "record {key}: {ctx}");
                        assert!(
                            record.starts_with(kept),
                            "record {key}: an append merged after its base's bytes were changed: {ctx}"
                        );
                        let now = record.len() as u64;
                        landed_later += u64::from(now != *from);
                        model::Change::Appended { from: now }
                    }
                };
                (rk(key), change)
            })
            .collect();
        apply(&mut model, declared);
        versions.push(model.clone());
        assert_eq!(contents(&reader.tree, entry.root), model, "{ctx}");
        let at = Snapshot::at(entry.root.map(BlockKey::from_u128));
        let len = patiently(|| reader.tree.record_len_at(at, named::WRITE_SET));
        let bytes = patiently(|| reader.tree.read_at(at, named::WRITE_SET, 0, len));
        assert_eq!(bytes, model::encode_write_set(&expected), "{ctx}");
    }
    history.lock().unwrap().counts[6] += landed_later;
    assert_eq!(
        contents(&reader.tree, head.root.map(BlockKey::as_u128)),
        model,
        "head: {context}"
    );
    *checked = head.index;
}

fn apply(model: &mut Contents, changes: &Changes) {
    for (&key, edit) in changes {
        match edit {
            Edit::Set(bytes) if bytes.is_empty() => {
                model.remove(&key);
            }
            Edit::Set(bytes) => {
                model.insert(key, bytes.clone());
            }
            Edit::Append { bytes, .. } => model.entry(key).or_default().extend(bytes),
        }
    }
}

/// A client on a hosted thread. Each `Ping` from the test starts a round of
/// `per_round` transactions, and a `Pong` with the same token says it is done.
fn hosted_client(
    a: SimEndpoint,
    b: SimEndpoint,
    seed: u64,
    per_round: usize,
    history: Arc<Mutex<History>>,
) {
    let control = a.clone();
    let Some(mut client) = Client::new(a, b, seed) else {
        return;
    };
    let mut done = None;
    loop {
        let Some((sender, frame)) = control.recv(Duration::from_secs(3600)) else {
            if control.is_closed() {
                return;
            }
            continue;
        };
        let Ok(frame) = decode_frame(&frame) else {
            continue;
        };
        let Message::Ping { token } = frame.message else {
            continue;
        };
        if done != Some(token) {
            for _ in 0..per_round {
                client.transaction(&history);
            }
            done = Some(token);
        }
        let pong = Message::Pong { token };
        control.send(sender, encode_frame(frame.request_id, control.id(), &pong));
    }
}

#[test]
fn the_model_with_faults() {
    let mut totals = [0u64; 8];
    for seed in 0..3u64 {
        run_model(seed, false, &mut totals);
    }
    // Merges, conflicts, commits in doubt, superseded commits, appends grafted after
    // other appends and commits from below the line all happened.
    assert!(
        [1, 2, 4, 5, 6, 7].iter().all(|&i| totals[i] > 0),
        "{totals:?}"
    );
}

/// The model test in the single shape: one block server and one partition server,
/// each partition with one member, and the preset's heartbeat timeout. No server is
/// stopped, since that stops the system; every service crashes at random, losing the
/// unsynced tails of its files or keeping them, and starts again at once, and the
/// lookup service restarts now and then. After every round every commit answered
/// `Committed` is in the one member's log, and every entry's tree is what the history
/// says.
#[test]
fn the_model_in_the_single_shape() {
    let mut totals = [0u64; 8];
    let mut crashes = 0;
    for seed in 0..3u64 {
        crashes += run_model(seed, true, &mut totals);
    }
    assert!(crashes > 0, "no service crashed");
    // Merges, conflicts and appends grafted after other appends happened.
    assert!(
        totals[1] > 0 && totals[4] > 0 && totals[6] > 0,
        "{totals:?}"
    );
}

/// `config` with lines so close behind that they pass work still on its way.
fn with_lines(config: LookupConfig) -> LookupConfig {
    LookupConfig {
        max_open_age: Duration::from_millis(100),
        unfinished_for: Some(Duration::from_millis(50)),
        line_every: Duration::from_millis(50),
        ..config
    }
}

/// One seed of the model test, in the single shape or with four block servers and
/// three partition servers. Adds its counts to `totals` and returns how many times a
/// service crashed.
fn run_model(seed: u64, single: bool, totals: &mut [u64; 8]) -> u64 {
    {
        let crash_one_in = if single {
            crate::test_support::SINGLE_CRASH_ONE_IN
        } else {
            crate::test_support::CRASH_ONE_IN
        };
        let mut sim = SimConfig::crashing(seed, crash_one_in);
        if seed % 2 == 1 {
            // Odd seeds: syncs that take about a frame's latency, so that frames are
            // handled while a sync is in flight.
            sim.max_sync = Duration::from_millis(8);
        }
        let mut c = if single {
            SimCluster::with_shape(
                &format!("partition_model_single_{seed}"),
                sim,
                Shape::single(),
                tiny_server_config(),
                with_lines(single_lookup_config()),
            )
        } else {
            let name = format!("partition_model_{seed}");
            let lookup = with_lines(sim_lookup_config());
            let mut c = SimCluster::new(&name, sim, 3, tiny_server_config(), lookup);
            c.servers.push(NodeId(4));
            c.add_partition_servers(3);
            c.start_server(3);
            c.network.run_for(Duration::from_secs(1));
            c
        };
        create(&mut c, "db", named::KIND);

        let history = Arc::new(Mutex::new(History::default()));
        let hosted: Vec<NodeId> = (0..2)
            .map(|n| {
                let history = history.clone();
                c.network.start_thread(move |a, b| {
                    hosted_client(a, b, seed * 10 + n, 3, history);
                })
            })
            .collect();
        let (partition, blocks) = (c.endpoint(), c.endpoint());
        let open = "the test's endpoints stay open";
        let mut main = Client::new(partition, blocks, seed * 10 + 9).expect(open);
        let (partition, blocks) = (c.endpoint(), c.endpoint());
        let mut reader = Client::new(partition, blocks, 0).expect(open);
        let control = c.endpoint();
        let mut rng = Rng::new(seed ^ 0xfa);
        let mut partition_down: Option<usize> = None;
        let mut block_down: Option<usize> = None;
        let mut checked = 0;
        let mut faults = 0;

        for round in 0..12u64 {
            let context = format!("seed {seed} round {round}");
            // Faults: one partition server and one block server at most, and now and
            // then the lookup service.
            if let Some(i) = partition_down
                && rng.one_in(2)
            {
                c.start_partition_server(i);
                partition_down = None;
            }
            match block_down {
                Some(i) if rng.one_in(2) => {
                    c.start_server(i);
                    block_down = None;
                }
                None if !single && rng.one_in(4) => {
                    let i = rng.below(4) as usize;
                    c.stop_server(i);
                    block_down = Some(i);
                    faults += 1;
                }
                _ => {}
            }
            let restart_lookup = rng.one_in(5);
            if restart_lookup {
                c.stop_lookup();
                faults += 1;
            }

            // A round: every hosted client and this thread commit at once.
            let mut waiting: BTreeSet<NodeId> = hosted.iter().copied().collect();
            let ping = Message::Ping { token: round };
            for &id in &waiting {
                control.send(id, encode_frame(round, control.id(), &ping));
            }
            if restart_lookup {
                c.network.run_for(Duration::from_millis(rng.below(400)));
                c.start_lookup();
            }
            // A partition server stops in the middle of the round, often the primary,
            // so that commits are under way.
            if !single && partition_down.is_none() && rng.one_in(3) {
                c.network.run_for(Duration::from_millis(rng.below(200)));
                let i = if rng.one_in(2) {
                    let (_, _, primary) = locate(&control, "db");
                    (0..3).find(|&i| partition_server_id(i) == primary).unwrap()
                } else {
                    rng.below(3) as usize
                };
                c.stop_partition_server(i);
                partition_down = Some(i);
                faults += 1;
            }
            for _ in 0..2 {
                main.transaction(&history);
            }
            let started = c.network.now();
            while !waiting.is_empty() {
                check_patience(c.network.now(), started, || {
                    format!("clients {waiting:?} to end the round: {context}")
                });
                match control.recv(Duration::from_secs(2)) {
                    Some((from, frame)) => {
                        let frame = decode_frame(&frame).unwrap();
                        if frame.message == (Message::Pong { token: round }) {
                            waiting.remove(&from);
                        }
                    }
                    None => {
                        for &id in &waiting {
                            control.send(id, encode_frame(round, control.id(), &ping));
                        }
                    }
                }
            }
            check(&mut c, &mut reader, &history, &mut checked, &context);
        }

        let h = history.lock().unwrap();
        for (total, n) in totals.iter_mut().zip(h.counts) {
            *total += n;
        }
        assert!(h.counts[0] > 20, "seed {seed}: {:?}", h.counts);
        assert!(single || faults > 0, "seed {seed}");
        let stats = c.network.stats();
        eprintln!(
            "seed {seed}{}: {faults} faults; committed, rejected, in doubt, not sent, merged, superseded, appends landed later, expired: {:?}; {} entries; {stats:?}",
            if single { ", single shape" } else { "" },
            h.counts,
            checked,
        );
        stats.power_losses + stats.process_crashes
    }
}
