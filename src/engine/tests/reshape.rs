//! Reshape: between whole shapes on `Engine::local`, from sources left at awkward points
//! on the simulator, its refusals, and a reshape stopped after each step.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::support::{quick, rk};
use crate::block_server::BlockServerConfig;
use crate::block_server::files as block_files;
use crate::block_store::{BlockKey, BlockStore, BlockStoreError};
use crate::engine::reshape::{Layout, Step, reshape_dirs, run};
use crate::engine::shape;
use crate::engine::*;
use crate::lookup::{LookupConfig, LookupService, Record, framed};
use crate::model::named;
use crate::partition::{
    MoveStep, append_to_log, cut_log, log_file_name, move_log, new_log_file, old_path, read_log,
    read_log_file, write_log_file,
};
use crate::test_support::names::{pending, pending_under};
use crate::test_support::{
    SimCluster, TempDir, block_of, client_partition, client_settings, failing_syncs,
    partition_server_id, sim_client_config, sim_lookup_config, single_lookup_config,
    tiny_server_config, transact,
};
use crate::transport::sim::SimConfig;
use crate::wire::{AllocId, BlockState, LogEntry, NodeId, PartitionMeta};

/// [`quick`] in `shape`, with small blocks, so that a few commits fill and seal some.
fn config(shape: Shape) -> LocalConfig {
    let mut config = quick();
    config.block_servers = shape.block_servers;
    config.partition_servers = shape.partition_servers;
    config.lookup.replication = shape.replication;
    config.lookup.partition_replication = shape.partition_replication;
    if shape == Shape::single() {
        config.lookup.heartbeat_timeout = LocalConfig::single().lookup.heartbeat_timeout;
    }
    config.block_server.soft_limit = 64 << 10;
    config.block_server.max_allocation = 16 << 10;
    config.block_server.hard_limit = 80 << 10;
    config
}

const PARTITIONS: [&str; 2] = ["a", "b"];

/// The bytes of record `key` as round `round` writes it.
fn bytes(key: u128, round: u128) -> Vec<u8> {
    let len = 2_000 + (key as usize * 1_237) % 18_000;
    (0..len)
        .map(|i| (i as u128 + key * 3 + round) as u8)
        .collect()
}

/// Commits `rounds` rounds to each partition, from round `from`: each puts records
/// `0..6` again and a record of the round's own.
fn fill(engine: &Engine, from: u128, rounds: u128) {
    for name in PARTITIONS {
        let db = engine.partition(name).unwrap();
        for round in from..from + rounds {
            transact(&db, |tx| {
                for key in [round % 6, 100 + round] {
                    tx.put(rk(key), &bytes(key, round))?;
                }
                Ok::<_, Error>(())
            })
            .unwrap();
        }
    }
}

/// Every record of a view, by key.
fn contents<C: Connector>(view: &View<C>) -> BTreeMap<u128, Vec<u8>> {
    view.keys(..)
        .map(|key| {
            let key = key.unwrap();
            (key.as_u128(), view.get(key).unwrap())
        })
        .collect()
}

/// For each partition: its head, and its records at every entry up to it.
type Seen = BTreeMap<String, (Head, Vec<BTreeMap<u128, Vec<u8>>>)>;

fn seen(engine: &Engine) -> Seen {
    PARTITIONS
        .iter()
        .map(|&name| {
            let db = engine.partition(name).unwrap();
            let head = db.head().unwrap();
            let entries = (1..=head.index)
                .map(|i| contents(&db.view_at(i).unwrap()))
                .collect();
            (name.to_string(), (head, entries))
        })
        .collect()
}

/// After a reshape, every partition's head has the root it had, every entry up to it
/// reads the same, and the new epoch added only no-op entries after it.
fn assert_same(before: &Seen, after: &Seen) {
    for (name, (head, entries)) in before {
        let (now, now_entries) = &after[name];
        assert_eq!(now.root, head.root, "{name}");
        assert!(now.index > head.index, "{name}: {now:?} after {head:?}");
        assert_eq!(&now_entries[..entries.len()], &entries[..], "{name}");
        for later in &now_entries[entries.len()..] {
            assert_eq!(later, entries.last().unwrap(), "{name}");
        }
    }
}

/// Every file under `dir`, with its bytes, but sealed files part way through being
/// written: a stopped system's disk worker may still be writing one, since stopping a
/// system does not wait for its workers, and a reshape neither reads nor copies them.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let temporary = path
                .extension()
                .is_some_and(|x| x == "build" || x == "fetch");
            if path.is_dir() {
                stack.push(path);
            } else if !temporary {
                out.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

fn sealed_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "sealed")
        })
        .count()
}

fn kind(result: Result<Reshaped, Error>) -> io::ErrorKind {
    match result {
        Err(Error::Io(err)) => err.kind(),
        other => panic!("not refused: {other:?}"),
    }
}

fn start_kind(dir: &Path, shape: Shape) -> io::ErrorKind {
    match Engine::local(dir, config(shape)) {
        Err(Error::Io(err)) => err.kind(),
        Err(err) => panic!("{err}"),
        Ok(_) => panic!("{} started", dir.display()),
    }
}

