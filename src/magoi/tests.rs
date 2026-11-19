//! Tests of the client API: on a simulated cluster with the client on the test's
//! thread, and in `local`, on `LocalNetwork` threads.

use std::collections::BTreeMap;
use std::io;
use std::time::Duration;

use super::*;
use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError};
use crate::lookup::LookupConfig;
use crate::partition::merge::{self, Decision, MergeFunction, Proposal};
use crate::test_support::{
    Rng, SimCluster, SimConnector, ask, sim_client_config, sim_lookup_config,
    sim_partition_client_config, tiny_server_config,
};
use crate::transport::sim::SimConfig;
use crate::wire::Message;

mod appends;
mod handles;
mod local;
mod views;

/// Leaves of 16 bytes and branches of 4 entries: every root fits a tiny allocation.
fn caps() -> TreeCaps {
    TreeCaps {
        max_leaf_size: 16,
        max_branch_entries: 4,
        max_root_entries: 4,
    }
}

fn rk(n: u128) -> RecordKey {
    RecordKey::from_u128(n)
}

/// The type of the tests' partitions that take only commits built on the head.
const PLAIN: &str = "plain";

fn settings() -> Settings {
    Settings {
        block_client: sim_client_config(),
        partition_client: sim_partition_client_config(),
        write_buffer: 64,
        ..Settings::default()
    }
}

/// Three block servers and three partition servers, each partition held by all of
/// them. `setup` runs before the partition servers start.
fn cluster_with(name: &str, setup: impl FnOnce(&mut SimCluster)) -> SimCluster {
    let lookup = LookupConfig {
        partition_replication: 3,
        ..sim_lookup_config()
    };
    let mut c = SimCluster::new(name, SimConfig::default(), 3, tiny_server_config(), lookup);
    setup(&mut c);
    c.add_partition_servers(3);
    c
}

fn cluster(name: &str) -> SimCluster {
    cluster_with(name, |_| {})
}

/// A partition of type `kind`, created and found.
fn partition(magoi: &Magoi<SimConnector>, name: &str, kind: &str) -> Partition<SimConnector> {
    magoi.create_partition(name, kind, caps()).unwrap();
    magoi.partition(name).unwrap()
}

fn primary(c: &mut SimCluster, name: &str) -> NodeId {
    let probe = c.endpoint();
    let message = Message::LocatePartition {
        name: name.to_string(),
    };
    match ask(&probe, NodeId::LOOKUP, message) {
        Message::PartitionLocated {
            primary: Some(primary),
            ..
        } => primary,
        other => panic!("unexpected reply {other:?}"),
    }
}

/// Commits `records` as whole records in one transaction.
fn put_all<C: Connector>(db: &Partition<C>, records: &[(u128, &[u8])]) -> Head {
    let mut tx = db.begin().unwrap();
    for (key, bytes) in records {
        tx.put(rk(*key), bytes).unwrap();
    }
    tx.commit().unwrap()
}

fn get<C: Connector>(db: &Partition<C>, key: u128) -> Vec<u8> {
    db.begin().unwrap().get(rk(key)).unwrap()
}

#[test]
fn handles_and_errors_cross_threads() {
    fn shared<T: Clone + Send + Sync>() {}
    fn sent<T: Send>() {}
    fn error<T: std::error::Error + Send + Sync + 'static>() {}
    shared::<Magoi>();
    shared::<Partition>();
    shared::<Magoi<SimConnector>>();
    sent::<Tx>();
    sent::<Tx<SimConnector>>();
    sent::<View>();
    sent::<View<SimConnector>>();
    error::<Error>();
}

#[test]
fn an_io_error_gives_back_the_error_it_wraps() {
    let wrapped = io::Error::from(Error::SystemKey(WRITE_SET));
    assert!(matches!(Error::from(wrapped), Error::SystemKey(key) if key == WRITE_SET));
    let plain = io::Error::new(io::ErrorKind::UnexpectedEof, "short");
    let Error::Io(back) = Error::from(plain) else {
        panic!("an io::Error that wraps nothing stays one");
    };
    assert_eq!(back.kind(), io::ErrorKind::UnexpectedEof);
    // An Error::Io is not wrapped twice.
    let twice = io::Error::from(Error::Io(io::Error::other("disk")));
    assert!(twice.get_ref().is_some_and(|e| !e.is::<Error>()));
}

