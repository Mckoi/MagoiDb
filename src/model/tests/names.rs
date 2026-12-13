//! The reference model's names on a simulated cluster: the plan's two-client table
//! (section 14), each violation's detail, the stored log, the keys of names, and the
//! failures of section 16.

use std::collections::BTreeSet;
use std::io::Read;

use super::support::{caps, cluster, decode_log, partition, rk, settings};
use crate::block_store::ClusterBlockStore;
use crate::btree::{BTree, Snapshot as Version};
use crate::engine::*;
use crate::model::named::{self, CATALOG, LOG, MAX_NAME, Named, Op, WRITE_SET, key_of};
use crate::model::{Change, Merge};
use crate::partition::merge::{Decision, MergeFunction, Proposal};
use crate::partition::tree_config;
use crate::test_support::{Rng, SimCluster, SimConnector, sim_client_config};
use crate::transport::sim::SimEndpoint;
use crate::wire::partition::MAX_DETAIL;

type Db = Partition<SimConnector>;

fn setup(name: &str) -> (SimCluster, Engine<SimConnector>, Db) {
    let c = cluster(name);
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    (c, engine, db)
}

fn begin(db: &Db) -> named::Tx<SimConnector> {
    named::begin(db).unwrap()
}

fn names(db: &Db) -> Vec<String> {
    named::view(db)
        .unwrap()
        .names("")
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn get(db: &Db, key: RecordKey) -> Vec<u8> {
    named::view(db).unwrap().get(key).unwrap()
}

/// A commit with `names` created, each record holding `bytes`.
fn created(db: &Db, names: &[&str], bytes: &[u8]) -> Head {
    let mut tx = begin(db);
    for name in names {
        let key = tx.create(name).unwrap();
        tx.append(key, bytes).unwrap();
    }
    tx.commit().unwrap()
}

fn rejected(result: Result<Head, Error>) -> Vec<u8> {
    match result {
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(detail),
            ..
        }) => detail,
        other => panic!("unexpected {other:?}"),
    }
}

/// `[kind][name]`.
fn violation(kind: u8, name: &str) -> Vec<u8> {
    let mut detail = vec![kind];
    detail.extend_from_slice(name.as_bytes());
    detail
}

fn conflict(key: RecordKey) -> Vec<u8> {
    key.as_u128().to_le_bytes().to_vec()
}

/// The entries of the log at `head`.
fn log_at(db: &Db, head: Head) -> Vec<Op> {
    let bytes = named::view_at(db, head.index).unwrap().get(LOG).unwrap();
    decode_log(&bytes)
}

#[test]
fn the_keys_of_names_are_pinned() {
    assert_eq!(key_of("a"), rk(0xd228cb696f1a8caf78912b704e4a8964));
    // No bytes: the offset basis.
    assert_eq!(key_of(""), rk(0x6c62272e07bb014262b821756295c58d));
    assert_ne!(key_of("ab"), key_of("ba"));
    for name in ["a", "", "/user/bob/hello.txt", "x"] {
        assert!(!crate::model::is_system_key(key_of(name)), "{name}");
    }
}

#[test]
fn names_are_created_opened_looked_up_and_deleted() {
    let (_c, _magoi, db) = setup("names_calls");
    let mut tx = begin(&db);
    let file = tx.create("/user/bob/hello.txt").unwrap();
    assert_eq!(file, key_of("/user/bob/hello.txt"));
    tx.append(file, b"Hello!").unwrap();
    let err = tx.create("/user/bob/hello.txt").unwrap_err();
    assert!(
        matches!(named::Error::of(&err), Some(named::Error::Exists(n)) if n == "/user/bob/hello.txt")
    );
    tx.create("").unwrap();
    tx.commit().unwrap();
    assert_eq!(names(&db), ["", "/user/bob/hello.txt"]);
    assert_eq!(get(&db, file), b"Hello!");

    let mut tx = begin(&db);
    assert_eq!(tx.lookup("/user/bob/hello.txt").unwrap(), Some(file));
    assert_eq!(tx.lookup("nobody").unwrap(), None);
    assert_eq!(tx.open("/user/bob/hello.txt").unwrap(), file);
    let err = tx.open("nobody").unwrap_err();
    assert!(matches!(named::Error::of(&err), Some(named::Error::Missing(n)) if n == "nobody"));
    let err = tx.delete_name("nobody").unwrap_err();
    assert!(matches!(
        named::Error::of(&err),
        Some(named::Error::Missing(_))
    ));
    tx.delete_name("").unwrap();
    let names_from: Vec<String> = tx.names("/").unwrap().map(Result::unwrap).collect();
    assert_eq!(names_from, ["/user/bob/hello.txt"]);
    tx.commit().unwrap();
    assert_eq!(names(&db), ["/user/bob/hello.txt"]);

    // A name whose key holds a record (made without a name) cannot be created.
    let mut tx = begin(&db);
    tx.put(key_of("taken"), b"bytes").unwrap();
    let err = tx.create("taken").unwrap_err();
    assert!(matches!(
        named::Error::of(&err),
        Some(named::Error::Exists(_))
    ));
    // A name of 1,023 bytes is the longest.
    let long = "n".repeat(MAX_NAME);
    tx.create(&long).unwrap();
    let err = tx.create(&"n".repeat(MAX_NAME + 1)).unwrap_err();
    assert!(matches!(
        named::Error::of(&err),
        Some(named::Error::NameTooLong {
            len: 1024,
            limit: 1023
        })
    ));
    tx.commit().unwrap();
}

