//! Random work on a simulated cluster beside a sweeper, and the checks that every kept version
//! is whole and nothing else is stored.

use std::collections::BTreeMap;
use std::time::Duration;

use super::support::{Blocks, Oracle, Sweeper, cluster, quick, settings, total};
use crate::engine::{
    Engine, Error, Kept, Partition, PartitionError, PendingCommit, Settings, Tx, Uploaded,
};
use crate::reclaim::ReclaimConfig;
use crate::test_support::{PLAIN, Rng, SimCluster, SimConnector, client_partition, rk};
use crate::transport::sim::SimConfig;

pub(super) type Db = Partition<SimConnector>;

/// Clears every block of which anything is unused.
pub(super) fn clearing() -> ReclaimConfig {
    ReclaimConfig {
        clear: true,
        rewrite_at: 1,
        ..quick()
    }
}

/// The records of every version, each version read soon after it was committed.
#[derive(Default)]
pub(super) struct Versions {
    pub(super) read: BTreeMap<(String, u64), Read>,
    /// How many times a version was gone before it could be read.
    pub(super) missed: u64,
}

/// What a version was read as: its root and its records.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Read {
    root: Option<u128>,
    records: BTreeMap<u128, Vec<u8>>,
}

/// Every record of one version, read whole through `db`.
fn read(db: &Db, index: u64) -> Result<Read, Error> {
    let view = db.view_at(index)?;
    let mut records = BTreeMap::new();
    for key in view.keys(..) {
        let key = key?;
        records.insert(key.as_u128(), view.get(key)?);
    }
    let root = view.head().root.map(|root| root.as_u128());
    Ok(Read { root, records })
}

/// Tries `f` until no server is in its way, as after a crash.
pub(super) fn insist<T>(c: &SimCluster, mut f: impl FnMut() -> Result<T, Error>) -> T {
    let mut last = None;
    for _ in 0..40 {
        match f() {
            Ok(v) => return v,
            Err(err) => last = Some(err),
        }
        c.network.run_for(Duration::from_millis(500));
    }
    panic!("{last:?}");
}

impl Versions {
    /// Reads the versions that are new since the last call.
    pub(super) fn note(&mut self, c: &SimCluster, dbs: &[Db]) {
        for db in dbs {
            let head = insist(c, || db.view().map(|v| v.head().index));
            for index in 1..=head {
                let key = (db.name().to_string(), index);
                if self.read.contains_key(&key) {
                    continue;
                }
                match insist(c, || kept(db, (index, read(db, index)))) {
                    Some(read) => drop(self.read.insert(key, read)),
                    None => self.missed += 1,
                }
            }
        }
    }

    /// Reads every version again and compares. One that is not kept any more must be before its
    /// partition's cut, and every one before the cut must say so, unless it is a snapshot.
    /// Returns how many are gone.
    ///
    /// The client is a new one, whose cache holds no block that may be gone.
    pub(super) fn check(&self, c: &SimCluster) -> usize {
        let engine = c.engine(settings());
        let mut dbs: BTreeMap<&str, (Db, Kept)> = BTreeMap::new();
        let mut gone = 0;
        for ((name, index), before) in &self.read {
            let (db, there) = (dbs.entry(name)).or_insert_with(|| {
                let db = insist(c, || engine.partition(name));
                let there = insist(c, || db.kept());
                (db, there)
            });
            match insist(c, || kept(db, (*index, read(db, *index)))) {
                Some(found) => {
                    assert_eq!(found, *before, "version {index} of {name}");
                    let is_kept = *index >= there.from || is_snapshot(there, before);
                    assert!(is_kept, "version {index} of {name}, {there:?}");
                }
                None => {
                    // It may have been dropped just now.
                    let there = insist(c, || db.kept());
                    assert!(!is_snapshot(&there, before), "version {index}, {there:?}");
                    gone += 1;
                }
            }
        }
        gone
    }
}

/// Whether a snapshot has the root of a version that was read.
fn is_snapshot(kept: &Kept, read: &Read) -> bool {
    kept.snapshots.iter().any(|s| s.root == read.root)
}

