//! The sweeper of a whole system in this process, on threads.

use std::io::ErrorKind;
use std::time::Duration;

use super::support::{links_of, lose_link};
use crate::engine::{
    Engine, Error, Keep, LocalConfig, LocalConnector, Partition, PartitionError, Retention,
    RetentionChange, Shape, Snapshots, TreeCaps, reshape,
};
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

/// A system on threads gives back the space of uploads that were never stored. Everything
/// committed is still there, also after a restart.
#[test]
fn a_system_gives_back_what_was_never_stored() {
    let dir = TempDir::new("sweep_clears");
    let quick = Duration::from_millis(200);
    let mut config = config(ReclaimConfig {
        clear: true,
        unfinished_for: quick,
        sweep_every: quick,
        look_every: quick,
        ..ReclaimConfig::default()
    });
    config.lookup.max_open_age = quick;
    let engine = Engine::local(dir.path(), config.clone()).unwrap();
    engine
        .create_partition("db", named::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let db = engine.partition("db").unwrap();
    let mut kept = Vec::new();
    for n in 0..5u8 {
        let mut upload = db.upload();
        upload.append(&[n; 50_000]).unwrap();
        upload.finish().unwrap();
        let mut tx = named::begin(&db).unwrap();
        tx.put(rk(1), &[n; 5_000]).unwrap();
        kept.push(tx.commit().unwrap().index);
    }
    let until = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let group = engine.space().unwrap().groups.pop();
        if group
            .as_ref()
            .is_some_and(|g| g.given_back >= 250_000 && g.dead == 0)
        {
            break;
        }
        assert!(std::time::Instant::now() < until, "{group:?}");
        std::thread::sleep(quick);
    }
    drop((db, engine));
    let engine = Engine::local(dir.path(), config).unwrap();
    let db = engine.partition("db").unwrap();
    for (n, index) in kept.into_iter().enumerate() {
        let view = db.view_at(index).unwrap();
        assert_eq!(view.get(rk(1)).unwrap(), [n as u8; 5_000]);
    }
}