#[test]
fn the_two_client_table() {
    let (_c, _magoi, db) = setup("names_table");
    let x = key_of("x");

    // Creates x | creates y: merged, both names there.
    let base = db.head().unwrap();
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.create("x").unwrap();
    b.create("y").unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    assert_ne!(head.root, base.root);
    assert_eq!(names(&db), ["x", "y"]);

    // Deletes x | deletes x: x is missing.
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.delete_name("x").unwrap();
    b.delete_name("x").unwrap();
    a.commit().unwrap();
    assert_eq!(rejected(b.commit()), violation(1, "x"));

    // Creates x | creates x: x exists.
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.create("x").unwrap();
    b.create("x").unwrap();
    a.commit().unwrap();
    assert_eq!(rejected(b.commit()), violation(0, "x"));

    // Deletes x | opens x and appends to it: x is missing, by the `Open` assertion,
    // which the replay reports ahead of the record's conflict.
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.delete_name("x").unwrap();
    let key = b.open("x").unwrap();
    b.append(key, b"late").unwrap();
    a.commit().unwrap();
    assert_eq!(rejected(b.commit()), violation(2, "x"));
    assert!(get(&db, x).is_empty());

    // Changes x's record | deletes x: the record's conflict.
    created(&db, &["x"], b"abc");
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.put(x, b"changed").unwrap();
    b.delete_name("x").unwrap();
    a.commit().unwrap();
    assert_eq!(rejected(b.commit()), conflict(x));

    // Appends to x's record | deletes x and creates it again: the record's conflict.
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.append(x, b"+").unwrap();
    b.delete_name("x").unwrap();
    b.create("x").unwrap();
    a.commit().unwrap();
    assert_eq!(rejected(b.commit()), conflict(x));

    // Appends | appends: both, in commit order.
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.append(x, b"[a]").unwrap();
    b.append(x, b"[b]").unwrap();
    b.commit().unwrap();
    a.commit().unwrap();
    assert_eq!(get(&db, x), b"changed+[b][a]");

    // Changes a record with no name | creates z: merged.
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.put(rk(7), b"seven").unwrap();
    b.create("z").unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    // Changes a record with no name | deletes z and creates it again: merged.
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.put(rk(7), b"seven again").unwrap();
    b.delete_name("z").unwrap();
    b.create("z").unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    assert_eq!(names(&db), ["x", "y", "z"]);
    assert_eq!(get(&db, rk(7)), b"seven again");
}