/// A system of `shape` in `dir`, with two partitions and `rounds` rounds of commits,
/// stopped once at least one block is sealed, if `sealed`.
fn made_with(dir: &Path, shape: Shape, rounds: u128, sealed: bool) -> Seen {
    let engine = Engine::local(dir, config(shape)).unwrap();
    for name in PARTITIONS {
        engine
            .create_partition(name, named::KIND, TreeCaps::DEFAULT)
            .unwrap();
    }
    fill(&engine, 0, rounds);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while sealed && sealed_files(&dir.join("block-0")) == 0 {
        assert!(std::time::Instant::now() < deadline, "no block was sealed");
        std::thread::sleep(Duration::from_millis(20));
    }
    seen(&engine)
}

/// [`made_with`], with a block sealed.
fn made(dir: &Path, shape: Shape, rounds: u128) -> Seen {
    made_with(dir, shape, rounds, true)
}

#[test]
fn single_to_three_and_back_keeps_every_entry() {
    let base = TempDir::new("reshape_single_three");
    let (one, three, back) = (
        base.path().join("one"),
        base.path().join("three"),
        base.path().join("back"),
    );
    let before = made(&one, Shape::single(), 6);
    let source = files(&one);

    let promoted = reshape(&one, &three, Shape::whole(3, 3)).unwrap();
    assert_eq!(files(&one), source, "the source is read, not changed");
    assert_eq!(promoted.from, Shape::single());
    assert_eq!(promoted.to, Shape::whole(3, 3));
    assert!(
        promoted.sealed_blocks > 0 && promoted.open_blocks > 0,
        "{promoted:?}"
    );
    assert_eq!(promoted.partitions, 2);
    // Nothing is left behind but a sealed file a stopped disk worker may still have
    // been writing (see `files`).
    assert!(
        promoted
            .left_behind
            .iter()
            .all(|p| p.extension().is_some_and(|x| x == "build")),
        "{promoted:?}"
    );
    assert_eq!(shape::read(&three).unwrap(), Some(Shape::whole(3, 3)));
    let report = shape_of(&three).unwrap();
    assert!(report.fits(), "{report}");
    for i in 0..3 {
        assert_eq!(
            files(&three.join(format!("block-{i}"))).len(),
            files(&one.join("block-0")).len(),
            "block-{i} holds every block"
        );
    }

    let middle = {
        let engine = Engine::local(&three, config(Shape::whole(3, 3))).unwrap();
        assert_same(&before, &seen(&engine));
        fill(&engine, 6, 2);
        seen(&engine)
    };

    let demoted = reshape(&three, &back, Shape::single()).unwrap();
    assert_eq!(demoted.from, Shape::whole(3, 3));
    let engine = Engine::local(&back, config(Shape::single())).unwrap();
    assert_same(&middle, &seen(&engine));
    // The demoted system commits, and seals the blocks it fills.
    let sealed = sealed_files(&back.join("block-0"));
    fill(&engine, 8, 4);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while sealed_files(&back.join("block-0")) <= sealed {
        assert!(std::time::Instant::now() < deadline, "no block was sealed");
        std::thread::sleep(Duration::from_millis(20));
    }
    let db = engine.partition("a").unwrap();
    let view = db.view().unwrap();
    assert_eq!(view.get(rk(111)).unwrap(), bytes(111, 11));
}

#[test]
fn three_to_five_keeps_every_entry() {
    let base = TempDir::new("reshape_three_five");
    let (three, five) = (base.path().join("three"), base.path().join("five"));
    let before = made(&three, Shape::whole(3, 3), 5);
    let done = reshape(&three, &five, Shape::whole(5, 5)).unwrap();
    assert_eq!(done.to, Shape::whole(5, 5));
    let engine = Engine::local(&five, config(Shape::whole(5, 5))).unwrap();
    assert_same(&before, &seen(&engine));
    fill(&engine, 5, 2);
    let db = engine.partition("b").unwrap();
    assert_eq!(db.view().unwrap().get(rk(106)).unwrap(), bytes(106, 6));
}

/// A source made with the simulator, laid out as `SimCluster` lays one out.
fn sim_layout(dir: &Path, shape: Shape) -> Layout {
    Layout {
        dir: dir.to_path_buf(),
        lookup: dir.join("lookup"),
        block_servers: (0..shape.block_servers)
            .map(|i| (NodeId(1 + i as u64), dir.join(format!("server-{i}"))))
            .collect(),
        partition_servers: (0..shape.partition_servers)
            .map(|i| (partition_server_id(i), dir.join(format!("partition-{i}"))))
            .collect(),
    }
}

/// A system on the simulator, in `dir`, of a whole `shape`, started from its files.
fn sim_system(dir: TempDir, shape: Shape) -> SimCluster {
    let lookup = LookupConfig {
        replication: shape.replication,
        partition_replication: shape.partition_replication,
        ..if shape == Shape::single() {
            single_lookup_config()
        } else {
            sim_lookup_config()
        }
    };
    let mut c = SimCluster::in_dir(
        dir,
        SimConfig::default(),
        shape.block_servers,
        tiny_server_config(),
        lookup,
    );
    c.add_partition_servers(shape.partition_servers);
    c
}

