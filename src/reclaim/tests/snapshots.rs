//! Snapshots on a simulated cluster: the versions that are kept from before the cut, that they
//! stay whole while all around them goes, and that they go in their turn.

use std::path::PathBuf;
use std::time::Duration;

use super::retention::{DAY, change, cut_of, daily, is_reclaimed, is_refusal, settle, window};
use super::support::{Sweeper, cluster, settings};
use super::work::{
    Db, Unfinished, Versions, clearing, for_seeds, insist, only_what_is_used_is_left, setup, work,
};
use crate::block_store::BlockKey;
use crate::engine::{Error, Head, Keep, Kept, KeptSnapshot, Retention, RetentionChange, Snapshots};
use crate::test_support::{PLAIN, Rng, SimCluster, client_partition, rk};
use crate::transport::sim::SimConfig;
use crate::wire::{LogEntry, Sweep, Time};

const FOREVER: u64 = u64::MAX;

/// `retention` with a snapshot every `every` seconds, for `keep` seconds.
fn with(retention: Retention, every: u64, keep: u64, at_least: u64) -> Retention {
    Retention {
        snapshots: Some(Snapshots {
            every: Duration::from_secs(every),
            keep: match keep {
                FOREVER => Keep::Forever,
                keep => Keep::For(Duration::from_secs(keep)),
            },
            at_least,
        }),
        ..retention
    }
}

/// The versions of a partition from its log: the entries that changed the root, in order.
fn versions_of(c: &mut SimCluster, db: &Db) -> Vec<LogEntry> {
    let mut client = c.partition_client();
    let mut all = Vec::new();
    loop {
        let read = client.entries(db.name(), all.len() as u64 + 1).unwrap();
        if read.entries.is_empty() {
            break;
        }
        all.extend(read.entries);
    }
    all.dedup_by_key(|e| e.root);
    all
}

/// Checks the snapshots of a partition whose retention has been the same from its first cut on,
/// against its log. Each is the version of some moment. Every moment has its version, from the
/// oldest snapshot that is needed up to the cut. Returns them.
fn check_snapshots(c: &mut SimCluster, db: &Db) -> Vec<KeptSnapshot> {
    let rule = db.retention().unwrap().snapshots.unwrap();
    let Kept { from, snapshots } = db.kept().unwrap();
    let now = c.network.now();
    let all = versions_of(c, db);
    let every = rule.every.as_millis() as u64;
    let at = |moment: u64| all.iter().rfind(|e| e.time.0 <= moment);
    for s in &snapshots {
        let i = all.iter().position(|e| e.index == s.index);
        let entry = &all[i.expect("a snapshot is the entry that made its version")];
        assert_eq!((entry.time, entry.root), (s.time, s.root));
        let moment = s.time.0.div_ceil(every) * every;
        assert_eq!(at(moment), Some(entry), "{s:?} is of no moment");
    }
    let Some(cut) = all.iter().find(|e| e.index == from) else {
        assert_eq!((from, &snapshots[..]), (0, &[][..]));
        return snapshots;
    };
    let first = match rule.keep {
        Keep::Forever => all[0].time.0,
        Keep::For(keep) => now.0.saturating_sub(keep.as_millis() as u64),
    };
    for moment in (first.div_ceil(every)..).map(|n| n * every) {
        if moment >= cut.time.0 {
            break;
        }
        let version = at(moment).unwrap();
        let is_kept = snapshots.iter().any(|s| s.index == version.index);
        assert!(is_kept, "no snapshot of {moment}: {snapshots:?}");
    }
    let least = usize::try_from(rule.at_least).unwrap();
    let before = all.iter().filter(|e| e.index < from).count();
    assert!(snapshots.len() >= least.min(before / 8), "{snapshots:?}");
    snapshots
}