/// A delete of a name whose record was empty, in both orders against another client's
/// append to the record.
#[test]
fn a_delete_of_an_empty_record_against_an_append_in_both_orders() {
    let (_c, _magoi, db) = setup("names_empty_delete");
    let e = key_of("e");
    // The append first: the delete removed nothing, and declared the key all the same.
    created(&db, &["e"], b"");
    let (mut a, mut b) = (begin(&db), begin(&db));
    let key = a.open("e").unwrap();
    a.append(key, b"bytes").unwrap();
    b.delete_name("e").unwrap();
    a.commit().unwrap();
    assert_eq!(rejected(b.commit()), conflict(e));
    assert_eq!(names(&db), ["e"]);
    assert_eq!(get(&db, e), b"bytes");

    // The delete first: the append relies on the name, which is gone.
    let mut tx = begin(&db);
    tx.delete_name("e").unwrap();
    tx.commit().unwrap();
    created(&db, &["e"], b"");
    let (mut a, mut b) = (begin(&db), begin(&db));
    let key = a.open("e").unwrap();
    a.append(key, b"bytes").unwrap();
    b.delete_name("e").unwrap();
    b.commit().unwrap();
    assert_eq!(rejected(a.commit()), violation(2, "e"));
    assert!(names(&db).is_empty());
    assert!(get(&db, e).is_empty());
}

/// The longest name gives a detail of `MAX_DETAIL` bytes.
#[test]
fn the_longest_name_gives_the_longest_detail() {
    let (_c, _magoi, db) = setup("names_long");
    let long = "L".repeat(MAX_NAME);
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.create(&long).unwrap();
    b.create(&long).unwrap();
    a.commit().unwrap();
    let detail = rejected(b.commit());
    assert_eq!(detail.len(), MAX_DETAIL);
    assert_eq!(detail, violation(0, &long));
}

/// An entry accepted on the head keeps its `Open` entries; a merged one drops them.
#[test]
fn the_stored_log_of_an_entry() {
    let (_c, _magoi, db) = setup("names_stored_log");
    created(&db, &["y"], b"");
    let mut tx = begin(&db);
    tx.open("y").unwrap();
    tx.create("z").unwrap();
    let head = tx.commit().unwrap();
    assert_eq!(
        log_at(&db, head),
        [Op::Open("y".into()), Op::Create("z".into())]
    );

    let (mut a, mut b) = (begin(&db), begin(&db));
    a.put(rk(7), b"seven").unwrap();
    b.open("y").unwrap();
    b.create("w").unwrap();
    b.delete_name("z").unwrap();
    a.commit().unwrap();
    let merged = b.commit().unwrap();
    assert_eq!(
        log_at(&db, merged),
        [Op::Create("w".into()), Op::Delete("z".into())]
    );
}

/// A merged commit that logged nothing leaves an entry with no log record, although
/// the head had one.
#[test]
fn no_stale_log() {
    let (_c, _magoi, db) = setup("names_no_stale_log");
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.create("x").unwrap();
    b.put(rk(7), b"seven").unwrap();
    let head = a.commit().unwrap();
    assert!(!log_at(&db, head).is_empty());
    let merged = b.commit().unwrap();
    assert!(log_at(&db, merged).is_empty());
    assert!(named::view(&db).unwrap().len(LOG).unwrap() == 0);
    // On the head too: a commit that logs nothing removes the log record.
    let mut tx = begin(&db);
    tx.create("y").unwrap();
    tx.commit().unwrap();
    let mut tx = begin(&db);
    tx.put(rk(8), b"eight").unwrap();
    let head = tx.commit().unwrap();
    assert!(log_at(&db, head).is_empty());
}

/// The coverage rule: a transaction that creates a name and appends to its record
/// merges with both intact, beside another client's create.
#[test]
fn a_created_name_and_its_record_merge_beside_another_create() {
    let (_c, _magoi, db) = setup("names_coverage");
    let (mut a, mut b) = (begin(&db), begin(&db));
    let file = a.create("mine").unwrap();
    a.append(file, b"contents").unwrap();
    b.create("theirs").unwrap();
    b.commit().unwrap();
    a.commit().unwrap();
    assert_eq!(names(&db), ["mine", "theirs"]);
    assert_eq!(get(&db, file), b"contents");
}

/// A catalog that does not read as a set of names on the head is a violation with no
/// detail: the same answer every time.
#[test]
fn a_malformed_catalog_on_the_head_is_rejected() {
    let (_c, _magoi, db) = setup("names_malformed");
    created(&db, &["x"], b"");
    let mut late = begin(&db);
    late.create("y").unwrap();
    // A bare tree transaction, which knows no key rule, breaks the catalog, with the
    // stamp the merge asks for.
    let mut tx = db.begin().unwrap();
    tx.put(CATALOG, b"no end").unwrap();
    let base = tx.base().index;
    tx.put(named::STAMP, &base.to_le_bytes()).unwrap();
    tx.commit().unwrap();
    assert_eq!(rejected(late.commit()), b"");
    // The client sees it too, as the model's error.
    let err = begin(&db).create("z").unwrap_err();
    assert!(matches!(
        named::Error::of(&err),
        Some(named::Error::Catalog(_))
    ));
}

