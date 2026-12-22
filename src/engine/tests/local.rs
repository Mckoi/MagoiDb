//! The client API on `LocalNetwork` threads, in directories on disk.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::support::{PLAIN, get, put_all, quick, rk};
use crate::engine::*;
use crate::model::named;
use crate::test_support::names::{pending, pending_under};
use crate::test_support::{TempDir, failing_syncs, transact};

#[test]
fn threads_transact_on_records_of_their_own() {
    let dir = TempDir::new("magoi_threads");
    let engine = Engine::local(dir.path(), quick()).unwrap();
    engine
        .create_partition("db", named::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let db = engine.partition("db").unwrap();
    let start = db.head().unwrap();
    let threads: Vec<_> = (0..4u128)
        .map(|t| {
            let db = db.clone();
            std::thread::spawn(move || {
                for i in 0..10u128 {
                    // A record of the thread's own, and a counter it reads and writes:
                    // no two threads touch one record, so every commit merges.
                    transact(&db, |tx| {
                        let count = tx.len(rk(1000 + t))?;
                        tx.insert(rk(1000 + t), count, &[i as u8])?;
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
    let tx = db.begin().unwrap();
    // Every commit is one entry; a change of epoch on a slow machine adds no-op ones.
    assert!(tx.base().index >= start.index + 40);
    for t in 0..4u128 {
        assert_eq!(tx.get(rk(1000 + t)).unwrap(), (0..10).collect::<Vec<u8>>());
        for i in 0..10u128 {
            assert_eq!(
                tx.get(rk(t * 100 + i)).unwrap(),
                format!("{t}-{i}").as_bytes()
            );
        }
    }
}

#[test]
fn a_restart_from_the_same_directory_recovers_the_partitions() {
    let dir = TempDir::new("magoi_restart");
    let head = {
        let engine = Engine::local(dir.path(), quick()).unwrap();
        engine
            .create_partition("db", PLAIN, TreeCaps::DEFAULT)
            .unwrap();
        let db = engine.partition("db").unwrap();
        put_all(&db, &[(1, b"before")])
        // Dropping the last handle stops the system.
    };
    let engine = Engine::local(dir.path(), quick()).unwrap();
    let db = engine.partition("db").unwrap();
    // Starting again appends a no-op entry for the new epoch.
    let now = db.head().unwrap();
    assert!(now.index > head.index);
    assert_eq!(now.root, head.root);
    assert_eq!(get(&db, 1), b"before");
    put_all(&db, &[(2, b"after")]);
    assert_eq!(get(&db, 2), b"after");
}

/// Every service of a system runs with the config's tick and sync thread.
#[test]
fn the_config_gives_every_runner_its_tick_and_sync_thread() {
    let default = LocalConfig::default().run_settings();
    assert!(!default.sync_thread);
    assert_eq!(default.tick_interval, Duration::from_millis(10));
    let on = LocalConfig {
        sync_thread: true,
        tick: Duration::from_millis(7),
        ..LocalConfig::default()
    }
    .run_settings();
    assert!(on.sync_thread);
    assert_eq!(on.tick_interval, Duration::from_millis(7));
}

/// A system with the sync thread runs, and what it acknowledged survives a restart.
/// That its servers sync on their threads is the runner's to test; this shows that
/// they work together with it on.
#[test]
fn a_system_with_the_sync_thread_commits_and_recovers() {
    let dir = TempDir::new("magoi_sync_thread");
    // Syncing on, so that every service's syncs name files and run on its sync thread.
    let synced = || {
        let mut config = quick();
        config.lookup.sync_journal = true;
        config.block_server.sync_writes = true;
        config.partition_server.sync_log = true;
        config.sync_thread = true;
        config
    };
    {
        let engine = Engine::local(dir.path(), synced()).unwrap();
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
    // Every acknowledged commit was synced: a restart finds them all.
    let engine = Engine::local(dir.path(), synced()).unwrap();
    let db = engine.partition("db").unwrap();
    for t in 0..4u128 {
        for i in 0..5u128 {
            assert_eq!(get(&db, t * 100 + i), format!("{t}-{i}").as_bytes());
        }
    }
}

#[test]
fn a_directory_in_use_and_too_few_servers_are_refused() {
    let dir = TempDir::new("magoi_refused");
    let refused = |config: LocalConfig, kind: io::ErrorKind| match Engine::local(dir.path(), config)
    {
        Err(Error::Io(err)) => assert_eq!(err.kind(), kind, "{err}"),
        Err(err) => panic!("unexpected {err}"),
        Ok(_) => panic!("started"),
    };
    refused(
        LocalConfig {
            block_servers: 2,
            ..quick()
        },
        io::ErrorKind::InvalidInput,
    );
    refused(
        LocalConfig {
            partition_servers: 2,
            ..quick()
        },
        io::ErrorKind::InvalidInput,
    );
    let engine = Engine::local(dir.path(), quick()).unwrap();
    refused(quick(), io::ErrorKind::ResourceBusy);
    // Once the first system has stopped, the directory is free again.
    drop(engine);
    Engine::local(dir.path(), quick()).unwrap();

    // The directory was made with three servers of each kind and three copies of
    // each: a config of any other shape is refused, more servers included, and starts
    // nothing.
    assert_eq!(
        crate::engine::shape::read(dir.path()).unwrap(),
        Some(Shape::whole(3, 3))
    );
    let mut more_blocks = quick();
    more_blocks.block_servers = 4;
    let mut more_partitions = quick();
    more_partitions.partition_servers = 4;
    let mut fewer_copies = quick();
    fewer_copies.lookup.replication = 2;
    let mut fewer_members = quick();
    fewer_members.lookup.partition_replication = 1;
    let mut single = quick();
    single.block_servers = 1;
    single.partition_servers = 1;
    single.lookup.replication = 1;
    single.lookup.partition_replication = 1;
    for config in [
        more_blocks,
        more_partitions,
        fewer_copies,
        fewer_members,
        single,
    ] {
        refused(config, io::ErrorKind::InvalidInput);
    }
    assert!(!dir.path().join("block-3").exists());
    assert!(!dir.path().join("partition-3").exists());
    Engine::local(dir.path(), quick()).unwrap();
}

#[test]
fn a_start_that_fails_stops_what_it_started_and_frees_the_directory() {
    // Servers that do not register in time.
    let late = TempDir::new("magoi_late_start");
    let config = LocalConfig {
        start_timeout: Duration::ZERO,
        ..quick()
    };
    match Engine::local(late.path(), config) {
        Err(Error::Io(err)) => assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}"),
        other => panic!("unexpected {other:?}"),
    }
    // A block server that cannot open its directory, after others have started.
    let blocked = TempDir::new("magoi_blocked_start");
    let in_the_way = blocked.path().join("block-2");
    std::fs::write(&in_the_way, b"not a directory").unwrap();
    assert!(matches!(
        Engine::local(blocked.path(), quick()),
        Err(Error::Io(_))
    ));
    std::fs::remove_file(&in_the_way).unwrap();
    // Each failure stopped its services and released the lock.
    for dir in [&late, &blocked] {
        let engine = Engine::local(dir.path(), quick()).unwrap();
        engine
            .create_partition("db", PLAIN, TreeCaps::DEFAULT)
            .unwrap();
        let db = engine.partition("db").unwrap();
        put_all(&db, &[(1, b"works")]);
        assert_eq!(get(&db, 1), b"works");
    }
}

/// Every name a system makes is durable once it has started: the directories made for
/// it, its services', and every file in them; and so are those it makes as it runs. A
/// start that cannot make one durable fails.
#[test]
fn every_name_of_a_system_is_durable_once_it_starts() {
    let base = TempDir::new("magoi_names");
    let above = base.path().join("above");
    let dir = above.join("system");
    let refused = |failing: &Path| {
        failing_syncs::fail(failing);
        let started = Engine::local(&dir, quick());
        failing_syncs::heal(failing);
        assert!(
            matches!(started, Err(Error::Io(_))),
            "{}",
            failing.display()
        );
    };
    {
        let engine = Engine::local(&dir, quick()).unwrap();
        for made in [base.path(), &above, &dir] {
            assert_eq!(pending(made), Vec::<PathBuf>::new());
        }
        assert_eq!(pending_under(&dir), Vec::<PathBuf>::new());
        engine
            .create_partition("db", PLAIN, TreeCaps::DEFAULT)
            .unwrap();
        put_all(&engine.partition("db").unwrap(), &[(1, b"one")]);
    }
    assert_eq!(pending_under(&dir), Vec::<PathBuf>::new());

    // A start again syncs each directory, though it makes nothing.
    for name in ["", "lookup", "block-0", "block-2", "partition-0"] {
        refused(&if name.is_empty() {
            dir.clone()
        } else {
            dir.join(name)
        });
    }
    // But not the parent of a system's directory that was there already.
    failing_syncs::fail(&above);
    let engine = Engine::local(&dir, quick());
    failing_syncs::heal(&above);
    assert_eq!(get(&engine.unwrap().partition("db").unwrap(), 1), b"one");
}

/// The parent of a directory a start makes is synced, or the start fails.
#[test]
fn a_new_systems_own_name_is_durable_or_it_does_not_start() {
    let base = TempDir::new("magoi_own_name");
    let dir = base.path().join("system");
    failing_syncs::fail(base.path());
    let started = Engine::local(&dir, quick());
    failing_syncs::heal(base.path());
    assert!(matches!(started, Err(Error::Io(_))));
}