/// Promoted from the single shape, the system loses a partition server and still
/// commits, and loses a block server and still reads.
#[test]
fn a_promoted_system_loses_a_server_and_still_commits() {
    let source = SimCluster::with_shape(
        "reshape_promote_source",
        SimConfig::default(),
        Shape::single(),
        tiny_server_config(),
        single_lookup_config(),
    );
    let expected: Vec<(u128, Vec<u8>)> = (0..20u128)
        .map(|k| (k, bytes(k, 1)[..200].to_vec()))
        .collect();
    {
        let engine = source.engine(client_settings());
        let db = client_partition(&engine, "db", named::KIND);
        for (key, value) in &expected {
            transact(&db, |tx| tx.put(rk(*key), value)).unwrap();
        }
    }
    source.stop_all();
    shape::write(source.dir(), Shape::single()).unwrap();
    let target = TempDir::new("reshape_promote_target");
    let done = run(
        &sim_layout(source.dir(), Shape::single()),
        Shape::single(),
        &sim_layout(target.path(), Shape::whole(3, 3)),
        Shape::whole(3, 3),
        Step::Done,
    )
    .unwrap();
    assert!(done.sealed_blocks > 0, "{done:?}");
    drop(source);

    let c = sim_system(target, Shape::whole(3, 3));
    let engine = c.engine(client_settings());
    let db = engine.partition("db").unwrap();
    for (key, value) in &expected {
        assert_eq!(&named::view(&db).unwrap().get(rk(*key)).unwrap(), value);
    }
    // A partition server lost: the other two members elect a primary and commit.
    c.stop_partition_server(0);
    c.network.run_for(Duration::from_secs(2));
    transact(&db, |tx| tx.put(rk(99), b"after a server was lost")).unwrap();
    assert_eq!(
        named::view(&db).unwrap().get(rk(99)).unwrap(),
        b"after a server was lost"
    );
    // A block server lost: every block is still read from the other two. A write
    // needs every server of a block's set, and in a whole shape every set names every
    // block server, so writes wait for it to come back.
    c.stop_server(0);
    c.network.run_for(Duration::from_secs(2));
    for (key, value) in &expected {
        assert_eq!(&named::view(&db).unwrap().get(rk(*key)).unwrap(), value);
    }
    c.start_server(0);
    c.network.run_for(Duration::from_secs(2));
    transact(&db, |tx| tx.put(rk(100), b"after it came back")).unwrap();
    assert_eq!(
        named::view(&db).unwrap().get(rk(100)).unwrap(),
        b"after it came back"
    );
}

/// Appends `records` to the journal in `lookup`, as the service would have.
fn journal_append(lookup: &Path, records: &[Record]) {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(lookup.join("lookup.journal"))
        .unwrap();
    for record in records {
        file.write_all(&framed(record)).unwrap();
    }
}

/// Marks block `block_id`'s open file in `dir` frozen, as a freeze does.
fn freeze(dir: &Path, block_id: u64) {
    let path = block_files::open_path(dir, block_id);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[6] |= 1;
    std::fs::write(&path, &bytes).unwrap();
}

/// Builds block `block_id`'s sealed file in `dir` from its open file there, as a
/// builder does, and returns its version.
fn build(dir: &Path, block_id: u64) -> (u64, u32) {
    let file = block_files::read_open(&block_files::open_path(dir, block_id), block_id).unwrap();
    let mut allocations: Vec<(u64, Vec<u8>)> = file
        .entries
        .iter()
        .map(|e| {
            (
                (u64::from(e.client_id) << 32) | u64::from(e.seq),
                e.bytes.clone(),
            )
        })
        .collect();
    allocations.sort();
    let path = block_files::sealed_path(dir, block_id);
    crate::block_server::write_sealed_file(&path, block_id, &allocations, 128);
    block_files::check_sealed(&path, block_id).unwrap()
}

