//! Old versions dropped on a simulated cluster: those before a partition's cut can be read no
//! more and their blocks go, and every other version stays whole.

use std::collections::BTreeSet;
use std::time::Duration;

use super::support::{Oracle, Sweeper, cluster, cluster_with, settings};
use super::work::{
    Db, Unfinished, Versions, clear_all, clearing, for_seeds, insist, only_what_is_used_is_left,
    setup, work,
};
use crate::block_store::BlockStoreError;
use crate::btree::BTreeError;
use crate::engine::{Error, Keep, PartitionError, Retention, RetentionChange, Settings, View};
use crate::partition::CommitRejection;
use crate::reclaim::ReclaimConfig;
use crate::test_support::{PLAIN, Rng, SimCluster, SimConnector, client_partition, rk};
use crate::transport::sim::SimConfig;

pub(super) fn window(seconds: u64, at_least: u64) -> Retention {
    Retention {
        versions: Keep::For(Duration::from_secs(seconds)),
        at_least,
        snapshots: None,
    }
}

/// Work that a short window may refuse in ways that a long one does not.
pub(super) fn is_refusal(err: &Error) -> bool {
    matches!(
        err,
        Error::UploadExpired
            | Error::Partition(PartitionError::Reclaimed)
            | Error::Rejected {
                reason: CommitRejection::Expired | CommitRejection::BaseTooOld,
                ..
            }
    )
}

/// Commits a change to `db` that no other change makes.
pub(super) fn change(db: &Db, n: u64) -> u64 {
    let mut tx = db.begin().unwrap();
    let value = [&n.to_le_bytes()[..], &[7; 90]].concat();
    tx.put(rk(u128::from(n % 10)), &value).unwrap();
    tx.commit().unwrap().index
}

pub(super) fn cut_of(db: &Db) -> u64 {
    db.kept().unwrap().from
}

pub(super) fn is_reclaimed<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::Partition(PartitionError::Reclaimed)))
}

/// Lets time pass until no cut moves any more, and the space of all that is unused is given
/// back.
pub(super) fn settle(c: &SimCluster, sweeper: &Sweeper, dbs: &[Db]) {
    let cuts = || -> Vec<u64> { dbs.iter().map(|db| insist(c, || db.kept()).from).collect() };
    let mut before = cuts();
    for _ in 0..30 {
        c.network.run_for(Duration::from_secs(15));
        let now = cuts();
        if now == before {
            return clear_all(c, sweeper);
        }
        before = now;
    }
    panic!("the cuts never settle");
}

/// Random work on partitions that keep their versions for a few seconds, beside one of the same
/// group that keeps them all. The sweeper is stopped and started, and once loses its files.
fn run(name: &str, seed: u64, sim: SimConfig) {
    let is_faulty = sim.drop_one_in > 0;
    let (mut c, _engine, dbs) = setup(&format!("{name}_{seed}"), sim);
    // The first and the third partition are in one group.
    insist(&c, || dbs[0].set_retention(window(4, 5)));
    insist(&c, || dbs[1].set_retention(window(6, 0)));
    let mut rng = Rng::new(seed);
    let mut versions = Versions::default();
    let mut kept: Vec<Vec<Unfinished>> = dbs.iter().map(|_| Vec::new()).collect();
    let mut sweeper = Sweeper::start_with(&mut c, clearing());
    let mut refused = 0;
    for round in 0..6 {
        for _ in 0..12 {
            let n = rng.below(3) as usize;
            match work(&dbs[n], &mut kept[n], &mut rng) {
                Ok(()) => {}
                Err(err) if is_refusal(&err) => refused += 1,
                Err(Error::Rejected { .. }) => {}
                Err(err) => assert!(is_faulty, "{err}"),
            }
            c.network.run_for(Duration::from_millis(rng.below(500)));
            versions.note(&c, &dbs[..1]);
        }
        versions.note(&c, &dbs);
        if rng.one_in(2) {
            sweeper.stop(&c);
            if round == 3 {
                std::fs::remove_dir_all(c.dir().join("reclaim")).unwrap();
            }
            sweeper = Sweeper::start_with(&mut c, clearing());
        }
        versions.check(&c);
    }
    kept.clear();
    settle(&c, &sweeper, &dbs);
    let gone = versions.check(&c);
    let read = versions.read.len();
    println!("seed {seed}: {read} versions read, {gone} of them gone, {refused} refused");
    assert!(is_faulty || (gone > 15 && read - gone > 15));
    assert_eq!(cut_of(&dbs[2]), 0);
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, &dbs);
    // The first keeps five versions that differ, or a few more. The second keeps the newest.
    for (db, least) in [(&dbs[0], 5), (&dbs[1], 1)] {
        let cut = cut_of(db);
        let oracle = c.partition_client().entries(db.name(), cut.max(1)).unwrap();
        let mut roots: Vec<_> = oracle.entries.iter().map(|e| e.root).collect();
        roots.dedup();
        assert!(roots.len() >= least, "{} keeps {roots:?}", db.name());
        assert!(least > 1 || is_faulty || roots.len() < 8, "{roots:?}");
    }
}

