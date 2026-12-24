//! How long partitions keep their versions: who sets it, what a start changes, and which cuts
//! are taken.

use super::line::{MEMBERS, lined, moves, partition, reopened, tick};
use super::support::{call, call_from};
use crate::lookup::*;
use crate::test_support::TempDir;
use crate::wire::{KeptSnapshot, MOST_SNAPSHOTS, Snapshots};

const HOUR: Duration = Duration::from_secs(3600);

fn window(hours: u32, at_least: u64) -> Retention {
    Retention {
        versions: Keep::For(HOUR * hours),
        at_least,
        snapshots: None,
    }
}

fn set(s: &mut LookupService, name: Option<&str>, retention: Retention) -> Message {
    let name = name.map(str::to_string);
    let message = Message::SetRetention {
        name,
        retention,
        only_check: false,
    };
    call(s, message, 1).unwrap()
}

fn get(s: &mut LookupService, name: Option<&str>) -> Message {
    let name = name.map(str::to_string);
    call(s, Message::GetRetention { name }, 1).unwrap()
}

fn is(retention: Retention) -> Message {
    Message::RetentionIs { retention }
}

/// A partition gets the retention that holds for later ones as it is made. The config says
/// which that is until one is set. After that the config says nothing, at a later start
/// either. What was set for one partition is its own.
#[test]
fn what_was_set_wins_over_the_config() {
    let dir = TempDir::new("retention_set");
    let with = |retention: Retention| {
        let config = LookupConfig {
            retention,
            ..reopened(dir.path()).config.clone()
        };
        LookupService::open(dir.path(), config).unwrap()
    };
    let (a, b, c, d) = (window(24, 1), window(48, 2), window(72, 3), window(96, 4));
    drop(lined(dir.path()));
    let mut s = lined(dir.path());
    s.config.retention = a;
    partition(&mut s, "one", 1);
    drop(s);
    let mut s = with(b);
    assert_eq!(get(&mut s, Some("one")), is(a));
    assert_eq!(get(&mut s, None), is(b));
    assert_eq!(set(&mut s, None, c), is(c));
    assert_eq!(get(&mut s, Some("one")), is(a));
    assert_eq!(set(&mut s, Some("one"), d), is(d));
    drop(s);
    let mut s = lined(dir.path());
    s.config.retention = b;
    partition(&mut s, "two", 2);
    for (name, retention) in [(Some("one"), d), (Some("two"), c), (None, c)] {
        assert_eq!(get(&mut s, name), is(retention));
    }
    let listed = call(&mut s, Message::ListPartitions { after: 0 }, 2);
    let Some(Message::PartitionList { partitions, .. }) = listed else {
        panic!("{listed:?}");
    };
    let listed: Vec<_> = partitions.iter().map(|p| p.retention).collect();
    assert_eq!(listed, [d, c]);
}

/// A window shorter than a transaction may take is refused, and so is a partition there is
/// none of. A request that only checks sets nothing.
#[test]
fn a_window_that_is_too_short_is_refused() {
    let dir = TempDir::new("retention_short");
    let mut s = lined(dir.path());
    partition(&mut s, "one", 1);
    let least = s.config.shortest_window;
    let short = Retention {
        versions: Keep::For(least - Duration::from_millis(1)),
        at_least: 100,
        snapshots: None,
    };
    let least = u64::try_from(least.as_millis()).unwrap();
    for name in [None, Some("one")] {
        let refused = Message::RetentionTooShort { least };
        assert_eq!(set(&mut s, name, short), refused);
        let message = Message::SetRetention {
            name: name.map(str::to_string),
            retention: short,
            only_check: true,
        };
        assert_eq!(call(&mut s, message, 1), Some(refused));
        let message = Message::SetRetention {
            name: name.map(str::to_string),
            retention: window(24, 7),
            only_check: true,
        };
        assert_eq!(call(&mut s, message, 1), Some(is(window(24, 7))));
        assert_eq!(get(&mut s, name), is(Retention::default()));
    }
    assert_eq!(
        set(&mut s, Some("two"), Retention::default()),
        Message::NotFound
    );
    assert_eq!(get(&mut s, Some("two")), Message::NotFound);
    let config = LookupConfig {
        retention: short,
        ..LookupConfig::default()
    };
    assert!(config.validate().is_err());
}