/// The restart through the engine: refused while the group is not stopped, and otherwise the
/// report is as it was before the fault.
#[test]
fn a_system_starts_a_stopped_group_again() {
    let dir = TempDir::new("sweep_restart");
    let open = || Engine::local(dir.path(), config(ReclaimConfig::default())).unwrap();
    let engine = open();
    engine
        .create_partition("db", named::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let db = engine.partition("db").unwrap();
    let commit = |db: &crate::engine::Partition<_>, key: u128| {
        let mut tx = named::begin(db).unwrap();
        tx.put(rk(key), &[7; 9_000]).unwrap();
        tx.commit().unwrap();
    };
    commit(&db, 1);
    engine.space_now().unwrap();
    let refused = engine.restart_group(1).unwrap_err().to_string();
    assert!(refused.contains("group 1 is not stopped"), "{refused}");
    let id = db.info().id;
    drop((db, engine));

    // The largest leaf holds the record's bytes, which the next commit leaves alone.
    let reclaim = dir.path().join("reclaim");
    let links = links_of(&reclaim, id);
    let (leaf, _) = *links.iter().max_by_key(|link| link.1).unwrap();
    lose_link(&reclaim, id, leaf);
    let engine = open();
    let db = engine.partition("db").unwrap();
    commit(&db, 2);
    let space = engine.space_now().unwrap();
    assert!(space.groups[0].stopped.is_some(), "{space:?}");
    assert!(space.to_string().contains("STOPPED by a fault"), "{space}");
    let space = engine.restart_group(1).unwrap();
    assert_eq!(space.groups[0].stopped, None, "{space:?}");
    assert!(space.groups[0].live > 18_000, "{space:?}");
    assert_eq!(engine.space_now().unwrap().groups[0].stopped, None);
}

/// Each partition's retention is kept with the data. A start with another config changes none
/// of them, nor that of later partitions once it has been set.
#[test]
fn what_was_set_holds_at_the_next_start() {
    let dir = TempDir::new("sweep_retention");
    let days = |n: u64| Keep::For(Duration::from_secs(n * 24 * 3600));
    let keeps = |versions, at_least| Retention {
        versions,
        at_least,
        snapshots: None,
    };
    let open = |retention: Retention| {
        let reclaim = ReclaimConfig {
            retention,
            ..ReclaimConfig::default()
        };
        Engine::local(dir.path(), config(reclaim)).unwrap()
    };
    let make = |engine: &Engine<_>, name: &str| {
        engine
            .create_partition(name, named::KIND, TreeCaps::DEFAULT)
            .unwrap();
    };
    let (first, second) = (keeps(days(30), 1), keeps(days(60), 2));
    let engine = open(first);
    make(&engine, "one");
    drop(engine);
    let engine = open(second);
    make(&engine, "two");
    let of = |engine: &Engine<_>, name: &str| engine.partition(name).unwrap().retention().unwrap();
    assert_eq!((of(&engine, "one"), of(&engine, "two")), (first, second));

    // For all of them at once, only what is given changes.
    let change = RetentionChange {
        versions: None,
        at_least: Some(9),
        snapshots: None,
    };
    let report = engine.change_retention(None, change).unwrap();
    let said: Vec<_> = report.partitions.iter().map(|p| p.retention).collect();
    assert_eq!(said, [keeps(days(30), 9), keeps(days(60), 9)]);
    assert_eq!(report.later, Some(keeps(days(60), 9)));
    drop(engine);
    let engine = open(Retention::default());
    make(&engine, "three");
    let now = ["one", "two", "three"].map(|name| of(&engine, name));
    let later = keeps(days(60), 9);
    assert_eq!(now, [keeps(days(30), 9), later, later]);

    let short = RetentionChange {
        versions: Some(Keep::For(Duration::from_secs(3600))),
        at_least: None,
        snapshots: None,
    };
    let day = Duration::from_secs(24 * 3600);
    for name in [None, Some("one")] {
        for result in [
            engine.try_retention(name, short),
            engine.change_retention(name, short),
        ] {
            let is_refused = matches!(
                result,
                Err(Error::Partition(PartitionError::WindowTooShort(least))) if least == day
            );
            assert!(is_refused, "{result:?}");
        }
    }
    assert!(engine.try_retention(Some("none"), change).is_err());
    assert_eq!(["one", "two", "three"].map(|name| of(&engine, name)), now);
}

/// A system that has dropped versions is reshaped. The new one has the same retention, the same
/// versions and the same snapshots, those that are gone stay gone, and it goes on dropping.
#[test]
fn a_reshape_keeps_the_retention_and_the_cut() {
    let quick = Duration::from_millis(200);
    // With an hour for `every`, the sweeper changes nothing while the test looks.
    let still = Duration::from_secs(3600);
    let open = |dir: &TempDir, servers: usize, every: Duration| {
        let mut config = config(ReclaimConfig {
            unfinished_for: quick,
            sweep_every: every,
            look_every: every,
            expire_every: every,
            ..ReclaimConfig::default()
        });
        config.lookup.max_open_age = quick;
        config.lookup.closest_snapshots = quick;
        config.partition_server.max_base_age = quick;
        let shape = Shape::whole(servers, servers);
        config.block_servers = shape.block_servers;
        config.partition_servers = shape.partition_servers;
        config.lookup.replication = shape.replication;
        config.lookup.partition_replication = shape.partition_replication;
        config.lookup.heartbeat_timeout = LocalConfig::default().lookup.heartbeat_timeout;
        Engine::local(dir.path(), config).unwrap()
    };
    let commit = |db: &Partition<LocalConnector>, n: u64| {
        let mut tx = named::begin(db).unwrap();
        tx.put(rk(1), &n.to_le_bytes()).unwrap();
        tx.commit().unwrap().index
    };
    let drops = |db: &Partition<LocalConnector>, from: u64| {
        for n in 0..600 {
            let index = commit(db, n);
            if db.kept().unwrap().from > from {
                return index;
            }
            std::thread::sleep(quick / 4);
        }
        panic!("nothing was dropped");
    };
    let source = TempDir::new("sweep_reshape_from");
    let engine = open(&source, 1, quick);
    engine
        .create_partition("db", named::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let db = engine.partition("db").unwrap();
    let retention = Retention {
        versions: Keep::For(Duration::from_millis(500)),
        at_least: 3,
        snapshots: Some(Snapshots {
            every: quick,
            keep: Keep::Forever,
            at_least: 0,
        }),
    };
    db.set_retention(retention).unwrap();
    drops(&db, 5);
    let from = db.kept().unwrap().from;
    drops(&db, from);
    drop((db, engine));
    let engine = open(&source, 1, still);
    let before = engine.partition("db").unwrap().kept().unwrap();
    assert!(before.snapshots.len() > 1, "{before:?}");
    drop(engine);

    let target = TempDir::new("sweep_reshape_to");
    std::fs::remove_dir_all(target.path()).unwrap();
    reshape(source.path(), target.path(), Shape::whole(3, 3)).unwrap();
    let engine = open(&target, 3, still);
    let db = engine.partition("db").unwrap();
    assert_eq!(db.retention().unwrap(), retention);
    let after = db.kept().unwrap();
    let from = after.from;
    assert!(from > 5);
    assert_eq!(after, before);
    for snapshot in &after.snapshots {
        db.view_at(snapshot.index).unwrap().get(rk(1)).unwrap();
    }
    for index in from..=db.head().unwrap().index {
        db.view_at(index).unwrap().get(rk(1)).unwrap();
    }
    // An entry before the cut can be read only if its root is that of a snapshot.
    let mut gone = 0;
    for index in 1..from {
        match db.view_at(index) {
            Ok(view) => {
                let root = view.head().root.map(|root| root.as_u128());
                assert!(after.snapshots.iter().any(|s| s.root == root), "{index}");
            }
            Err(Error::Partition(PartitionError::Reclaimed)) => gone += 1,
            Err(err) => panic!("version {index}: {err}"),
        }
    }
    assert!(gone > 0);
    drop((db, engine));
    let engine = open(&target, 3, quick);
    drops(&engine.partition("db").unwrap(), from);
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
    assert!(engine.restart_group(1).is_err());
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
        ReclaimConfig {
            rewrite_at: 0,
            ..default()
        },
        ReclaimConfig {
            rewrite_at: 101,
            ..default()
        },
        ReclaimConfig {
            rewrite_rate: 0,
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