/// A source of three servers of each kind, stopped with three blocks part way through
/// their seals (one frozen, one built and not recorded, one sealed with one holder),
/// one member's log holding an entry appended and not committed, and another's
/// shorter. Reshaped to the single shape and to three of each, each target starts,
/// reads every record, keeps the longest log, and ends each seal. The blocks are large
/// enough that none fills, so the three block clients' writes stay in the three blocks
/// of the open pool, whatever the commits wrote before them.
#[test]
fn sources_stopped_at_awkward_points() {
    let lookup = LookupConfig {
        open_pool_size: 3,
        ..sim_lookup_config()
    };
    let server = BlockServerConfig {
        soft_limit: 64 << 10,
        hard_limit: 128 << 10,
        ..tiny_server_config()
    };
    let mut source = SimCluster::with_shape(
        "reshape_awkward_source",
        SimConfig::default(),
        Shape::whole(3, 3),
        server,
        lookup,
    );
    let expected: Vec<(u128, Vec<u8>)> = (0..30u128)
        .map(|k| (k, bytes(k, 2)[..150].to_vec()))
        .collect();
    {
        let engine = source.engine(client_settings());
        let db = client_partition(&engine, "db", named::KIND);
        for (key, value) in &expected {
            transact(&db, |tx| tx.put(rk(*key), value)).unwrap();
        }
    }
    // Three block clients, each handed another block of the open pool of three, write
    // a few allocations each.
    let mut allocations = Vec::new();
    for n in 0..3u128 {
        let mut client = source.client(sim_client_config());
        for k in 0..3u128 {
            let value = bytes(n * 10 + k, 3)[..100].to_vec();
            allocations.push((client.write(&value).unwrap(), value));
        }
    }
    source.stop_all();
    let dir = source.dir().to_path_buf();
    shape::write(&dir, Shape::whole(3, 3)).unwrap();
    let journal = LookupService::read_only(&dir.join("lookup")).unwrap();
    let servers: Vec<PathBuf> = (0..3).map(|i| source.server_dir(i)).collect();
    let mut open: Vec<u64> = allocations.iter().map(|(k, _)| block_of(*k)).collect();
    open.dedup();
    for b in journal.block_summaries() {
        if open.contains(&b.block_id) {
            assert_eq!(b.state, BlockState::Open);
        }
    }
    let partition = journal.partition_summaries()[0].partition_id;
    drop(journal);
    assert_eq!(open.len(), 3, "{open:?}");
    let (frozen, built, held) = (open[0], open[1], open[2]);
    for block in [frozen, built, held] {
        for dir in &servers {
            freeze(dir, block);
        }
    }
    build(&servers[0], built);
    let (length, checksum) = build(&servers[1], held);
    journal_append(
        &dir.join("lookup"),
        &[
            Record::SealStarted { block_id: frozen },
            Record::SealStarted { block_id: built },
            Record::SealStarted { block_id: held },
            Record::Sealed {
                block_id: held,
                length,
                checksum,
            },
            Record::CopyHeld {
                block_id: held,
                server: NodeId(2),
            },
        ],
    );
    // Member 0's log gains an entry no majority acknowledged; member 2's loses its last.
    let log = |i: usize| {
        source
            .partition_server_dir(i)
            .join(log_file_name(partition))
    };
    let (whole, _) = read_log_file(&log(0)).unwrap();
    let last = *whole.entries.last().unwrap();
    let appended = LogEntry {
        index: last.index + 1,
        commit_id: (77 << 32) | 1,
        ..last
    };
    append_to_log(&log(0), &[appended]).unwrap();
    cut_log(&log(2), last.index - 1).unwrap();
    // As `Engine::local` leaves one, which the reshape takes.
    std::fs::write(dir.join("magoi.lock"), b"").unwrap();
    let before = files(&dir);

    for to in [Shape::single(), Shape::whole(3, 3)] {
        let target = TempDir::new("reshape_awkward_target");
        let done = run(
            &sim_layout(&dir, Shape::whole(3, 3)),
            Shape::whole(3, 3),
            &sim_layout(target.path(), to),
            to,
            Step::Done,
        )
        .unwrap();
        assert_eq!(files(&dir), before, "the source is read, not changed");
        assert_eq!(done.entries, last.index + 1, "the longest log is kept");
        let mut c = sim_system(target, to);
        let engine = c.engine(client_settings());
        let db = engine.partition("db").unwrap();
        let head = db.head().unwrap();
        assert!(head.index > last.index + 1, "{head:?}");
        let view = named::view(&db).unwrap();
        for (key, value) in &expected {
            assert_eq!(&view.get(rk(*key)).unwrap(), value, "{to}");
        }
        drop(view);
        let reader = c.client(ClientConfig {
            cache_budget: 0,
            ..sim_client_config()
        });
        for (key, value) in &allocations {
            assert_eq!(reader.read(*key).as_ref(), Ok(value), "{to}");
        }
        // Each seal the source left part way ends.
        let probe = c.endpoint();
        for block in [frozen, built, held] {
            let mut sealed = false;
            for _ in 0..100 {
                if let BlockState::Sealed { .. } = crate::test_support::locate(&probe, block).1 {
                    sealed = true;
                    break;
                }
                c.network.run_for(Duration::from_millis(100));
            }
            assert!(sealed, "block {block}, {to}");
        }
        let (_, target_log) =
            read_log(&c.partition_server_dir(0).join(log_file_name(partition))).unwrap();
        assert_eq!(target_log[last.index as usize], appended);
        transact(&db, |tx| tx.put(rk(500), b"after")).unwrap();
    }
}