#[test]
fn old_versions_go_and_the_others_stay_whole() {
    for_seeds(|seed| run("drop", seed, SimConfig::default()));
}

#[test]
fn old_versions_go_and_the_others_stay_whole_through_faults() {
    for_seeds(|seed| run("drop_faults", seed, SimConfig::crashing(seed, 4000)));
}

/// A window is set after a long run without one, on one of two partitions of a group. What it
/// drops is what was said before. The first clean-up is stopped part way and started again, and
/// runs beside new commits. Then the window is taken back. What has gone stays gone, and
/// nothing more goes.
#[test]
fn a_window_set_after_a_long_run_and_taken_back() {
    let (mut c, engine, dbs) = setup("drop_late", SimConfig::default());
    let mut versions = Versions::default();
    let mut n = 0;
    let mut work = |c: &SimCluster, times: usize| {
        for _ in 0..times {
            n += 1;
            change(&dbs[n as usize % 3], n);
            c.network.run_for(Duration::from_millis(300));
        }
    };
    let slow = ReclaimConfig {
        // A block a second.
        rewrite_rate: 4096,
        ..clearing()
    };
    let sweeper = Sweeper::start_with(&mut c, slow.clone());
    work(&c, 120);
    versions.note(&c, &dbs);
    c.network.run_for(Duration::from_secs(10));
    assert_eq!(versions.check(&c), 0);

    let change = RetentionChange {
        versions: Some(Keep::For(Duration::from_secs(5))),
        at_least: Some(10),
        snapshots: None,
    };
    let said = sweeper.try_retention(Some("one"), change).unwrap();
    let [said] = &said[..] else {
        panic!("{said:?}");
    };
    assert_eq!(said.retention, change.of(Retention::default()));
    assert!(said.picked.gone > 20 && said.picked.left >= 10, "{said:?}");
    c.network.run_for(Duration::from_secs(5));
    assert_eq!(cut_of(&dbs[0]), 0, "only asked");
    dbs[0].set_retention(said.retention).unwrap();
    assert_eq!(dbs[0].retention().unwrap(), said.retention);
    let mut sweeper = sweeper;
    for _ in 0..4 {
        c.network.run_for(Duration::from_millis(1500));
        sweeper.stop(&c);
        sweeper = Sweeper::start_with(&mut c, slow.clone());
        versions.check(&c);
    }
    let cut = cut_of(&dbs[0]);
    assert_eq!(cut, said.picked.cut);
    assert!(is_reclaimed(&dbs[0].view_at(cut - 1)));
    assert_eq!((cut_of(&dbs[1]), cut_of(&dbs[2])), (0, 0));
    work(&c, 30);
    versions.note(&c, &dbs);
    versions.check(&c);
    settle(&c, &sweeper, &dbs);
    assert!(versions.check(&c) as u64 >= said.picked.gone);

    dbs[0].set_retention(Retention::default()).unwrap();
    let cut = cut_of(&dbs[0]);
    work(&c, 45);
    versions.note(&c, &dbs);
    settle(&c, &sweeper, &dbs);
    assert_eq!(cut_of(&dbs[0]), cut);
    versions.check(&c);
    assert_eq!(cut_of(&dbs[1]), 0);
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, &dbs);
    drop(engine);
}

/// Two sweepers drop old versions at once, one of them slow by turns. Each takes up the cuts
/// that the other moved, and neither takes them for a fault.
#[test]
fn two_sweepers_drop_old_versions_at_once() {
    for_seeds(|seed| {
        let (mut c, _engine, dbs) = setup(&format!("drop_two_{seed}"), SimConfig::default());
        for db in &dbs {
            db.set_retention(window(4, 3)).unwrap();
        }
        let mut rng = Rng::new(100 + seed);
        let mut versions = Versions::default();
        let mut kept = Vec::new();
        let sweeper = Sweeper::start_with(&mut c, clearing());
        // Its periods end elsewhere, since it starts later.
        c.network.run_for(Duration::from_secs(4));
        let second = Sweeper::start_in(&mut c, clearing(), "reclaim-2");
        for _ in 0..5 {
            second.slow_down(&c, Duration::from_millis(rng.below(450)));
            for _ in 0..10 {
                let n = rng.below(3) as usize;
                kept.clear();
                match work(&dbs[n], &mut kept, &mut rng) {
                    Ok(()) | Err(Error::Rejected { .. }) => {}
                    Err(err) => assert!(is_refusal(&err), "{err}"),
                }
                c.network.run_for(Duration::from_millis(rng.below(500)));
            }
            versions.note(&c, &dbs);
            versions.check(&c);
        }
        second.slow_down(&c, Duration::ZERO);
        settle(&c, &sweeper, &dbs);
        settle(&c, &second, &dbs);
        assert!(versions.check(&c) > 0);
        second.stop(&c);
        sweeper.stop(&c);
    });
}

