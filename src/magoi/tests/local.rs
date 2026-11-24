//! The client API on `LocalNetwork` threads, in directories on disk.

use std::io;
use std::time::Duration;

use super::support::{PLAIN, get, put_all, rk};
use crate::block_server::BlockServerConfig;
use crate::lookup::LookupConfig;
use crate::magoi::*;
use crate::model::{self, named};
use crate::partition::PartitionServerConfig;
use crate::test_support::TempDir;
use crate::test_support::transact;

/// Quick heartbeats and retries, and no syncing.
fn quick() -> LocalConfig {
    let quick = Duration::from_millis(50);
    LocalConfig {
        lookup: LookupConfig {
            heartbeat_timeout: Duration::from_secs(2),
            retry_interval: quick,
            sync_journal: false,
            ..LookupConfig::default()
        },
        block_server: BlockServerConfig {
            sync_writes: false,
            heartbeat_interval: quick,
            retry_interval: quick,
            ..BlockServerConfig::default()
        },
        partition_server: PartitionServerConfig {
            heartbeat_interval: quick,
            retry_interval: quick,
            sync_log: false,
            worker_request_timeout: Duration::from_millis(500),
            ..PartitionServerConfig::default()
        },
        settings: Settings {
            block_client: ClientConfig {
                request_timeout: Duration::from_millis(500),
                ..ClientConfig::default()
            },
            partition_client: PartitionClientConfig {
                request_timeout: Duration::from_millis(500),
                commit_timeout: Duration::from_secs(20),
            },
            ..Settings::default()
        },
        registry: model::registry(),
        ..LocalConfig::default()
    }
}

#[test]
fn threads_transact_on_records_of_their_own() {
    let dir = TempDir::new("magoi_threads");
    let magoi = Magoi::local(dir.path(), quick()).unwrap();
    magoi
        .create_partition("db", named::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let db = magoi.partition("db").unwrap();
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
        let magoi = Magoi::local(dir.path(), quick()).unwrap();
        magoi
            .create_partition("db", PLAIN, TreeCaps::DEFAULT)
            .unwrap();
        let db = magoi.partition("db").unwrap();
        put_all(&db, &[(1, b"before")])
        // Dropping the last handle stops the system.
    };
    let magoi = Magoi::local(dir.path(), quick()).unwrap();
    let db = magoi.partition("db").unwrap();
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
        let magoi = Magoi::local(dir.path(), synced()).unwrap();
        magoi
            .create_partition("db", named::KIND, TreeCaps::DEFAULT)
            .unwrap();
        let db = magoi.partition("db").unwrap();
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
    let magoi = Magoi::local(dir.path(), synced()).unwrap();
    let db = magoi.partition("db").unwrap();
    for t in 0..4u128 {
        for i in 0..5u128 {
            assert_eq!(get(&db, t * 100 + i), format!("{t}-{i}").as_bytes());
        }
    }
}

#[test]
fn a_directory_in_use_and_too_few_servers_are_refused() {
    let dir = TempDir::new("magoi_refused");
    let refused = |config: LocalConfig, kind: io::ErrorKind| match Magoi::local(dir.path(), config)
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
    let magoi = Magoi::local(dir.path(), quick()).unwrap();
    refused(quick(), io::ErrorKind::ResourceBusy);
    // Once the first system has stopped, the directory is free again.
    drop(magoi);
    Magoi::local(dir.path(), quick()).unwrap();
}

#[test]
fn a_start_that_fails_stops_what_it_started_and_frees_the_directory() {
    // Servers that do not register in time.
    let late = TempDir::new("magoi_late_start");
    let config = LocalConfig {
        start_timeout: Duration::ZERO,
        ..quick()
    };
    match Magoi::local(late.path(), config) {
        Err(Error::Io(err)) => assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}"),
        other => panic!("unexpected {other:?}"),
    }
    // A block server that cannot open its directory, after others have started.
    let blocked = TempDir::new("magoi_blocked_start");
    let in_the_way = blocked.path().join("block-2");
    std::fs::write(&in_the_way, b"not a directory").unwrap();
    assert!(matches!(
        Magoi::local(blocked.path(), quick()),
        Err(Error::Io(_))
    ));
    std::fs::remove_file(&in_the_way).unwrap();
    // Each failure stopped its services and released the lock.
    for dir in [&late, &blocked] {
        let magoi = Magoi::local(dir.path(), quick()).unwrap();
        magoi
            .create_partition("db", PLAIN, TreeCaps::DEFAULT)
            .unwrap();
        let db = magoi.partition("db").unwrap();
        put_all(&db, &[(1, b"works")]);
        assert_eq!(get(&db, 1), b"works");
    }
}
