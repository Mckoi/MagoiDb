//! The single shape on `LocalNetwork` threads, and the shape file that records what a
//! directory was made as.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use super::support::{get, quick, rk, synced};
use crate::block_server::BlockServerConfig;
use crate::engine::*;
use crate::lookup::LookupConfig;
use crate::model::named;
use crate::partition::PartitionServerConfig;
use crate::test_support::{TempDir, transact};

/// [`quick`] in the single shape, with the preset's heartbeat timeout.
fn quick_single() -> LocalConfig {
    let single = LocalConfig::single();
    let quick = quick();
    LocalConfig {
        block_servers: single.block_servers,
        partition_servers: single.partition_servers,
        lookup: LookupConfig {
            replication: single.lookup.replication,
            partition_replication: single.lookup.partition_replication,
            heartbeat_timeout: single.lookup.heartbeat_timeout,
            ..quick.lookup
        },
        ..quick
    }
}

fn refused(dir: &Path, config: LocalConfig, kind: io::ErrorKind) -> String {
    match Engine::local(dir, config) {
        Err(Error::Io(err)) => {
            assert_eq!(err.kind(), kind, "{err}");
            err.to_string()
        }
        Err(err) => panic!("unexpected {err}"),
        Ok(_) => panic!("started"),
    }
}

#[test]
fn the_preset_is_the_default_with_one_server_of_each_kind() {
    let single = LocalConfig::single();
    let default = LocalConfig::default();
    assert_eq!(single.shape(), Shape::single());
    assert_eq!(default.shape(), Shape::whole(3, 3));
    assert_eq!(
        single.lookup,
        LookupConfig {
            replication: 1,
            partition_replication: 1,
            heartbeat_timeout: Duration::from_secs(u64::from(u32::MAX)),
            ..LookupConfig::default()
        }
    );
    assert_eq!(single.block_server, BlockServerConfig::default());
    assert_eq!(single.partition_server, PartitionServerConfig::default());
    assert_eq!(single.start_timeout, default.start_timeout);
    assert_eq!(single.tick, default.tick);
    assert_eq!(single.sync_thread, default.sync_thread);
}

#[test]
fn a_config_of_a_shape_has_its_four_numbers() {
    let timeout = |config: &LocalConfig| config.lookup.heartbeat_timeout;
    let single = LocalConfig::of_shape(Shape::single());
    assert_eq!(single.shape(), Shape::single());
    assert_eq!(single.lookup, LocalConfig::single().lookup);
    let shape = Shape {
        block_servers: 5,
        partition_servers: 4,
        replication: 2,
        partition_replication: 3,
    };
    for shape in [shape, Shape::whole(3, 3)] {
        let config = LocalConfig::of_shape(shape);
        assert_eq!(config.shape(), shape);
        assert_eq!(timeout(&config), timeout(&LocalConfig::default()));
    }
}

#[test]
fn the_single_shape_commits_stops_and_starts_again() {
    let dir = TempDir::new("magoi_single");
    {
        let engine = Engine::local(dir.path(), quick_single()).unwrap();
        engine
            .create_partition("db", named::KIND, TreeCaps::DEFAULT)
            .unwrap();
        let db = engine.partition("db").unwrap();
        for i in 0..10u128 {
            transact(&db, |tx| tx.put(rk(i), format!("first {i}").as_bytes())).unwrap();
        }
    }
    assert_eq!(
        Some(Shape::single()),
        crate::engine::shape::read(dir.path()).unwrap()
    );
    let engine = Engine::local(dir.path(), quick_single()).unwrap();
    let db = engine.partition("db").unwrap();
    for i in 0..10u128 {
        assert_eq!(get(&db, i), format!("first {i}").as_bytes());
    }
    transact(&db, |tx| tx.put(rk(10), b"second")).unwrap();
    assert_eq!(get(&db, 10), b"second");
}