/// A tree over the cluster's blocks, for running the merge function by hand.
fn hand_tree(c: &mut SimCluster) -> BTree<ClusterBlockStore<SimEndpoint>> {
    BTree::open(c.client(sim_client_config()), None, tree_config(caps())).unwrap()
}

/// The client and the replay agree: for transactions of random steps, each committed
/// on the head, replaying the entry's log on its own base, under a head that differs
/// only in a record nobody else touches, is merged and gives the entry's catalog.
#[test]
fn the_client_and_the_replay_agree() {
    let (mut c, _magoi, db) = setup("names_agree");
    let mut tree = hand_tree(&mut c);
    let mut rng = Rng::new(17);
    let pool = ["a", "b", "c", "d", "e", "f"];
    let set = named::catalog();
    for round in 0..30 {
        let base = db.head().unwrap();
        let mut tx = begin(&db);
        for _ in 0..1 + rng.below(4) {
            let name = pool[rng.below(pool.len() as u64) as usize];
            match rng.below(4) {
                0 => {
                    let _ = tx.create(name);
                }
                1 => {
                    let _ = tx.delete_name(name);
                }
                2 => {
                    if let Ok(key) = tx.open(name) {
                        tx.append(key, &[round as u8]).unwrap();
                    }
                }
                _ => tx.put(rk(u128::from(rng.below(5))), b"r").unwrap(),
            }
        }
        let entry = tx.commit().unwrap();
        if entry.root == base.root {
            continue;
        }
        let index = base.index;
        let (base, proposal) = (Version::at(base.root), Version::at(entry.root));
        tree.reopen(base.root());
        tree.write(rk(1 << 100), 0, b"elsewhere").unwrap();
        let head = tree.flush().unwrap();
        let job = Proposal {
            base: (index, base),
            head: (index + 1, head),
            proposal,
            between: None,
        };
        tree.reopen(head.root());
        assert_eq!(
            Named.evaluate(&job, &mut tree).unwrap(),
            Decision::Merge,
            "round {round}"
        );
        let merged = tree.flush().unwrap();
        let catalog_of = |tree: &mut BTree<_>, at: Version| -> Vec<String> {
            let job = Proposal {
                base: (1, at),
                head: (1, at),
                proposal: at,
                between: None,
            };
            let merge = Merge::new(&job, tree);
            set.iter(&merge.head())
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            catalog_of(&mut tree, merged),
            catalog_of(&mut tree, proposal),
            "round {round}"
        );
    }
}