/// Random work on partitions with snapshots, beside one of the same group that keeps every
/// version. The sweeper is stopped and started, and loses its files twice. Every version that is
/// kept stays whole, and nothing else is stored in the end.
fn run(name: &str, seed: u64, sim: SimConfig) {
    let is_faulty = sim.drop_one_in > 0;
    let (mut c, _engine, dbs) = setup(&format!("{name}_{seed}"), sim);
    insist(&c, || dbs[0].set_retention(with(window(3, 2), 2, 14, 2)));
    insist(&c, || {
        dbs[1].set_retention(with(window(4, 0), 3, FOREVER, 0))
    });
    let mut rng = Rng::new(200 + seed);
    let mut versions = Versions::default();
    let mut kept: Vec<Vec<Unfinished>> = dbs.iter().map(|_| Vec::new()).collect();
    let mut sweeper = Sweeper::start_with(&mut c, clearing());
    let mut most = 0;
    for round in 0..7 {
        for _ in 0..12 {
            let n = rng.below(3) as usize;
            match work(&dbs[n], &mut kept[n], &mut rng) {
                Ok(()) | Err(Error::Rejected { .. }) => {}
                Err(err) => assert!(is_faulty || is_refusal(&err), "{err}"),
            }
            c.network.run_for(Duration::from_millis(rng.below(600)));
            versions.note(&c, &dbs[..2]);
        }
        versions.note(&c, &dbs);
        if rng.one_in(2) || round == 3 {
            sweeper.stop(&c);
            if round == 3 || round == 5 {
                std::fs::remove_dir_all(c.dir().join("reclaim")).unwrap();
            }
            sweeper = Sweeper::start_with(&mut c, clearing());
        }
        versions.check(&c);
        most = most.max(insist(&c, || dbs[0].kept()).snapshots.len());
    }
    kept.clear();
    settle(&c, &sweeper, &dbs);
    let gone = versions.check(&c);
    let left = dbs[..2].iter().map(|db| check_snapshots(&mut c, db).len());
    let left: Vec<usize> = left.collect();
    println!("seed {seed}: {gone} versions gone, {left:?} snapshots left, {most} at once");
    // The first keeps the newest two, once all are too old. The second keeps them all.
    assert!(
        is_faulty || (gone > 10 && most > 2 && left[1] > 4),
        "{left:?}"
    );
    assert!((2..=4).contains(&left[0]) || is_faulty, "{left:?}");
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, &dbs);
}

#[test]
fn snapshots_stay_whole_while_the_rest_goes() {
    for_seeds(|seed| run("snap", seed, SimConfig::default()));
}

#[test]
fn snapshots_stay_whole_through_faults() {
    for_seeds(|seed| run("snap_faults", seed, SimConfig::crashing(seed, 4000)));
}

/// Two sweepers at once, one of them slow by turns. Neither brings back what the other has
/// dropped, and neither takes it for a fault.
#[test]
fn two_sweepers_keep_the_same_snapshots() {
    for_seeds(|seed| {
        let (mut c, _engine, dbs) = setup(&format!("snap_two_{seed}"), SimConfig::default());
        for db in &dbs {
            db.set_retention(with(window(3, 2), 2, 6, 1)).unwrap();
        }
        let mut rng = Rng::new(300 + seed);
        let mut versions = Versions::default();
        let sweeper = Sweeper::start_with(&mut c, clearing());
        c.network.run_for(Duration::from_secs(4));
        let second = Sweeper::start_in(&mut c, clearing(), "reclaim-2");
        for _ in 0..6 {
            second.slow_down(&c, Duration::from_millis(rng.below(450)));
            for _ in 0..10 {
                change(&dbs[rng.below(3) as usize], rng.below(1 << 40));
                c.network.run_for(Duration::from_millis(rng.below(500)));
            }
            versions.note(&c, &dbs);
            versions.check(&c);
        }
        second.slow_down(&c, Duration::ZERO);
        settle(&c, &sweeper, &dbs);
        settle(&c, &second, &dbs);
        assert!(versions.check(&c) > 0);
        for db in &dbs {
            check_snapshots(&mut c, db);
        }
        second.stop(&c);
        sweeper.stop(&c);
    });
}

/// A year with three seconds for a day: every version for a week, and one a day for 180 days.
/// A second system is left alone for the second half of the year, and still has ten snapshots.
#[test]
fn a_snapshot_a_day_over_a_year() {
    let moment = Duration::from_secs(DAY);
    std::thread::scope(|scope| {
        for is_left_alone in [false, true] {
            scope.spawn(move || {
                let name = format!("snap_year_{is_left_alone}");
                let mut c = cluster(&name, SimConfig::default());
                let engine = c.engine(settings());
                let db = client_partition(&engine, "one", PLAIN);
                let other = client_partition(&engine, "two", PLAIN);
                let keep = if is_left_alone { 30 } else { 180 };
                let retention = with(window(7 * DAY, 1), DAY, keep * DAY, 10);
                db.set_retention(retention).unwrap();
                let sweeper = Sweeper::start_with(&mut c, daily());
                for n in 0..2 * 365 {
                    let is_quiet = is_left_alone && n > 365;
                    change(if is_quiet { &other } else { &db }, n);
                    c.network.run_for(moment / 2);
                }
                let snapshots = check_snapshots(&mut c, &db);
                let now = c.network.now();
                let days = |time: Time| now.since(time).as_secs() / DAY;
                if is_left_alone {
                    assert_eq!(snapshots.len(), 10);
                    assert!(days(snapshots[0].time) > 180);
                } else {
                    let (age, count) = (days(snapshots[0].time), snapshots.len());
                    assert!((179..=185).contains(&age), "{age} days");
                    assert!((168..=178).contains(&count), "{count} snapshots");
                }
                sweeper.stop(&c);
            });
        }
    });
}