#[test]
fn refusals() {
    let base = TempDir::new("reshape_refusals");
    let src = base.path().join("src");
    let target = |name: &str| base.path().join(name);
    made(&src, Shape::whole(3, 3), 3);
    let whole = Shape::whole(3, 3);

    // A running source.
    {
        let _running = Engine::local(&src, config(whole)).unwrap();
        assert_eq!(
            kind(reshape(&src, target("t1"), whole)),
            io::ErrorKind::ResourceBusy
        );
    }
    // A target that is not empty.
    std::fs::create_dir_all(target("t2")).unwrap();
    std::fs::write(target("t2").join("x"), b"x").unwrap();
    assert_eq!(
        kind(reshape(&src, target("t2"), whole)),
        io::ErrorKind::AlreadyExists
    );
    // A shape that is not whole, as the target's.
    let not_whole = Shape {
        replication: 2,
        ..whole
    };
    assert_eq!(
        kind(reshape(&src, target("t3"), not_whole)),
        io::ErrorKind::InvalidInput
    );
    // A source whose shape is not whole.
    let odd = base.path().join("odd");
    made_with(&odd, not_whole, 1, false);
    assert_eq!(
        kind(reshape(&odd, target("t4"), whole)),
        io::ErrorKind::InvalidInput
    );
    // A source with no shape file.
    let bare = base.path().join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    assert_eq!(
        kind(reshape(&bare, target("t5"), whole)),
        io::ErrorKind::InvalidData
    );
    // A journal that does not fit its shape file.
    let misfit = base.path().join("misfit");
    made_with(&misfit, whole, 1, false);
    std::fs::rename(misfit.join("block-2"), misfit.join("spare")).unwrap();
    shape::write(&misfit, Shape::whole(2, 3)).unwrap();
    let report = shape_of(&misfit).unwrap();
    assert!(!report.fits(), "{report}");
    assert_eq!(
        kind(reshape(&misfit, target("t6"), whole)),
        io::ErrorKind::InvalidData
    );
    // A journal lost from a system whose servers hold files.
    let no_journal = base.path().join("no_journal");
    made_with(&no_journal, whole, 1, false);
    std::fs::remove_file(no_journal.join("lookup").join("lookup.journal")).unwrap();
    match shape_of(&no_journal) {
        Err(Error::Io(err)) => assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}"),
        other => panic!("not refused: {other:?}"),
    }
    assert_eq!(
        kind(reshape(&no_journal, target("t9"), whole)),
        io::ErrorKind::InvalidData
    );
    // Nothing was written for any of these, so the same reshape can run again.
    for t in ["t1", "t3", "t4", "t5", "t6", "t9"] {
        assert!(!target(t).exists(), "{t}");
    }

    // A block with no sound copy anywhere: refused part way, leaving a target that does
    // not start.
    let lost = base.path().join("lost");
    made(&lost, whole, 3);
    let journal = LookupService::read_only(&lost.join("lookup")).unwrap();
    let block = journal.block_summaries()[0].block_id;
    drop(journal);
    for i in 0..3 {
        let dir = lost.join(format!("block-{i}"));
        let _ = std::fs::remove_file(block_files::sealed_path(&dir, block));
        let _ = std::fs::remove_file(block_files::open_path(&dir, block));
    }
    assert_eq!(
        kind(reshape(&lost, target("t7"), whole)),
        io::ErrorKind::InvalidData
    );
    assert_eq!(start_kind(&target("t7"), whole), io::ErrorKind::InvalidData);

    // Logs from fewer than a majority of a partition's members.
    let few = base.path().join("few");
    made(&few, whole, 2);
    let journal = LookupService::read_only(&few.join("lookup")).unwrap();
    let partition = journal.partition_summaries()[0].partition_id;
    drop(journal);
    for i in 0..2 {
        std::fs::remove_file(
            few.join(format!("partition-{i}"))
                .join(log_file_name(partition)),
        )
        .unwrap();
    }
    assert_eq!(
        kind(reshape(&few, target("t8"), whole)),
        io::ErrorKind::InvalidData
    );
    assert_eq!(start_kind(&target("t8"), whole), io::ErrorKind::InvalidData);
}

/// A partition the lookup service journaled, with its first epoch, before a majority
/// of its members created their logs (a system stopped just after `create_partition`
/// returned; here one member of three has its log) is copied with a new log on every
/// member. The target elects a primary for it and commits, and the partitions given a
/// primary keep every entry.
#[test]
fn a_partition_never_given_a_primary_is_copied_with_new_logs() {
    let base = TempDir::new("reshape_never_appointed");
    let src = base.path().join("src");
    let whole = Shape::whole(3, 3);
    let before = made_with(&src, whole, 2, false);
    let journal = LookupService::read_only(&src.join("lookup")).unwrap();
    let partitions = journal.partition_summaries();
    drop(journal);
    let partition_id = partitions.iter().map(|p| p.partition_id).max().unwrap() + 1;
    let meta = PartitionMeta {
        name: "c".to_string(),
        kind: named::KIND.to_string(),
        caps: TreeCaps::DEFAULT,
        group: 1,
        line: 0,
    };
    journal_append(
        &src.join("lookup"),
        &[
            Record::PartitionCreated {
                partition_id,
                meta: meta.clone(),
                members: partitions[0].members.clone(),
                retention: crate::wire::Retention::default(),
            },
            Record::EpochStarted {
                partition_id,
                epoch: 1,
            },
        ],
    );
    let (_, bytes) = new_log_file(&meta);
    write_log_file(
        &src.join("partition-0").join(log_file_name(partition_id)),
        &bytes,
    )
    .unwrap();

    let target = base.path().join("target");
    let done = reshape(&src, &target, Shape::single()).unwrap();
    assert_eq!(done.partitions, 3, "{done}");
    let engine = Engine::local(&target, config(Shape::single())).unwrap();
    assert_same(&before, &seen(&engine));
    let db = engine.partition("c").unwrap();
    transact(&db, |tx| tx.put(rk(1), b"first")).unwrap();
    assert_eq!(named::view(&db).unwrap().get(rk(1)).unwrap(), b"first");
}