#[test]
fn partitions_are_created_and_found() {
    let c = cluster("magoi_partitions");
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", RECORDS);
    assert_eq!(db.name(), "db");
    assert_eq!(db.kind(), RECORDS);
    assert_eq!(db.caps(), caps());
    // The first epoch's no-op entry, on the empty tree.
    assert_eq!(
        db.head().unwrap(),
        Head {
            index: 1,
            root: None
        }
    );
    // Creating it again with the same type and caps succeeds; with others it fails.
    magoi.create_partition("db", RECORDS, caps()).unwrap();
    assert!(matches!(
        magoi.create_partition("db", PLAIN, caps()),
        Err(Error::Partition(PartitionError::Exists))
    ));
    assert!(matches!(
        magoi.partition("missing"),
        Err(Error::Partition(PartitionError::NotFound))
    ));
    // Every call gave its set back: one set served them all.
    assert_eq!(magoi.idle_addresses().len(), 1);
}

#[test]
fn edits_by_offset_against_a_model() {
    let c = cluster("magoi_model");
    let magoi = c.magoi(settings());
    for (kind, seed) in [(RECORDS, 7), (PLAIN, 7), (RECORDS, 13), (PLAIN, 13)] {
        let db = partition(&magoi, &format!("{kind}-{seed}"), kind);
        let mut rng = Rng::new(seed);
        let mut model: BTreeMap<u128, Vec<u8>> = BTreeMap::new();
        let mut head = db.head().unwrap();
        for round in 0..40 {
            let context = format!("{kind} seed {seed} round {round}");
            let mut tx = db.begin().unwrap();
            assert_eq!(tx.base(), head, "{context}");
            let mut changed = model.clone();
            // Whether an edit changed the tree. One of no bytes changes nothing, but
            // edits that cancel each other out still leave changes pending.
            let mut pending = false;
            for _ in 0..rng.upto(4) {
                let key = u128::from(rng.below(6));
                let record = changed.entry(key).or_default();
                let len = record.len() as u64;
                match rng.below(5) {
                    0 => {
                        let bytes = rng.bytes_upto(40);
                        tx.put(rk(key), &bytes).unwrap();
                        pending |= len > 0 || !bytes.is_empty();
                        *record = bytes;
                    }
                    1 => {
                        tx.remove(rk(key)).unwrap();
                        pending |= len > 0;
                        record.clear();
                    }
                    2 => {
                        let offset = rng.upto(len);
                        let bytes = rng.bytes_upto(20);
                        tx.insert(rk(key), offset, &bytes).unwrap();
                        pending |= !bytes.is_empty();
                        let at = offset as usize;
                        record.splice(at..at, bytes);
                    }
                    3 => {
                        let offset = rng.upto(len);
                        let n = rng.upto(len - offset);
                        tx.delete(rk(key), offset, n).unwrap();
                        pending |= n > 0;
                        record.drain(offset as usize..(offset + n) as usize);
                    }
                    _ => {
                        // Past the end is out of bounds, and changes nothing.
                        let err = tx.delete(rk(key), len, 1).unwrap_err();
                        assert!(matches!(err, Error::Tree(BTreeError::OutOfBounds { .. })));
                    }
                }
                if record.is_empty() {
                    changed.remove(&key);
                }
            }
            for key in 0..6 {
                let want = changed.get(&key).cloned().unwrap_or_default();
                assert_eq!(tx.get(rk(key)).unwrap(), want, "{context}");
                assert_eq!(tx.len(rk(key)).unwrap(), want.len() as u64);
            }
            if rng.one_in(5) {
                // Dropped: nothing is sent and nothing changes.
                drop(tx);
                assert_eq!(db.head().unwrap(), head, "{context}");
                continue;
            }
            let new = tx.commit().unwrap();
            if pending {
                assert_eq!(new.index, head.index + 1, "{context}");
            } else {
                assert_eq!(new, head, "{context}");
            }
            head = new;
            model = changed;
        }
        for key in 0..6 {
            assert_eq!(get(&db, key), model.get(&key).cloned().unwrap_or_default());
        }
    }
}