/// Snapshots begin with a history that is there already. What is said before is what comes. An
/// open view of a snapshot goes on, and one of a version beside it does not. A longer window, or
/// one without end, drops no snapshot. Without the rule they all go, and the open view says so.
#[test]
fn snapshots_are_set_late_and_taken_back() {
    let mut c = cluster("snap_late", SimConfig::default());
    let mut cold = settings();
    cold.block_client.cache_budget = 0;
    let engine = c.engine(cold);
    let db = client_partition(&engine, "one", PLAIN);
    let sweeper = Sweeper::start_with(&mut c, clearing());
    let all = std::slice::from_ref(&db);
    for n in 0..80 {
        change(&db, n);
        c.network.run_for(Duration::from_millis(500));
    }
    let retention = with(window(5, 3), 4, FOREVER, 0);
    let change_to = |retention: Retention| RetentionChange {
        versions: Some(retention.versions),
        at_least: Some(retention.at_least),
        snapshots: Some(retention.snapshots),
    };
    let said = sweeper.try_retention(Some("one"), change_to(retention));
    let picked = said.unwrap()[0].picked;
    assert!((7..=10).contains(&picked.snapshots.count), "{picked:?}");
    assert_eq!(db.kept().unwrap().snapshots, []);
    // The least number holds where all snapshots would be too old.
    let few = change_to(with(window(5, 3), 4, 1, 3));
    let picked_few = sweeper.try_retention(None, few).unwrap()[0].picked;
    assert_eq!(picked_few.snapshots.count, 3);
    assert_eq!(picked_few.gone + 3, picked.gone + picked.snapshots.count);
    db.set_retention(retention).unwrap();
    settle(&c, &sweeper, all);
    let snapshots = check_snapshots(&mut c, &db);
    assert!(snapshots.len() as u64 >= picked.snapshots.count);
    assert_eq!(snapshots[0].index, picked.snapshots.oldest);

    let first = snapshots[1].index;
    let view = db.view_at(first).unwrap();
    // The version after it has another root, and is no snapshot.
    let mut versions = versions_of(&mut c, &db).into_iter();
    let beside = versions.find(|e| e.index > first).unwrap().index;
    assert!(is_reclaimed(&db.view_at(beside)));
    // By its time a snapshot is found too, and a version beside it is not.
    let at = |ms: u64| std::time::UNIX_EPOCH + Duration::from_millis(ms);
    let time = snapshots[1].time.0;
    assert_eq!(db.version_at(at(time)).unwrap(), view.head());
    assert!(is_reclaimed(&db.version_at(at(time - 1))));
    view.get(rk(1)).unwrap();
    // An open view and an open transaction ask this when a block of theirs is not found.
    assert!(!db.is_reclaimed(view.head()).unwrap());
    let entry = (c.partition_client().entries("one", beside).unwrap().entries)[0];
    let gone = Head {
        index: beside,
        root: entry.root.map(BlockKey::from_u128),
    };
    assert!(db.is_reclaimed(gone).unwrap());

    db.set_retention(Retention::default()).unwrap();
    settle(&c, &sweeper, all);
    assert_eq!(db.kept().unwrap().snapshots, snapshots);
    let space = sweeper.space(false);
    assert_eq!(space.partitions[0].snapshots.count, snapshots.len() as u64);

    let none = window(5, 3);
    let picked = sweeper.try_retention(None, change_to(none)).unwrap()[0].picked;
    assert_eq!(picked.snapshots.count, 0);
    assert!(picked.gone >= snapshots.len() as u64);
    view.get(rk(1)).unwrap();
    db.set_retention(none).unwrap();
    settle(&c, &sweeper, all);
    assert_eq!(db.kept().unwrap().snapshots, []);
    assert!(is_reclaimed(&view.get(rk(2))) || is_reclaimed(&view.get(rk(1))));
    assert!(is_reclaimed(&db.view_at(first)));
    assert!(cut_of(&db) > first);
    drop(view);
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, all);
}