/// A cut is taken only if it was worked out from the retention that the partition has now. It
/// is then sent to the primary until the log holds it. A lower one does not take its place.
#[test]
fn a_cut_from_an_old_retention_is_refused() {
    let dir = TempDir::new("retention_cut");
    let mut s = lined(dir.path());
    let (one, _) = partition(&mut s, "one", 1);
    let cut = |s: &mut LookupService, partition_id: u64, cut: u64, retention: Retention| {
        let message = Message::MoveCut {
            partition_id,
            cut,
            retention,
            added: Vec::new(),
            drop_before: 0,
        };
        match call(s, message, 3000) {
            Some(Message::CutTaken { taken }) => taken,
            other => panic!("{other:?}"),
        }
    };
    let sent = |s: &mut LookupService, seconds: u64| {
        let out = tick(s, seconds);
        let cuts = out.iter().filter_map(|m| match m.message {
            Message::MoveLine { cut, .. } => Some(cut),
            _ => None,
        });
        cuts.collect::<Vec<u64>>()
    };
    set(&mut s, Some("one"), window(24, 1));
    set(&mut s, Some("one"), Retention::default());
    assert!(!cut(&mut s, one, 8, window(24, 1)));
    assert!(!cut(&mut s, one + 1, 8, Retention::default()));
    assert_eq!(sent(&mut s, 4), []);
    set(&mut s, Some("one"), window(24, 1));
    assert!(!cut(&mut s, one, 8, window(24, 2)));
    assert!(cut(&mut s, one, 8, window(24, 1)));
    assert!(cut(&mut s, one, 5, window(24, 1)));
    assert_eq!(sent(&mut s, 5), [8]);
    let moved = |cut| Message::LineMoved {
        partition_id: one,
        line: 0,
        cut,
    };
    assert_eq!(call_from(&mut s, MEMBERS[0], moved(7), 5500), None);
    assert_eq!(sent(&mut s, 6), [8]);
    assert_eq!(call_from(&mut s, MEMBERS[0], moved(8), 6500), None);
    assert_eq!(sent(&mut s, 7), []);
    assert_eq!(moves(&tick(&mut s, 8)), []);

    // The retention is journaled, so the same is taken after a start. So is the cut, which is
    // sent until a primary says again that its log holds it.
    drop(s);
    let mut s = lined(dir.path());
    assert!(!cut(&mut s, one, 9, window(24, 2)));
    assert!(cut(&mut s, one, 9, window(24, 1)));
}

fn snapshot(index: u64) -> KeptSnapshot {
    KeptSnapshot {
        index,
        time: Time(index * 10),
        root: Some(u128::from(index) + 100),
    }
}

/// The indexes of the snapshots of `name`, and the cut they go with.
fn listed(s: &mut LookupService, name: &str) -> (u64, Vec<u64>) {
    let name = name.to_string();
    match call(s, Message::GetSnapshots { name }, 1) {
        Some(Message::SnapshotsAre { cut, snapshots }) => {
            assert!(snapshots.iter().all(|&s| s == snapshot(s.index)));
            (cut, snapshots.iter().map(|s| s.index).collect())
        }
        other => panic!("{other:?}"),
    }
}