#[test]
fn two_transactions_on_one_base_merge_or_are_rejected_as_the_type_says() {
    let c = cluster("magoi_two");
    let magoi = c.magoi(settings());
    let records = partition(&magoi, "records", RECORDS);
    let plain = partition(&magoi, "plain", PLAIN);

    // Different records merge.
    let mut a = records.begin().unwrap();
    let mut b = records.begin().unwrap();
    a.put(rk(1), b"one").unwrap();
    b.put(rk(2), b"two").unwrap();
    let ha = a.commit().unwrap();
    let hb = b.commit().unwrap();
    assert_eq!(hb.index, ha.index + 1);
    assert_eq!(get(&records, 1), b"one");
    assert_eq!(get(&records, 2), b"two");

    // The same record conflicts, with its key as the detail.
    let mut a = records.begin().unwrap();
    let mut b = records.begin().unwrap();
    a.put(rk(1), b"a").unwrap();
    b.put(rk(1), b"b").unwrap();
    let ha = a.commit().unwrap();
    match b.commit() {
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(detail),
            head,
        }) => {
            assert_eq!(detail, 1u128.to_le_bytes());
            assert_eq!(head, ha);
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(get(&records, 1), b"a");

    // A type that does not merge takes only the first.
    let mut a = plain.begin().unwrap();
    let mut b = plain.begin().unwrap();
    a.put(rk(1), b"a").unwrap();
    b.put(rk(2), b"b").unwrap();
    a.commit().unwrap();
    assert!(matches!(
        b.commit(),
        Err(Error::Rejected {
            reason: CommitRejection::Stale,
            ..
        })
    ));
    assert_eq!(get(&plain, 2), b"");
}