/// A cut was moved, and the sweeper stopped before it took the version there as its base. Then
/// the window is made longer, so that no new cut is due. The next sweeper goes by the cut that
/// was made and not by its own older base, so every snapshot stays.
#[test]
fn a_sweeper_behind_the_cut_drops_no_snapshot() {
    for keep in [FOREVER, 60] {
        let mut c = cluster(&format!("snap_behind_{keep}"), SimConfig::default());
        let engine = c.engine(settings());
        let db = client_partition(&engine, "one", PLAIN);
        let all = std::slice::from_ref(&db);
        db.set_retention(with(window(5, 1), 4, keep, 0)).unwrap();
        // This one looks at every version and may change nothing, so its base stays where it is.
        let behind = Sweeper::start(&mut c);
        let ahead = Sweeper::start_in(&mut c, clearing(), "reclaim-2");
        for n in 0..60 {
            change(&db, n);
            c.network.run_for(Duration::from_millis(500));
        }
        settle(&c, &ahead, all);
        ahead.stop(&c);
        c.network.run_for(Duration::from_secs(2));
        behind.stop(&c);
        let kept = db.kept().unwrap();
        assert!(kept.from > 0 && kept.snapshots.len() > 3, "{kept:?}");

        let wide = with(window(100_000, 1), 4, FOREVER, 0);
        db.set_retention(wide).unwrap();
        // One that has not looked at the version of the cut yet cannot say what goes.
        let new = Sweeper::start_in(&mut c, clearing(), "reclaim-3");
        let ask = Sweep::PickCut {
            partition_id: 1,
            name: "one".to_string(),
            retention: wide,
        };
        match new.ask_marker(1, ask) {
            Sweep::Failed(why) => assert!(why.contains("up to its cut"), "{why}"),
            other => panic!("{other:?}"),
        }
        new.stop(&c);

        let sweeper = Sweeper::start_with(&mut c, clearing());
        let said = sweeper.try_retention(None, RetentionChange::default());
        let picked = said.unwrap()[0].picked;
        settle(&c, &sweeper, all);
        assert_eq!(db.kept().unwrap(), kept);
        let versions = versions_of(&mut c, &db);
        let from_cut = versions.iter().filter(|e| e.index >= kept.from);
        assert_eq!((picked.cut, picked.gone), (kept.from, 0));
        assert_eq!(picked.left, from_cut.clone().count() as u64);
        assert_eq!(Some(picked.since), from_cut.map(|e| e.time).next());
        assert_eq!(picked.snapshots.count, kept.snapshots.len() as u64);
        sweeper.stop(&c);
        only_what_is_used_is_left(&mut c, all);
    }
}

/// The sweeper is stopped, and starts again without some of its files of snapshots, or with one
/// that is damaged. It makes them again before it clears anything.
#[test]
fn lost_files_of_snapshots_are_made_again() {
    for_seeds(|seed| {
        let (mut c, _engine, dbs) = setup(&format!("snap_lost_{seed}"), SimConfig::default());
        let one = std::slice::from_ref(&dbs[0]);
        dbs[0]
            .set_retention(with(window(3, 1), 2, FOREVER, 0))
            .unwrap();
        let mut rng = Rng::new(400 + seed);
        let mut versions = Versions::default();
        let mut sweeper = Sweeper::start_with(&mut c, clearing());
        for round in 0..5 {
            for n in 0..60 {
                change(&dbs[0], rng.below(1 << 40) + n);
                c.network.run_for(Duration::from_millis(rng.below(400)));
            }
            versions.note(&c, one);
            sweeper.stop(&c);
            let mut files = snap_files(&c);
            files.sort();
            assert!(files.len() > 2, "{files:?}");
            match round {
                0 => std::fs::remove_file(&files[0]).unwrap(),
                1 => std::fs::remove_file(files.last().unwrap()).unwrap(),
                2 => std::fs::remove_file(&files[files.len() / 2]).unwrap(),
                3 => {
                    let mut bytes = std::fs::read(&files[1]).unwrap();
                    bytes.truncate(bytes.len() / 2);
                    std::fs::write(&files[1], bytes).unwrap();
                }
                _ => files
                    .iter()
                    .for_each(|file| std::fs::remove_file(file).unwrap()),
            }
            sweeper = Sweeper::start_with(&mut c, clearing());
            settle(&c, &sweeper, one);
            versions.check(&c);
            check_snapshots(&mut c, &dbs[0]);
        }
        sweeper.stop(&c);
        only_what_is_used_is_left(&mut c, &dbs);
    });
}

/// The files of the snapshots of every partition.
fn snap_files(c: &SimCluster) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![c.dir().join("reclaim")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            match path.is_dir() {
                true => dirs.push(path),
                false if path.extension().is_some_and(|e| e == "snap") => found.push(path),
                false => {}
            }
        }
    }
    found
}
