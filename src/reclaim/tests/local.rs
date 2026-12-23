//! The sweeper of a whole system in this process, on threads.

use std::io::ErrorKind;
use std::time::Duration;

use crate::engine::{Engine, Error, LocalConfig, TreeCaps};
use crate::model::{self, named};
use crate::reclaim::ReclaimConfig;
use crate::test_support::{TempDir, rk};

fn config(reclaim: ReclaimConfig) -> LocalConfig {
    let mut config = LocalConfig {
        registry: model::registry(),
        reclaim,
        ..LocalConfig::single()
    };
    config.lookup.sync_journal = false;
    config.block_server.sync_writes = false;
    config.partition_server.sync_log = false;
    config
}

/// The report is there on request, before the first look is due and after a restart, and the
/// system stops at once though the sweeper waits for a minute.
#[test]
fn a_system_reports_its_space() {
    let dir = TempDir::new("sweep_local");
    let bytes = [7; 10_000];
    let mut live = 0u64;
    for round in 1..=2u64 {
        let engine = Engine::local(dir.path(), config(ReclaimConfig::default())).unwrap();
        engine
            .create_partition("db", named::KIND, TreeCaps::DEFAULT)
            .unwrap();
        let db = engine.partition("db").unwrap();
        assert_eq!(engine.space().unwrap().groups, []);
        let mut tx = named::begin(&db).unwrap();
        tx.put(rk(1), &bytes).unwrap();
        tx.commit().unwrap();
        let space = engine.space_now().unwrap();
        assert_eq!(engine.space().unwrap(), space);
        let [group] = &space.groups[..] else {
            panic!("{space:?}");
        };
        assert!(group.live > 10_000 && group.live < 12_000, "{space:?}");
        // The first version of the record is held by the older version from round 2 on.
        assert_eq!(group.old > 10_000, round == 2, "{space:?}");
        assert_eq!((group.unfinished, group.dead), (0, 0), "{space:?}");
        assert_eq!(space.partitions[0].marked, space.partitions[0].head);
        let text = space.to_string();
        assert!(text.contains("partition db (group 1)"), "{text}");
        assert!(live == 0 || live.abs_diff(group.live) < 200);
        live = group.live;
        let started = std::time::Instant::now();
        drop(db);
        drop(engine);
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}

#[test]
fn a_system_without_a_sweeper_keeps_no_files() {
    let dir = TempDir::new("sweep_off");
    let off = ReclaimConfig {
        enabled: false,
        ..ReclaimConfig::default()
    };
    let engine = Engine::local(dir.path(), config(off)).unwrap();
    let Err(Error::Io(err)) = engine.space() else {
        panic!("a report");
    };
    assert_eq!(err.kind(), ErrorKind::Unsupported);
    assert!(!dir.path().join("reclaim").exists());
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let dir = TempDir::new("sweep_refused");
    let default = ReclaimConfig::default;
    let refused = [
        ReclaimConfig {
            markers: 0,
            ..default()
        },
        ReclaimConfig {
            markers: 1 << 20,
            ..default()
        },
        ReclaimConfig {
            sweep_every: Duration::ZERO,
            ..default()
        },
        ReclaimConfig {
            look_every: Duration::ZERO,
            ..default()
        },
    ];
    for reclaim in refused {
        let Err(Error::Io(err)) = Engine::local(dir.path(), config(reclaim.clone())) else {
            panic!("{reclaim:?} was taken");
        };
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }
}