#[test]
fn transact_retries_a_conflict_waits_between_attempts_and_gives_up() {
    let c = cluster("magoi_transact");
    let magoi = c.magoi(Settings {
        max_attempts: 3,
        retry_backoff: Duration::from_millis(100),
        max_backoff: Duration::from_millis(150),
        ..settings()
    });
    let db = partition(&magoi, "db", RECORDS);
    let other = db.clone();
    let network = c.network.clone();

    // Each attempt, another writer changes the record first.
    let mut starts = Vec::new();
    let result = db.transact(|tx| {
        starts.push(network.now());
        put_all(&other, &[(1, b"theirs")]);
        tx.put(rk(1), b"mine")?;
        Ok::<_, Error>(())
    });
    assert!(matches!(
        result,
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(_),
            ..
        })
    ));
    assert_eq!(starts.len(), 3);
    assert_eq!(get(&db, 1), b"theirs");
    // Two waits, each within a bound that doubled up to `max_backoff`, made on the
    // network's clock.
    let waits = magoi.waits();
    let bounds: Vec<Duration> = waits.iter().map(|w| w.0).collect();
    assert_eq!(
        bounds,
        [Duration::from_millis(100), Duration::from_millis(150)]
    );
    for (n, &(bound, wait)) in waits.iter().enumerate() {
        assert!(wait <= bound, "{waits:?}");
        assert!(
            starts[n + 1].since(starts[n]) >= wait,
            "{starts:?} {waits:?}"
        );
    }

    // A conflict on the first attempt only: the second commits.
    let mut attempts = 0;
    let ((), head) = db
        .transact(|tx| {
            attempts += 1;
            if attempts == 1 {
                put_all(&other, &[(1, b"theirs again")]);
            }
            tx.put(rk(1), b"mine")?;
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(db.head().unwrap(), head);
    assert_eq!(get(&db, 1), b"mine");
    assert_eq!(magoi.waits().len(), 3);
}

#[test]
fn an_error_from_the_closure_is_returned_and_nothing_is_sent() {
    #[derive(Debug)]
    enum Mine {
        Api,
        Gave,
    }
    impl From<Error> for Mine {
        fn from(_: Error) -> Self {
            Mine::Api
        }
    }
    let c = cluster("magoi_closure_error");
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", RECORDS);
    let start = db.head().unwrap();
    let result: Result<((), Head), Mine> = db.transact(|tx| {
        tx.put(rk(1), b"lost")?;
        Err(Mine::Gave)
    });
    assert!(matches!(result, Err(Mine::Gave)));
    assert_eq!(db.head().unwrap(), start);
    // A system key refused inside the closure comes back through `From`.
    let result: Result<((), Head), Mine> = db.transact(|tx| Ok(tx.put(WRITE_SET, b"x")?));
    assert!(matches!(result, Err(Mine::Api)));
    assert_eq!(magoi.idle_addresses().len(), 1);
}

/// Commits for which `meddle` makes trouble on the first attempt, with a 2-second
/// commit timeout, so a commit in doubt is resumed while its base is young.
fn in_doubt_cluster(name: &str) -> (SimCluster, Magoi<SimConnector>) {
    let c = cluster(name);
    let mut settings = settings();
    settings.partition_client.commit_timeout = Duration::from_secs(2);
    let magoi = c.magoi(settings);
    (c, magoi)
}

const AN_HOUR: Duration = Duration::from_secs(3600);

#[test]
fn transact_resumes_a_commit_in_doubt_that_was_added() {
    let (mut c, magoi) = in_doubt_cluster("magoi_doubt_added");
    let db = partition(&magoi, "db", RECORDS);
    let primary = primary(&mut c, "db");
    let start = db.head().unwrap();
    let before = magoi.idle_addresses();
    assert_eq!(before.len(), 1);

    // The primary adds the commit, but its answer is lost to this client.
    let mut attempts = 0;
    let ((), head) = db
        .transact(|tx| {
            attempts += 1;
            c.network
                .set_link_delay(primary, tx.partition_client_address(), AN_HOUR);
            tx.put(rk(1), b"once")?;
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(head.index, start.index + 1);
    assert_eq!(db.head().unwrap(), head);
    assert_eq!(get(&db, 1), b"once");
    // A new partition client on a new address, and the same block client. The old
    // address is released, and only it.
    let after = magoi.idle_addresses();
    assert_eq!(after.len(), 1);
    assert_ne!(after[0].0, before[0].0);
    assert_eq!(after[0].1, before[0].1);
    assert_eq!(c.released(), [before[0].0]);
}

#[test]
fn transact_runs_again_when_a_resumed_commit_is_rejected() {
    let (mut c, magoi) = in_doubt_cluster("magoi_doubt_rejected");
    let db = partition(&magoi, "db", RECORDS);
    let other = db.clone();
    let primary = primary(&mut c, "db");

    // The commit is held up on its way, and meanwhile another writer changes the
    // record: the resumed commit is the first the primary sees, and conflicts.
    let mut attempts = 0;
    let mut held_up = None;
    let ((), _) = db
        .transact(|tx| {
            attempts += 1;
            if attempts == 1 {
                held_up = Some(tx.partition_client_address());
                c.network
                    .set_link_delay(tx.partition_client_address(), primary, AN_HOUR);
                put_all(&other, &[(1, b"theirs")]);
            }
            tx.put(rk(1), b"mine")?;
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(get(&db, 1), b"mine");
    assert_eq!(magoi.waits().len(), 1);
    // The commit ended in doubt: the client that sent it was replaced.
    let held_up = held_up.unwrap();
    assert!(magoi.idle_addresses().iter().all(|&(p, _)| p != held_up));
}

#[test]
fn transact_returns_a_commit_still_in_doubt_and_resume_finishes_it() {
    let (c, magoi) = in_doubt_cluster("magoi_doubt_still");
    let db = partition(&magoi, "db", RECORDS);
    let elsewhere = partition(&magoi, "elsewhere", RECORDS);

    // Every partition server stops before the commit is sent.
    let mut attempts = 0;
    let mut sent_by = None;
    let result = db.transact(|tx| {
        attempts += 1;
        sent_by = Some(tx.partition_client_address());
        for i in 0..3 {
            c.stop_partition_server(i);
        }
        tx.put(rk(1), b"late")?;
        Ok::<_, Error>(())
    });
    let Err(Error::InDoubt(pending)) = result else {
        panic!("unexpected {result:?}");
    };
    assert_eq!(attempts, 1);
    assert_eq!(pending.partition(), "db");
    // The client that sent the commit was replaced, and so was the one that resumed
    // it, since that ended in doubt too.
    let released = c.released();
    assert_eq!(released.len(), 2, "{released:?}");
    assert_eq!(released[0], sent_by.unwrap());
    assert!(
        magoi
            .idle_addresses()
            .iter()
            .all(|(p, _)| !released.contains(p))
    );

    // Another partition's handle refuses it.
    assert!(matches!(
        elsewhere.resume(pending.clone()),
        Err(Error::Partition(PartitionError::NotFound))
    ));
    // Once the servers are back, resuming adds it.
    for i in 0..3 {
        c.start_partition_server(i);
    }
    c.network.run_for(Duration::from_secs(1));
    let head = db.resume(pending).unwrap();
    assert_eq!(db.head().unwrap().root, head.root);
    assert_eq!(get(&db, 1), b"late");
}

#[test]
fn system_keys_are_refused_by_every_edit() {
    let c = cluster("magoi_system_keys");
    let magoi = c.magoi(settings());
    let first_system_key = rk(*SYSTEM_KEYS.start());
    for kind in [RECORDS, PLAIN] {
        let db = partition(&magoi, kind, kind);
        let mut tx = db.begin().unwrap();
        for key in [first_system_key, WRITE_SET] {
            let refused = |r: Result<(), Error>| matches!(r, Err(Error::SystemKey(k)) if k == key);
            assert!(refused(tx.put(key, b"x")), "{kind}");
            assert!(refused(tx.remove(key)), "{kind}");
            assert!(refused(tx.insert(key, 0, b"x")), "{kind}");
            assert!(refused(tx.delete(key, 0, 0)), "{kind}");
        }
        // `put_system` refuses a key that is not a system key, and every key in a
        // `records` partition.
        let refused = |r: Result<(), Error>| matches!(r, Err(Error::SystemKey(_)));
        assert!(refused(tx.put_system(rk(1), b"x")), "{kind}");
        assert_eq!(
            refused(tx.put_system(first_system_key, b"x")),
            kind == RECORDS,
            "{kind}"
        );
        // Reads of system keys are allowed.
        assert_eq!(tx.len(WRITE_SET).unwrap(), 0);
    }
}

/// The system key a [`Gated`] commit names its gate in.
const GATE: RecordKey = RecordKey::from_u128(u128::MAX - 1);

/// A type of the test's own: takes a proposal whose system record at [`GATE`] says
/// `open`, and rejects any other with the record's bytes as the detail.
struct Gated;

impl<S: BlockStore> MergeFunction<S> for Gated {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        let len = tree.record_len_at(job.proposal, GATE)?;
        let gate = tree.read_at(job.proposal, GATE, 0, len)?;
        Ok(if gate == b"open" && job.base_is_head() {
            Decision::Accept
        } else {
            Decision::Reject(CommitRejection::Conflict(gate))
        })
    }
}

#[test]
fn put_system_writes_what_a_type_of_the_applications_own_reads() {
    let c = cluster_with("magoi_put_system", |c| {
        c.registry.register("gated", || Box::new(Gated));
    });
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", "gated");
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), b"one").unwrap();
    tx.put_system(GATE, b"shut").unwrap();
    match tx.commit() {
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(detail),
            ..
        }) => assert_eq!(detail, b"shut"),
        other => panic!("unexpected {other:?}"),
    }
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), b"one").unwrap();
    tx.put_system(GATE, b"open").unwrap();
    tx.commit().unwrap();
    let tx = db.begin().unwrap();
    assert_eq!(tx.get(rk(1)).unwrap(), b"one");
    assert_eq!(tx.get(GATE).unwrap(), b"open");
    // The transaction wrote no write set for this type.
    assert_eq!(tx.len(WRITE_SET).unwrap(), 0);
}