/// A view that is open when its version is dropped goes on until it needs a block that is gone.
/// It then fails with `Reclaimed`, through every way there is to read. A view of a version that
/// is kept is not touched. A block of it that is lost is reported as lost.
#[test]
fn an_open_view_says_that_its_version_is_gone() {
    let mut c = cluster("drop_views", SimConfig::default());
    // Nothing stays in the clients' caches.
    let mut cold = settings();
    cold.block_client.cache_budget = 0;
    let engine = c.engine(cold);
    let db = client_partition(&engine, "one", PLAIN);
    let first = change(&db, 1);
    for n in 2..14 {
        change(&db, n);
    }
    let open = || db.view_at(first).unwrap();
    let views: Vec<View<SimConnector>> = (0..5).map(|_| open()).collect();
    let mut tx = db.begin().unwrap();
    tx.put(rk(77), &[1; 40]).unwrap();
    db.set_retention(window(3, 1)).unwrap();
    // The transaction's base is replaced too.
    for n in 14..40 {
        change(&db, n);
        c.network.run_for(Duration::from_millis(200));
    }
    let sweeper = Sweeper::start_with(&mut c, clearing());
    settle(&c, &sweeper, std::slice::from_ref(&db));
    let newest = db.view().unwrap();
    assert!(first < cut_of(&db));

    let key = rk(1);
    assert!(is_reclaimed(&views[0].get(key)));
    assert!(is_reclaimed(&views[1].len(key)));
    assert!(is_reclaimed(&views[2].keys(..).next().unwrap()));
    let record = |view: &View<SimConnector>| {
        let mut bytes = Vec::new();
        let mut record = view.record(key)?;
        std::io::Read::read_to_end(&mut record, &mut bytes)?;
        Ok(bytes)
    };
    assert!(is_reclaimed(&record(&views[3])));
    assert!(is_reclaimed(&views[4].record_from(rk(0)).map(drop)));
    assert!(is_reclaimed(&tx.get(key)));
    // Neither can it commit. The primary may tell by the base or by the blocks it wrote.
    let refused = tx.commit().unwrap_err();
    assert!(is_refusal(&refused), "{refused}");
    assert_eq!(newest.get(rk(9)).unwrap().len(), 98);

    // A block that the newest version uses is lost with every copy of it.
    let info = db.info().clone();
    let (_, live) = Oracle::new(&mut c).versions(&mut c, "one");
    let noted = sweeper.used(info.id, 0, u128::MAX);
    assert_eq!(noted.iter().copied().collect::<BTreeSet<_>>(), {
        let (all, _) = Oracle::new(&mut c).versions(&mut c, "one");
        all.into_keys().collect()
    });
    sweeper.stop(&c);
    let blocks: BTreeSet<u64> = live.keys().map(|id| (id >> 64) as u64).collect();
    for i in 0..3 {
        c.stop_server(i);
        for entry in std::fs::read_dir(c.server_dir(i)).unwrap() {
            let path = entry.unwrap().path();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let id = u64::from_str_radix(stem, 16);
            if id.is_ok_and(|id| blocks.contains(&id)) {
                std::fs::remove_file(path).unwrap();
            }
        }
        c.start_server(i);
    }
    c.network.run_for(Duration::from_secs(3));
    let lost = db.view().and_then(|view| view.get(rk(9)));
    let is_lost = matches!(
        lost,
        Err(Error::Tree(BTreeError::Store(
            BlockStoreError::NotFound(_) | BlockStoreError::Unavailable
        )))
    );
    assert!(is_lost, "{lost:?}");
}