/// A snapshot is taken only from the versions between the last cut and the new one, which are
/// all still there. So one that was dropped never comes back, whatever a sweeper that is behind
/// asks for. The list is there after a start, and the cut is sent again.
#[test]
fn a_dropped_version_never_becomes_a_snapshot() {
    let dir = TempDir::new("retention_snapshots");
    let mut s = lined(dir.path());
    let (one, _) = partition(&mut s, "one", 1);
    let kept = Retention {
        snapshots: Some(Snapshots {
            every: HOUR,
            keep: Keep::Forever,
            at_least: 0,
        }),
        ..window(24, 1)
    };
    set(&mut s, Some("one"), kept);
    let moves = |s: &mut LookupService, cut: u64, added: &[u64], drop_before: u64| {
        let message = Message::MoveCut {
            partition_id: one,
            cut,
            retention: kept,
            added: added.iter().map(|&index| snapshot(index)).collect(),
            drop_before,
        };
        let taken = Message::CutTaken { taken: true };
        assert_eq!(call(s, message, 3000), Some(taken));
    };
    assert_eq!(listed(&mut s, "one"), (0, vec![]));
    moves(&mut s, 10, &[3, 7], 0);
    assert_eq!(listed(&mut s, "one"), (10, vec![3, 7]));
    // The same again, and what a sweeper that is behind asks for.
    moves(&mut s, 10, &[3, 7], 0);
    moves(&mut s, 9, &[4, 8], 0);
    moves(&mut s, 20, &[4, 8, 10, 15, 20], 0);
    assert_eq!(listed(&mut s, "one"), (20, vec![3, 7, 10, 15]));
    moves(&mut s, 20, &[], 8);
    moves(&mut s, 20, &[3, 7], 0);
    assert_eq!(listed(&mut s, "one"), (20, vec![10, 15]));
    drop(s);
    let mut s = lined(dir.path());
    assert_eq!(listed(&mut s, "one"), (20, vec![10, 15]));
    let Some(Message::PartitionList { partitions, .. }) =
        call(&mut s, Message::ListPartitions { after: 0 }, 2)
    else {
        panic!("no partitions");
    };
    let span = partitions[0].snapshots;
    assert_eq!((span.count, span.oldest, span.since), (2, 10, Time(100)));
    // All of them go with a cut that adds one.
    moves(&mut s, 30, &[25], 25);
    assert_eq!(listed(&mut s, "one"), (30, vec![25]));
    moves(&mut s, 30, &[], 30);
    assert_eq!(listed(&mut s, "one"), (30, vec![]));
    let name = "two".to_string();
    let none = call(&mut s, Message::GetSnapshots { name }, 1);
    assert_eq!(none, Some(Message::NotFound));
}

/// Two sweepers that do not know of each other's snapshots may add too many together. The
/// oldest go, also when the journal is read again.
#[test]
fn a_partition_never_has_too_many_snapshots() {
    let dir = TempDir::new("retention_most");
    let mut s = lined(dir.path());
    let (one, _) = partition(&mut s, "one", 1);
    set(&mut s, Some("one"), window(24, 1));
    for (cut, added) in [(9_001, 1..=9_000), (12_001, 9_001..=12_000)] {
        let message = Message::MoveCut {
            partition_id: one,
            cut,
            retention: window(24, 1),
            added: added.map(snapshot).collect(),
            drop_before: 0,
        };
        let taken = Message::CutTaken { taken: true };
        assert_eq!(call(&mut s, message, 3000), Some(taken));
    }
    let newest: Vec<u64> = (2_001..=12_000).collect();
    assert_eq!(newest.len() as u64, MOST_SNAPSHOTS);
    assert_eq!(listed(&mut s, "one"), (12_001, newest.clone()));
    drop(s);
    let mut s = lined(dir.path());
    assert_eq!(listed(&mut s, "one"), (12_001, newest));
}

/// Snapshots closer together than an hour are refused.
#[test]
fn snapshots_that_are_too_close_are_refused() {
    let dir = TempDir::new("retention_close");
    let mut s = lined(dir.path());
    let every = |every| Retention {
        snapshots: Some(Snapshots {
            every,
            keep: Keep::Forever,
            at_least: 0,
        }),
        ..window(24, 1)
    };
    let close = every(HOUR - Duration::from_millis(1));
    let least = 3_600_000;
    let refused = Message::SnapshotsTooClose { least };
    assert_eq!(set(&mut s, None, close), refused);
    assert_eq!(get(&mut s, None), is(Retention::default()));
    assert_eq!(set(&mut s, None, every(HOUR)), is(every(HOUR)));
    let config = LookupConfig {
        retention: close,
        ..LookupConfig::default()
    };
    assert!(config.validate().is_err());
}