#[test]
fn the_write_set_holds_exactly_the_keys_edited() {
    let c = cluster("magoi_write_set");
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", RECORDS);
    put_all(&db, &[(3, b"three"), (9, b"nine")]);
    let mut tx = db.begin().unwrap();
    tx.put(rk(5), b"five").unwrap();
    tx.insert(rk(1), 0, b"one").unwrap();
    tx.delete(rk(3), 0, 2).unwrap();
    // An append alone is an append, from the base's length; after another edit of the
    // record it is an ordinary change (`tests/appends.rs` has the other order too).
    tx.append(rk(9), b"!").unwrap();
    tx.append(rk(2), b"two").unwrap();
    tx.append(rk(3), b"!").unwrap();
    tx.append(rk(5), b"!").unwrap();
    // Reads note nothing. An edit that fails is still noted: keys are noted before
    // their edits are applied, and an edit applied in pieces can fail part way.
    tx.get(rk(9)).unwrap();
    tx.len(rk(7)).unwrap();
    assert!(tx.delete(rk(8), 0, 1).is_err());
    // An edit of no bytes notes nothing, through `Tx` or a handle, and so does not
    // make an append an ordinary change.
    tx.insert(rk(9), 0, b"").unwrap();
    tx.delete(rk(9), 1, 0).unwrap();
    tx.remove(rk(6)).unwrap();
    tx.append(rk(6), b"").unwrap();
    assert!(tx.insert(rk(6), 1, b"").is_err());
    let mut handle = tx.record_mut(rk(9)).unwrap();
    handle.insert(b"").unwrap();
    handle.delete(0).unwrap();
    io::Write::write_all(&mut handle, b"").unwrap();
    handle.append(b"").unwrap();
    handle.finish().unwrap();
    assert_eq!(
        tx.noted().unwrap(),
        [rk(1), rk(2), rk(3), rk(5), rk(8), rk(9)]
    );
    tx.commit().unwrap();
    let written = db.begin().unwrap().get(WRITE_SET).unwrap();
    let changes = merge::decode_write_set(&written).unwrap();
    let replaced = |k| (rk(k), merge::Change::Replaced);
    let appended = |k, from| (rk(k), merge::Change::Appended { from });
    assert_eq!(
        changes,
        [
            replaced(1),
            appended(2, 0),
            replaced(3),
            replaced(5),
            replaced(8),
            appended(9, 4)
        ]
    );
}