/// A failed block read anywhere in a merge with a replay, a collection's call
/// included, is the error, never a rejection.
#[test]
fn a_failed_read_in_the_merge_is_a_failure() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::block_store::{BlockKey, BlockStore, BlockStoreError, MemoryBlockStore};
    use crate::btree::BTreeConfig;
    use crate::model::Log;

    /// A store whose reads fail once `left` reaches 0.
    struct Countdown {
        inner: MemoryBlockStore,
        left: Arc<AtomicUsize>,
    }
    impl BlockStore for Countdown {
        fn write(&mut self, bytes: &[u8]) -> Result<BlockKey, BlockStoreError> {
            self.inner.write(bytes)
        }
        fn read(&self, key: BlockKey) -> Result<Vec<u8>, BlockStoreError> {
            let left = self.left.load(Ordering::Relaxed);
            if left == 0 {
                return Err(BlockStoreError::Unavailable);
            }
            self.left.store(left - 1, Ordering::Relaxed);
            self.inner.read(key)
        }
        fn free(&mut self, key: BlockKey) -> Result<(), BlockStoreError> {
            self.inner.free(key)
        }
    }

    let left = Arc::new(AtomicUsize::new(usize::MAX));
    let store = Countdown {
        inner: MemoryBlockStore::new(),
        left: Arc::clone(&left),
    };
    let mut tree = BTree::with_config(store, BTreeConfig::new(8, 4)).unwrap();
    let set = named::catalog();
    // A version made through a `Merge` on the bare tree, with its write set.
    let version = |tree: &mut BTree<Countdown>,
                   from: Version,
                   f: &dyn Fn(&mut Merge<'_, Countdown>),
                   changes: &[(RecordKey, Change)]| {
        tree.reopen(from.root());
        let job = Proposal {
            base: (1, from),
            head: (1, from),
            proposal: from,
            between: None,
        };
        f(&mut Merge::new(&job, tree));
        // The write set and the stamp, keeping the log `f` wrote.
        crate::model::write_write_set(tree, WRITE_SET, changes).unwrap();
        let len = tree.record_len(named::STAMP).unwrap();
        tree.replace(named::STAMP, 0, len, &1u64.to_le_bytes())
            .unwrap();
        tree.flush().unwrap()
    };
    let empty = tree.snapshot();
    let base = version(
        &mut tree,
        empty,
        &|m| {
            for name in ["apple", "banana", "cherry", "damson"] {
                set.insert(m, name).unwrap();
            }
        },
        &[],
    );
    let head = version(
        &mut tree,
        base,
        &|m| {
            set.insert(m, "elder").unwrap();
        },
        &[],
    );
    let proposal = version(
        &mut tree,
        base,
        &|m| {
            let mut log = Log::new(LOG);
            set.insert(m, "fig").unwrap();
            log.push(m, &Op::Create("fig".into())).unwrap();
            set.remove(m, "banana").unwrap();
            log.push(m, &Op::Delete("banana".into())).unwrap();
            log.push(m, &Op::Open("cherry".into())).unwrap();
            log.finish(m).unwrap();
        },
        &[(key_of("banana"), Change::Replaced)],
    );
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
        between: None,
    };
    // How many reads a merge makes.
    tree.reopen(head.root());
    left.store(usize::MAX, Ordering::Relaxed);
    assert_eq!(Named.evaluate(&job, &mut tree), Ok(Decision::Merge));
    let reads = usize::MAX - left.load(Ordering::Relaxed);
    assert!(reads > 0);
    for n in 0..reads {
        tree.reopen(head.root());
        left.store(n, Ordering::Relaxed);
        let result = Named.evaluate(&job, &mut tree);
        assert!(
            matches!(result, Err(crate::btree::BTreeError::Store(_))),
            "a failure at read {n} gave {result:?}"
        );
    }
    left.store(usize::MAX, Ordering::Relaxed);
    tree.reopen(head.root());
    assert_eq!(Named.evaluate(&job, &mut tree), Ok(Decision::Merge));
    let merged = tree.flush().unwrap();
    let job = Proposal {
        base: (1, merged),
        head: (1, merged),
        proposal: merged,
        between: None,
    };
    let merge = Merge::new(&job, &mut tree);
    let all: BTreeSet<String> = set
        .iter(&merge.head())
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let want: BTreeSet<String> = ["apple", "cherry", "damson", "elder", "fig"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(all, want);
    let mut bytes = Vec::new();
    merge
        .head()
        .record(LOG)
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(
        decode_log(&bytes),
        [Op::Create("fig".into()), Op::Delete("banana".into())]
    );
}

/// A record with no name at a name's key, removed in the transaction that creates the
/// name, merges off the head as it commits on it (the review's finding 2), unless the
/// head changed that record meanwhile.
#[test]
fn a_record_with_no_name_removed_before_its_name_is_created() {
    let (_c, _magoi, db) = setup("names_removed_then_created");
    let x = key_of("x");
    let mut tx = begin(&db);
    tx.put(x, b"no name").unwrap();
    tx.commit().unwrap();

    let (mut a, mut b) = (begin(&db), begin(&db));
    a.put(rk(7), b"elsewhere").unwrap();
    b.remove(x).unwrap();
    b.create("x").unwrap();
    b.append(x, b"named").unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    assert_eq!(names(&db), ["x"]);
    assert_eq!(get(&db, x), b"named");

    // The head changed the record: rejected.
    let mut tx = begin(&db);
    tx.delete_name("x").unwrap();
    tx.put(x, b"no name").unwrap();
    tx.commit().unwrap();
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.put(x, b"changed").unwrap();
    b.remove(x).unwrap();
    b.create("x").unwrap();
    a.commit().unwrap();
    rejected(b.commit());
    assert!(names(&db).is_empty());
    assert_eq!(get(&db, x), b"changed");
}