/// An upload is stored and its record removed again, and with a short window every version that
/// had it is soon gone. Its blocks are above the line, so they stay, and the upload can be
/// stored a second time.
#[test]
fn an_upload_outlives_the_versions_that_had_it() {
    // Work is protected for longer than versions are kept. So the versions go long before the
    // line passes the upload.
    let mut c = cluster_with("drop_upload", SimConfig::default(), Duration::from_secs(60));
    let engine = c.engine(Settings {
        tree_memory_budget: 64,
        ..settings()
    });
    let db = client_partition(&engine, "one", PLAIN);
    let sweeper = Sweeper::start_with(&mut c, clearing());
    db.set_retention(window(3, 1)).unwrap();
    let changes = |c: &SimCluster, seconds: u64| {
        for n in 0..seconds {
            change(&db, n);
            c.network.run_for(Duration::from_secs(1));
        }
    };
    // Versions are dropped only where the line has moved. From here on it moves every second.
    changes(&c, 70);
    let mut upload = db.upload();
    upload.append(&[5; 700]).unwrap();
    let uploaded = upload.finish().unwrap();
    let store = |key: u128| {
        let mut tx = db.begin().unwrap();
        tx.adopt(rk(key), &uploaded).unwrap();
        tx.commit().unwrap();
    };
    store(21);
    let mut tx = db.begin().unwrap();
    tx.remove(rk(21)).unwrap();
    let removed = tx.commit().unwrap().index;
    changes(&c, 40);
    assert!(cut_of(&db) > removed, "a version with the upload is left");
    store(22);
    let mut versions = Versions::default();
    versions.note(&c, std::slice::from_ref(&db));
    settle(&c, &sweeper, std::slice::from_ref(&db));
    versions.check(&c);
    assert_eq!(db.view().unwrap().get(rk(22)).unwrap(), [5; 700]);
    sweeper.stop(&c);
}

/// A year, with three seconds for a day. Each partition keeps what its retention says, and
/// each is in a system of its own, so that the systems run at the same time.
#[test]
fn each_kind_of_retention_over_a_year() {
    // The retention, the ages in days that the oldest version may have, and how many versions
    // may be left. A clean-up may be some days late, since lines and passes come once a day.
    let cases = [
        (window(DAY, 1), 1..=6, 1..=7),
        (window(30 * DAY, 5), 30..=35, 30..=36),
        (window(90 * DAY, 100), 99..=105, 100..=105),
        (Retention::default(), 364..=370, 365..=366),
    ];
    for_seeds(|n| {
        let (retention, ages, counts) = cases[n as usize].clone();
        let mut c = cluster(&format!("drop_year_{n}"), SimConfig::default());
        let engine = c.engine(settings());
        let db = client_partition(&engine, "one", PLAIN);
        db.set_retention(retention).unwrap();
        let sweeper = Sweeper::start_with(&mut c, daily());
        for day in 0..365 {
            change(&db, day);
            c.network.run_for(Duration::from_secs(DAY));
        }
        let (age, left) = kept(&mut c, &db);
        assert!(ages.contains(&age), "{retention}: {age} days");
        assert!(counts.contains(&left), "{retention}: {left} versions");
        sweeper.stop(&c);
    });
}

/// A partition is changed 150 times and then left alone, beside one of its group that is
/// changed each day. It still has its last 100 versions, though its log goes on growing with
/// every line and each of them is far older than its window.
#[test]
fn a_partition_left_alone_keeps_its_last_versions() {
    let mut c = cluster("drop_alone", SimConfig::default());
    let engine = c.engine(settings());
    let alone = client_partition(&engine, "alone", PLAIN);
    client_partition(&engine, "other group", PLAIN);
    let busy = client_partition(&engine, "busy", PLAIN);
    assert_eq!(alone.info().group, busy.info().group);
    for db in [&alone, &busy] {
        db.set_retention(window(DAY, 100)).unwrap();
    }
    // A cut falls between two lines, so these are spread over some.
    for n in 0..150 {
        change(&alone, n);
        c.network.run_for(Duration::from_millis(100));
    }
    let mut versions = Versions::default();
    versions.note(&c, std::slice::from_ref(&alone));
    let sweeper = Sweeper::start_with(&mut c, daily());
    for day in 0..200 {
        change(&busy, day);
        c.network.run_for(Duration::from_secs(DAY));
    }
    let (age, left) = kept(&mut c, &alone);
    assert!(age >= 200 && (100..=120).contains(&left), "{left}");
    let head = alone.view().unwrap().head().index;
    assert!(head > 300, "few entries: {head}");
    let gone = versions.check(&c);
    assert_eq!(
        versions.read.len() - gone,
        (head_of(&versions) - cut_of(&alone) + 1) as usize
    );
    sweeper.stop(&c);
}

/// The seconds that stand for a day.
pub(super) const DAY: u64 = 3;

pub(super) fn daily() -> ReclaimConfig {
    let day = Duration::from_secs(DAY);
    ReclaimConfig {
        sweep_every: day,
        look_every: day,
        expire_every: day,
        check_every: day,
        ..clearing()
    }
}

/// The highest version that was read.
fn head_of(versions: &Versions) -> u64 {
    versions.read.keys().map(|(_, index)| *index).max().unwrap()
}

/// The age in days of the oldest version of `db` that is kept, and how many are kept that
/// changed something.
fn kept(c: &mut SimCluster, db: &Db) -> (u64, usize) {
    let mut client = c.partition_client();
    let mut entries = client
        .entries(db.name(), cut_of(db).max(1))
        .unwrap()
        .entries;
    let age = c.network.now().since(entries[0].time).as_secs() / DAY;
    entries.dedup_by_key(|e| e.root);
    (age, entries.len())
}