/// A directory with a shape file, no journal and no server files, a system stopped
/// before its lookup service first opened, holds nothing, and reshapes to a system
/// that starts empty. (With server files, the journal was lost: `refusals`.)
#[test]
fn a_system_stopped_before_its_journal_was_made_reshapes_empty() {
    let base = TempDir::new("reshape_no_journal");
    let src = base.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    shape::write(&src, Shape::single()).unwrap();
    let report = shape_of(&src).unwrap();
    assert_eq!((report.blocks, report.partitions), (0, 0), "{report}");
    assert!(report.fits(), "{report}");

    let target = base.path().join("target");
    let to = Shape::whole(3, 3);
    let done = reshape(&src, &target, to).unwrap();
    assert_eq!(
        (done.sealed_blocks, done.open_blocks, done.partitions),
        (0, 0, 0),
        "{done}"
    );
    let engine = Engine::local(&target, config(to)).unwrap();
    engine
        .create_partition("a", named::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let db = engine.partition("a").unwrap();
    transact(&db, |tx| tx.put(rk(1), b"first")).unwrap();
    assert_eq!(named::view(&db).unwrap().get(rk(1)).unwrap(), b"first");
}

/// A reshape stopped after each of its steps leaves the source as it was, and, once it
/// has taken the target (after the first step, which writes nothing), a target that
/// `Engine::local` refuses and that a second reshape will not write into.
#[test]
fn a_reshape_stopped_after_any_step_leaves_the_source_and_a_target_that_does_not_start() {
    let base = TempDir::new("reshape_stopped");
    let src = base.path().join("src");
    let before = made(&src, Shape::single(), 4);
    let source = files(&src);
    let to = Shape::whole(3, 3);
    for (n, step) in [
        Step::Checked,
        Step::Replayed,
        Step::Settled,
        Step::Blocks,
        Step::Logs,
        Step::Journal,
        Step::Verified,
    ]
    .into_iter()
    .enumerate()
    {
        let target = base.path().join(format!("stopped-{n}"));
        reshape_dirs(&src, &target, to, step).unwrap();
        assert_eq!(files(&src), source, "{step:?}");
        if step == Step::Checked {
            assert!(!target.exists());
            continue;
        }
        assert!(!target.join("magoi.shape").exists(), "{step:?}");
        // What makes the target refused is durable from the start, and every name in it
        // before the shape file is written.
        assert!(!pending(base.path()).contains(&target), "{step:?}");
        assert!(!pending(&target).contains(&target.join("lookup")));
        if step >= Step::Journal {
            assert_eq!(pending_under(&target), Vec::<PathBuf>::new(), "{step:?}");
        }
        assert_eq!(
            start_kind(&target, to),
            io::ErrorKind::InvalidData,
            "{step:?}"
        );
        assert_eq!(
            kind(reshape(&src, &target, to)),
            io::ErrorKind::AlreadyExists,
            "{step:?}"
        );
    }
    let target = base.path().join("done");
    reshape_dirs(&src, &target, to, Step::Done).unwrap();
    assert_eq!(pending_under(&target), Vec::<PathBuf>::new());
    let engine = Engine::local(&target, config(to)).unwrap();
    assert_same(&before, &seen(&engine));
}

/// A reshape that cannot make a name in its target durable fails, and leaves no shape
/// file: the operator, who may delete the source once it succeeds, is told.
#[test]
fn a_reshape_whose_names_may_be_lost_fails_with_no_shape_file() {
    let base = TempDir::new("reshape_names");
    let src = base.path().join("src");
    made(&src, Shape::single(), 4);
    for (n, name) in ["lookup", "block-0", "block-2", "partition-0", "partition-2"]
        .into_iter()
        .enumerate()
    {
        let target = base.path().join(format!("target-{n}"));
        failing_syncs::fail(&target.join(name));
        let reshaped = reshape(&src, &target, Shape::whole(3, 3));
        failing_syncs::heal(&target.join(name));
        assert!(matches!(reshaped, Err(Error::Io(_))), "{name}");
        assert!(!target.join("magoi.shape").exists(), "{name}");
    }
}

/// A sealed copy that fails its check is passed over for a sound one on another
/// server, and reported as left behind, as is a file set aside as `.corrupt`. Two open
/// copies of one allocation that differ are refused.
#[test]
fn damaged_copies_are_passed_over_and_differing_ones_refused() {
    let mut source = SimCluster::with_shape(
        "reshape_damaged_source",
        SimConfig::default(),
        Shape::whole(3, 3),
        tiny_server_config(),
        sim_lookup_config(),
    );
    let mut client = source.client(sim_client_config());
    let written: Vec<(crate::block_store::BlockKey, Vec<u8>)> = (0..40u128)
        .map(|k| {
            let value = bytes(k, 4)[..60].to_vec();
            (client.write(&value).unwrap(), value)
        })
        .collect();
    drop(client);
    source.network.run_for(Duration::from_secs(3));
    let sealed_block = written
        .iter()
        .map(|(k, _)| block_of(*k))
        .find(|&b| (0..3).all(|i| block_files::sealed_path(&source.server_dir(i), b).exists()))
        .expect("a block sealed everywhere");
    let open_block = block_of(written.last().unwrap().0);
    assert!(block_files::open_path(&source.server_dir(1), open_block).exists());
    source.stop_all();
    let dir = source.dir().to_path_buf();
    shape::write(&dir, Shape::whole(3, 3)).unwrap();
    std::fs::write(dir.join("magoi.lock"), b"").unwrap();

    // Server 0's sealed copy is damaged in a chunk; server 2 has a file set aside.
    let damaged = block_files::sealed_path(&source.server_dir(0), sealed_block);
    let mut file = std::fs::read(&damaged).unwrap();
    file[21] ^= 0x10;
    std::fs::write(&damaged, &file).unwrap();
    let corrupt = source.server_dir(2).join("00000000000000ff.corrupt");
    std::fs::write(&corrupt, b"set aside").unwrap();
    let sound = std::fs::read(block_files::sealed_path(
        &source.server_dir(1),
        sealed_block,
    ))
    .unwrap();

    let target = TempDir::new("reshape_damaged_target");
    let to = Shape::whole(3, 3);
    let done = run(
        &sim_layout(&dir, to),
        to,
        &sim_layout(target.path(), to),
        to,
        Step::Done,
    )
    .unwrap();
    assert!(done.left_behind.contains(&damaged), "{done:?}");
    assert!(done.left_behind.contains(&corrupt), "{done:?}");
    for i in 0..3 {
        let copy = target.path().join(format!("server-{i}"));
        assert_eq!(
            std::fs::read(block_files::sealed_path(&copy, sealed_block)).unwrap(),
            sound
        );
    }

    // Server 1's copy of the open block's first allocation holds other bytes, with a
    // checksum that fits them.
    let path = block_files::open_path(&source.server_dir(1), open_block);
    let mut open = block_files::read_open(&path, open_block).unwrap();
    let first = &mut open.entries[0];
    first.bytes[0] ^= 1;
    let id = crate::wire::AllocId {
        block_id: open_block,
        client_id: first.client_id,
        seq: first.seq,
    };
    first.checksum = crate::wire::allocation_checksum(id, &first.bytes);
    std::fs::remove_file(&path).unwrap();
    block_files::write_open(&path, open_block, &open).unwrap();
    let target = TempDir::new("reshape_differing_target");
    let refused = run(
        &sim_layout(&dir, to),
        to,
        &sim_layout(target.path(), to),
        to,
        Step::Done,
    )
    .unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
    assert!(refused.to_string().contains("differ"), "{refused}");
}

/// A source whose three members have moved different numbers of entries out to their
/// old files: all but the last, all but the last three, and none. The first member's
/// log is copied, its old file with it: two entries no majority acknowledged make it
/// the longest, and one the second member's. Reshaped to the single shape and to three of
/// each, every entry reads as it did. With its old entries damaged, it counts as having
/// no log, and the copy is the second member's; with the second's damaged too, fewer
/// than a majority have a log, and the partition is refused.
#[test]
fn logs_whose_members_moved_different_numbers_of_entries() {
    let base = TempDir::new("reshape_moved");
    let src = base.path().join("src");
    let whole = Shape::whole(3, 3);
    let before = made_with(&src, whole, 4, false);
    let journal = LookupService::read_only(&src.join("lookup")).unwrap();
    let partitions = journal.partition_summaries();
    drop(journal);
    let log = |i: usize, partition: u64| {
        src.join(format!("partition-{i}"))
            .join(log_file_name(partition))
    };
    for p in &partitions {
        let (head, _) = &before[&p.meta.name];
        for (i, keep) in [(0, 1), (1, 3)] {
            move_log(&log(i, p.partition_id), head.index - keep, MoveStep::Done).unwrap();
        }
        let (moved, _) = read_log_file(&log(0, p.partition_id)).unwrap();
        assert_eq!(moved.start.index, head.index - 1);
        let last = *moved.entries.last().unwrap();
        let after = |n: u64| LogEntry {
            index: last.index + n,
            commit_id: (77 << 32) | n,
            ..last
        };
        append_to_log(&log(0, p.partition_id), &[after(1), after(2)]).unwrap();
        append_to_log(&log(1, p.partition_id), &[after(1)]).unwrap();
    }
    // The start of the log copied, `keep` entries before each head.
    let copy = |name: &str, to: Shape, keep: u64| {
        let target = base.path().join(name);
        let done = reshape(&src, &target, to).unwrap();
        for p in &partitions {
            let (head, _) = &before[&p.meta.name];
            for i in 0..to.partition_servers {
                let path = target
                    .join(format!("partition-{i}"))
                    .join(log_file_name(p.partition_id));
                let (copied, _) = read_log_file(&path).unwrap();
                assert_eq!(copied.start.index, head.index - keep, "{name}");
                let old = std::fs::metadata(old_path(&path)).unwrap().len();
                assert_eq!(old, (head.index - keep) * 69, "{name}");
            }
        }
        let engine = Engine::local(&target, config(to)).unwrap();
        assert_same(&before, &seen(&engine));
        fill(&engine, 4, 1);
        done
    };
    copy("single", Shape::single(), 1);
    copy("three", whole, 1);

    // Member 0's old entries damaged: the copy is member 1's.
    let damage = |i: usize, partition: u64| {
        let path = old_path(&log(i, partition));
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[50] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
    };
    for p in &partitions {
        damage(0, p.partition_id);
    }
    copy("damaged", Shape::single(), 3);
    // And member 1's: refused.
    damage(1, partitions[0].partition_id);
    assert_eq!(
        kind(reshape(&src, base.path().join("refused"), whole)),
        io::ErrorKind::InvalidData
    );
}

/// A stopped source with one sealed block: the source, the block, what was written there,
/// and the version of its sealed file.
type OneBlock = (SimCluster, u64, Vec<(BlockKey, Vec<u8>)>, (u64, u32));

/// A source of `shape` with one sealed block of 12 allocations, stopped.
fn one_sealed_block(name: &str, shape: Shape) -> OneBlock {
    let mut source = SimCluster::with_shape(
        name,
        SimConfig::default(),
        shape,
        BlockServerConfig {
            soft_limit: 64 << 10,
            hard_limit: 128 << 10,
            ..tiny_server_config()
        },
        LookupConfig {
            max_open_age: Duration::from_secs(1),
            ..sim_lookup_config()
        },
    );
    let mut client = source.client(sim_client_config());
    let written: Vec<(BlockKey, Vec<u8>)> = (0..12u128)
        .map(|k| {
            let value = bytes(k, 4)[..60].to_vec();
            (client.write(&value).unwrap(), value)
        })
        .collect();
    drop(client);
    source.network.run_for(Duration::from_secs(3));
    source.stop_all();
    let block = block_of(written[0].0);
    assert!(written.iter().all(|(key, _)| block_of(*key) == block));
    let dir = source.dir().to_path_buf();
    shape::write(&dir, shape).unwrap();
    std::fs::write(dir.join("magoi.lock"), b"").unwrap();
    let path = block_files::sealed_path(&source.server_dir(0), block);
    let version = block_files::check_sealed(&path, block).unwrap();
    (source, block, written, version)
}

/// Puts a sealed file of `block` with only `kept` in place of the one in `dir`, as a
/// rewrite does, and returns its version.
fn put_rewritten(dir: &Path, block: u64, kept: &[(BlockKey, Vec<u8>)]) -> (u64, u32) {
    let allocations: Vec<(u64, Vec<u8>)> = (kept.iter())
        .map(|(key, bytes)| (AllocId::from_u128(key.as_u128()).local(), bytes.clone()))
        .collect();
    let path = block_files::sealed_path(dir, block);
    std::fs::remove_file(&path).unwrap();
    crate::block_server::write_sealed_file(&path, block, &allocations, 128);
    block_files::check_sealed(&path, block).unwrap()
}

/// A system stopped in the middle of a rewrite. In the first source the server had put the
/// new file in place, and the journal did not know yet. In the second the journal names the
/// new file, and the only server that had it lost it. The target takes the file there is,
/// and its journal names that one.
#[test]
fn a_block_stopped_during_a_rewrite_is_copied_in_the_version_there_is() {
    let single = one_sealed_block("reshape_rewritten_single", Shape::single());
    let three = one_sealed_block("reshape_rewritten_three", Shape::whole(3, 3));
    for (first, (source, block, written, old)) in [(true, single), (false, three)] {
        let dir = source.dir().to_path_buf();
        let kept = &written[..4];
        let new = put_rewritten(&source.server_dir(0), block, kept);
        assert!(new.0 < old.0);
        let mut expected = (new, kept);
        if !first {
            let (length, checksum) = new;
            let sealed = Record::Sealed {
                block_id: block,
                length,
                checksum,
            };
            let server = NodeId(1);
            let held = Record::CopyHeld {
                block_id: block,
                server,
            };
            journal_append(&dir.join("lookup"), &[sealed, held]);
            // The server's disk was replaced. It was asked about the block since, and has
            // an empty open file that it knows to be incomplete.
            std::fs::remove_file(block_files::sealed_path(&source.server_dir(0), block)).unwrap();
            let empty = block_files::OpenFile {
                group: crate::wire::NO_GROUP,
                frozen: true,
                incomplete: true,
                entries: Vec::new(),
            };
            let open = block_files::open_path(&source.server_dir(0), block);
            block_files::write_open(&open, block, &empty).unwrap();
            // Another server's file holds less than the third's, so the third's is taken.
            put_rewritten(&source.server_dir(1), block, &written[..6]);
            expected = (old, &written);
        }
        let from = if first {
            Shape::single()
        } else {
            Shape::whole(3, 3)
        };
        for to in [Shape::single(), Shape::whole(3, 3)] {
            let target = TempDir::new("reshape_rewritten_target");
            let layout = sim_layout(target.path(), to);
            let done = run(&sim_layout(&dir, from), from, &layout, to, Step::Done).unwrap();
            let less = block_files::sealed_path(&source.server_dir(1), block);
            assert_eq!(done.left_behind.contains(&less), !first, "{done:?}");
            let mut c = sim_system(target, to);
            let probe = c.endpoint();
            let ((length, checksum), written) = expected;
            let state = BlockState::Sealed { length, checksum };
            assert_eq!(crate::test_support::locate(&probe, block).1, state, "{to}");
            for (key, value) in written {
                for &server in &c.servers {
                    let got = crate::test_support::read_from(&probe, server, *key);
                    assert_eq!(got.as_ref(), Some(value), "{to}");
                }
            }
        }
    }
}

/// A block that was freed is not copied, though a server that was away still has its file.
/// Its id is not used again in the target.
#[test]
fn a_freed_block_is_left_behind() {
    let shape = Shape::single();
    let (source, block, written, _) = one_sealed_block("reshape_freed", shape);
    let dir = source.dir().to_path_buf();
    journal_append(&dir.join("lookup"), &[Record::Freed { block_id: block }]);
    let target = TempDir::new("reshape_freed_target");
    let layout = sim_layout(target.path(), shape);
    let done = run(&sim_layout(&dir, shape), shape, &layout, shape, Step::Done).unwrap();
    let path = block_files::sealed_path(&source.server_dir(0), block);
    assert!(done.left_behind.contains(&path), "{done:?}");
    let mut c = sim_system(target, shape);
    assert!(!block_files::sealed_path(&c.server_dir(0), block).exists());
    let mut client = c.client(sim_client_config());
    let key = written[0].0;
    assert_eq!(client.read(key), Err(BlockStoreError::NotFound(key)));
    assert!(block_of(client.write(b"new").unwrap()) > block);
}