/// `read` of a version of `db`, or `None` if the version is not kept any more. That is checked
/// against the partition's cut.
fn kept<T>(db: &Db, (index, read): (u64, Result<T, Error>)) -> Result<Option<T>, Error> {
    match read {
        Ok(read) => Ok(Some(read)),
        Err(Error::Partition(PartitionError::Reclaimed)) => {
            assert!(index < db.kept()?.from, "version {index} of {}", db.name());
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// After the last pass, what is stored below the lines is exactly what the versions use. The
/// servers are measured anew, by a sweeper that has no sums yet and clears nothing.
pub(super) fn only_what_is_used_is_left(c: &mut SimCluster, dbs: &[Db]) {
    let groups = |c: &SimCluster| {
        let listed = std::fs::read_dir(c.dir().join("reclaim")).unwrap();
        let paths = listed.map(|e| e.unwrap().path());
        paths.filter(|p| p.is_file()).collect::<Vec<_>>()
    };
    for path in groups(c) {
        std::fs::remove_file(path).unwrap();
    }
    let sweeper = Sweeper::start(c);
    let space = sweeper.settled(c);
    let oracle = Oracle::new(c);
    for group in &space.groups {
        let mut all = Blocks::new();
        for db in dbs.iter().filter(|db| db.info().group == group.group) {
            all.extend(oracle.versions(c, db.name()).0);
        }
        assert_eq!(group.live + group.old, total(&all), "{space:?}");
        assert_eq!((group.dead, &group.stopped), (0, &None), "{space:?}");
    }
    sweeper.stop(c);
}

/// Lets the sweeper work until nothing is left to clear. Where servers crash and messages are
/// lost, how long that takes varies widely with the seed: up to 68 rounds in 16 of them.
pub(super) fn clear_all(c: &SimCluster, sweeper: &Sweeper) {
    for _ in 0..200 {
        c.network.run_for(Duration::from_secs(3));
        let space = sweeper.space(false);
        let done = |g: &crate::reclaim::GroupSpace| {
            assert_eq!(g.stopped, None, "{space:?}");
            g.dead + g.unfinished == 0 && g.held_by.is_none()
        };
        if !space.groups.is_empty() && space.groups.iter().all(done) {
            return;
        }
    }
    panic!("never cleared: {:?}", sweeper.space(false));
}

/// Work that may commit long after it wrote its first block, or never.
pub(super) enum Unfinished {
    Tx(Box<Tx<SimConnector>>),
    Upload(Uploaded),
    Doubt(PendingCommit),
}

/// One client's random work on `db`: commits, transactions left open with changes already
/// written, uploads kept for later, and all of these dropped or taken up again.
pub(super) fn work(db: &Db, kept: &mut Vec<Unfinished>, rng: &mut Rng) -> Result<(), Error> {
    let mut tx = db.begin()?;
    for _ in 0..1 + rng.below(4) {
        let key = rk(rng.below(16).into());
        match rng.below(5) {
            0 => tx.remove(key)?,
            1 => tx.append(key, &rng.bytes_upto(60))?,
            _ => tx.put(key, &rng.bytes_upto(120))?,
        }
    }
    match rng.below(5) {
        0 => kept.push(Unfinished::Tx(Box::new(tx))),
        1 => {
            let mut upload = db.upload();
            upload.append(&rng.bytes(150))?;
            let uploaded = upload.finish()?;
            tx.adopt(rk(40 + u128::from(rng.below(3))), &uploaded)?;
            // It may be stored again, long after.
            kept.push(Unfinished::Upload(uploaded));
            tx.commit()?;
        }
        _ => match tx.commit() {
            Err(Error::InDoubt(pending)) => kept.push(Unfinished::Doubt(pending)),
            result => drop(result?),
        },
    }
    if !kept.is_empty() && rng.one_in(3) {
        match kept.swap_remove(rng.below(kept.len() as u64) as usize) {
            Unfinished::Tx(mut tx) if rng.one_in(2) => {
                tx.put(rk(30), &rng.bytes_upto(90))?;
                tx.commit()?;
            }
            Unfinished::Upload(uploaded) if rng.one_in(2) => {
                let mut tx = db.begin()?;
                tx.adopt(rk(50), &uploaded)?;
                tx.commit()?;
            }
            Unfinished::Doubt(pending) if rng.one_in(2) => drop(db.resume(pending)?),
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn setup(name: &str, sim: SimConfig) -> (SimCluster, Engine<SimConnector>, Vec<Db>) {
    let c = cluster(name, sim);
    // Little memory, so that open transactions write some of their changes early.
    let engine = c.engine(Settings {
        tree_memory_budget: 64,
        ..settings()
    });
    let names = ["one", "two", "three"];
    let dbs = names.map(|name| client_partition(&engine, name, PLAIN));
    (c, engine, dbs.into())
}

/// Runs `f` for each seed, all at the same time.
pub(super) fn for_seeds(f: impl Fn(u64) + Sync) {
    std::thread::scope(|scope| {
        for seed in 0..4 {
            let f = &f;
            scope.spawn(move || f(seed));
        }
    });
}