/// Threads commit with every service syncing; a restart finds every commit that was
/// acknowledged.
#[test]
fn the_single_shape_syncs_what_threads_commit() {
    let dir = TempDir::new("magoi_single_synced");
    {
        let engine = Engine::local(dir.path(), synced(quick_single())).unwrap();
        engine
            .create_partition("db", named::KIND, TreeCaps::DEFAULT)
            .unwrap();
        let db = engine.partition("db").unwrap();
        let threads: Vec<_> = (0..4u128)
            .map(|t| {
                let db = db.clone();
                std::thread::spawn(move || {
                    for i in 0..5u128 {
                        transact(&db, |tx| {
                            tx.put(rk(t * 100 + i), format!("{t}-{i}").as_bytes())
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
    }
    let engine = Engine::local(dir.path(), synced(quick_single())).unwrap();
    let db = engine.partition("db").unwrap();
    for t in 0..4u128 {
        for i in 0..5u128 {
            assert_eq!(get(&db, t * 100 + i), format!("{t}-{i}").as_bytes());
        }
    }
}

/// The block files of the one block server: those frozen and not yet sealed, and how
/// many are sealed. While the system runs the count can miss a block that is put in
/// place during the scan.
fn seal_state(dir: &Path) -> (Vec<String>, usize) {
    let mut frozen = Vec::new();
    let mut sealed = 0;
    for entry in std::fs::read_dir(dir.join("block-0")).unwrap() {
        let path = entry.unwrap().path();
        match path.extension().and_then(|e| e.to_str()) {
            Some("sealed") => sealed += 1,
            Some("open") => {
                let bytes = match std::fs::read(&path) {
                    Ok(bytes) => bytes,
                    // Sealed since the directory was listed, and so not frozen.
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => panic!("{}: {err}", path.display()),
                };
                let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
                if flags & 1 != 0 && !path.with_extension("sealed").exists() {
                    frozen.push(path.file_name().unwrap().to_string_lossy().into_owned());
                }
            }
            _ => {}
        }
    }
    (frozen, sealed)
}

/// The system stops while blocks are being sealed, with every service syncing. Each
/// start finds every committed record, and the seals under way at the stop end.
///
/// Small blocks, so that each round of commits fills several and the stop, just after
/// the last commit, finds a seal part way: frozen, not yet built or not yet recorded.
/// The stop is not timed by the test, so the rounds go on until one has found a seal
/// part way, for up to eight rounds.
#[test]
fn a_restart_after_a_stop_part_way_through_a_seal() {
    let dir = TempDir::new("magoi_single_seal");
    let config = || {
        let mut config = synced(quick_single());
        config.block_server.soft_limit = 64 << 10;
        config.block_server.max_allocation = 16 << 10;
        config.block_server.hard_limit = 80 << 10;
        config
    };
    let mut written: Vec<(u128, Vec<u8>)> = Vec::new();
    let mut part_way = 0;
    for round in 0..8u128 {
        let engine = Engine::local(dir.path(), config()).unwrap();
        if round == 0 {
            engine
                .create_partition("db", named::KIND, TreeCaps::DEFAULT)
                .unwrap();
        }
        let db = engine.partition("db").unwrap();
        // Everything committed before reads back after the restart.
        for (key, bytes) in &written {
            assert_eq!(&get(&db, *key), bytes, "record {key}, round {round}");
        }
        // The seals the stop left part way end.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !seal_state(dir.path()).0.is_empty() {
            assert!(Instant::now() < deadline, "{:?}", seal_state(dir.path()));
            std::thread::sleep(Duration::from_millis(20));
        }
        if part_way > 0 && round >= 2 {
            break;
        }
        for n in 0..4u128 {
            let key = round * 100 + n;
            let bytes: Vec<u8> = (0..(48 << 10))
                .map(|i| (i as u128 * 7 + key) as u8)
                .collect();
            transact(&db, |tx| tx.put(rk(key), &bytes)).unwrap();
            written.push((key, bytes));
        }
        drop(db);
        drop(engine);
        let (frozen, _) = seal_state(dir.path());
        if !frozen.is_empty() {
            part_way += 1;
        }
    }
    let (_, sealed) = seal_state(dir.path());
    eprintln!("{part_way} stops part way through a seal, {sealed} blocks sealed");
    assert!(sealed > 3, "only {sealed} blocks sealed");
    assert!(part_way > 0, "no stop found a seal part way");
}

#[test]
fn a_damaged_shape_file_and_a_system_without_one_are_refused() {
    let dir = TempDir::new("magoi_shape_damaged");
    drop(Engine::local(dir.path(), quick_single()).unwrap());
    let path = dir.path().join("magoi.shape");
    let whole = std::fs::read(&path).unwrap();
    let mut damaged = whole.clone();
    damaged[10] ^= 1;
    std::fs::write(&path, &damaged).unwrap();
    refused(dir.path(), quick_single(), io::ErrorKind::InvalidData);
    // A directory that holds a system and no shape file: one made before shape files,
    // or a reshape's target that did not finish.
    std::fs::remove_file(&path).unwrap();
    let why = refused(dir.path(), quick_single(), io::ErrorKind::InvalidData);
    assert!(why.contains("no shape file"), "{why}");
    assert!(!path.exists());
    std::fs::write(&path, &whole).unwrap();
    drop(Engine::local(dir.path(), quick_single()).unwrap());
}