#[test]
fn a_transaction_that_changed_nothing_sends_nothing() {
    let c = cluster("magoi_nothing");
    let magoi = c.magoi(settings());
    for kind in [RECORDS, PLAIN] {
        let db = partition(&magoi, kind, kind);
        let head = put_all(&db, &[(1, b"one")]);
        let mut tx = db.begin().unwrap();
        tx.get(rk(1)).unwrap();
        // An edit that changes nothing: a missing record stays missing.
        tx.remove(rk(2)).unwrap();
        let sent = c.network.stats().sent;
        assert_eq!(tx.commit().unwrap(), head, "{kind}");
        assert_eq!(c.network.stats().sent, sent, "{kind}");
        assert_eq!(db.head().unwrap(), head, "{kind}");
    }
}

#[test]
fn the_pool_keeps_at_most_max_idle_sets_and_releases_the_rest() {
    let c = cluster("magoi_pool");
    let magoi = c.magoi(Settings {
        max_idle_sets: 2,
        ..settings()
    });
    let db = partition(&magoi, "db", RECORDS);
    let txs: Vec<Tx<SimConnector>> = (0..4).map(|_| db.begin().unwrap()).collect();
    assert!(magoi.idle_addresses().is_empty());
    assert!(c.released().is_empty());
    drop(txs);
    // Two sets are kept, and the other two release both their addresses.
    let idle = magoi.idle_addresses();
    assert_eq!(idle.len(), 2);
    let released = c.released();
    assert_eq!(released.len(), 4);
    assert!(
        idle.iter()
            .all(|&(p, s)| !released.contains(&p) && !released.contains(&s))
    );
    put_all(&db, &[(1, b"x")]);
    assert_eq!(get(&db, 1), b"x");
    assert_eq!(magoi.idle_addresses().len(), 2);
}