/// The replay's own check that a name's key holds no record: another client wrote the
/// key, with no name, after the base. And the other order, which merges, as the
/// guide says: a record written with no name at a name's key after the name was
/// created (the review's finding 3, a known limit).
#[test]
fn a_record_written_at_a_names_key_by_another_client() {
    let (_c, _magoi, db) = setup("names_key_written");
    let y = key_of("y");
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.put(y, b"raw").unwrap();
    b.create("y").unwrap();
    a.commit().unwrap();
    assert_eq!(rejected(b.commit()), violation(0, "y"));
    assert!(names(&db).is_empty());

    let z = key_of("z");
    let (mut a, mut b) = (begin(&db), begin(&db));
    a.create("z").unwrap();
    b.put(z, b"raw").unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    assert_eq!(names(&db), ["z"]);
    assert_eq!(get(&db, z), b"raw");
}

/// A name call that fails part way leaves the transaction unable to commit (the
/// review's finding 4): its commit is refused as `Interrupted`, and nothing is sent.
#[test]
fn a_name_call_that_fails_refuses_the_commit() {
    use crate::block_store::ClientConfig;
    use std::time::Duration;
    let c = cluster("names_interrupted");
    let engine = c.engine(Settings {
        block_client: ClientConfig {
            neighbours: false,
            cache_budget: 0,
            ..sim_client_config()
        },
        ..settings()
    });
    let db = partition(&engine, "db", named::KIND);
    let head = created(&db, &["a", "b", "c"], b"");
    // Holds the set that wrote the catalog, so the next transaction gets a new one,
    // which has read none of it.
    let holder = begin(&db);
    let mut tx = begin(&db);
    assert_ne!(
        tx.partition_client_address(),
        holder.partition_client_address()
    );
    for i in 0..3 {
        c.stop_server(i);
    }
    // A read that fails before the call edits anything leaves the transaction as it
    // was.
    assert!(matches!(tx.create("d"), Err(Error::Tree(_))));
    // One inside the steps that edit the catalog refuses the commit.
    let failed = tx.delete_name("a").unwrap_err();
    assert!(matches!(failed, Error::Tree(_)), "{failed:?}");
    for i in 0..3 {
        c.start_server(i);
    }
    c.network.run_for(Duration::from_secs(1));
    // A refusal edits nothing, and does not stop the commit.
    let mut other = begin(&db);
    assert!(other.create("a").is_err());
    other.create("e").unwrap();
    let err = tx.commit().unwrap_err();
    assert!(matches!(
        named::Error::of(&err),
        Some(named::Error::Interrupted)
    ));
    assert_eq!(db.head().unwrap(), head);
    drop(holder);
    other.commit().unwrap();
    assert_eq!(names(&db), ["a", "b", "c", "e"]);
}

/// A bare tree transaction's commit to a `named` partition is refused, on the head and
/// off it (the review's finding 1): its tree holds the stamp, write set and log of the
/// commit that made its base, which the merge would otherwise take as its own.
#[test]
fn a_bare_transaction_is_refused() {
    let (_c, _magoi, db) = setup("names_bare");
    // The base: a commit through the handle that changed record 70 and created a name.
    let mut tx = begin(&db);
    tx.put(rk(70), b"handle").unwrap();
    tx.create("n1").unwrap();
    tx.commit().unwrap();

    // Off the head: without the stamp it would take record 70, as the base's write set
    // declares, drop record 72, and replay the base's `Create`.
    let mut bare = db.begin().unwrap();
    bare.put(rk(70), b"bare").unwrap();
    bare.put(rk(72), b"bare").unwrap();
    let mut other = begin(&db);
    other.put(rk(5), b"other").unwrap();
    other.commit().unwrap();
    assert_eq!(rejected(bare.commit()), b"");
    assert_eq!(get(&db, rk(70)), b"handle");
    assert_eq!(get(&db, rk(72)), b"");

    // On the head too.
    let mut bare = db.begin().unwrap();
    bare.put(rk(72), b"bare").unwrap();
    assert_eq!(rejected(bare.commit()), b"");
    assert_eq!(get(&db, rk(72)), b"");

    // The stamp is the base's index: a merged entry keeps its proposal's.
    let base = named::view(&db).unwrap().head();
    let stamp = named::view(&db).unwrap().get(named::STAMP).unwrap();
    assert_eq!(stamp, (base.index - 1).to_le_bytes());
}
