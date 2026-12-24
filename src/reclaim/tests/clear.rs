//! Clearing on a simulated cluster: every version stays readable, and what no version uses
//! goes.

use std::time::Duration;

use super::support::{Oracle, Sweeper, cluster, cluster_with, links_of, lose_link, settings};
use super::work::{
    Unfinished, Versions, clear_all, clearing, for_seeds, only_what_is_used_is_left, setup, work,
};
use crate::engine::{Error, PartitionError, Settings, Tx};
use crate::model::tables::{self, Column, Index, TableDef, Type, Value};
use crate::partition::CommitRejection;
use crate::test_support::{PLAIN, Rng, SimCluster, SimConnector, client_partition, rk};
use crate::transport::sim::SimConfig;

/// Runs random work beside a sweeper that is stopped and started, and once loses its files.
/// Every version is read whole after each round.
fn run(name: &str, seed: u64, sim: SimConfig) {
    let is_faulty = sim.drop_one_in > 0;
    let (mut c, _engine, dbs) = setup(&format!("{name}_{seed}"), sim);
    let mut rng = Rng::new(seed);
    let mut versions = Versions::default();
    let mut kept: Vec<Vec<Unfinished>> = dbs.iter().map(|_| Vec::new()).collect();
    let mut sweeper = Sweeper::start_with(&mut c, clearing());
    let mut expired = 0;
    for round in 0..6 {
        for _ in 0..12 {
            let n = rng.below(3) as usize;
            match work(&dbs[n], &mut kept[n], &mut rng) {
                Ok(()) | Err(Error::UploadExpired) => {}
                Err(Error::Rejected { reason, .. }) => {
                    expired += u32::from(reason == CommitRejection::Expired);
                }
                Err(err) => assert!(is_faulty, "{err}"),
            }
            c.network.run_for(Duration::from_millis(rng.below(500)));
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
    clear_all(&c, &sweeper);
    let groups = sweeper.space(false).groups;
    let given_back: u64 = groups.iter().map(|g| g.given_back).sum();
    let noted = versions.read.len();
    println!("seed {seed}: {noted} versions, {expired} expired, {given_back} bytes back");
    assert!(is_faulty || (noted > 60 && given_back > 0));
    versions.check(&c);
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, &dbs);
}

#[test]
fn every_version_stays_readable_and_the_rest_goes() {
    for_seeds(|seed| run("clear", seed, SimConfig::default()));
}

#[test]
fn every_version_stays_readable_through_faults_and_crashes() {
    for_seeds(|seed| run("clear_faults", seed, SimConfig::crashing(seed, 4000)));
}

/// Merged commits of a table with an index leave the client's tree and the parts that the
/// merge wrote again. They are cleared, and every version of the table stays readable.
#[test]
fn what_merged_commits_leave_is_cleared() {
    let mut c = cluster("clear_merges", SimConfig::default());
    let engine = c.engine(settings());
    let partition = client_partition(&engine, "db", tables::KIND);
    let db = tables::Db::new(&partition).unwrap().with_chunk_max(200);
    let mut tx = db.begin().unwrap();
    let def = TableDef {
        name: "t",
        columns: &[
            Column::new("n", Type::Integer),
            Column::new("s", Type::Text),
        ],
        indexes: &[Index::new("n", &["n"])],
    };
    let values = |n: i64| vec![Value::Integer(n), Value::Text("x".repeat(n as usize % 30))];
    let t = tx.load_table(&def, (0..12).map(values)).unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&t, 200).unwrap();
    let dbs = [partition];
    let mut versions = Versions::default();
    let sweeper = Sweeper::start_with(&mut c, clearing());
    for round in 0..12 {
        let mut open: Vec<_> = (0..3).map(|_| db.begin().unwrap()).collect();
        for (n, tx) in open.iter_mut().enumerate() {
            tx.insert(&t, &values(round * 3 + n as i64)).unwrap();
        }
        for tx in open {
            tx.commit().unwrap();
        }
        versions.note(&c, &dbs);
        c.network.run_for(Duration::from_millis(1500));
        versions.check(&c);
    }
    clear_all(&c, &sweeper);
    let given_back = |s: &Sweeper| {
        let space = s.space(false);
        space.groups.iter().map(|g| g.given_back).sum::<u64>()
    };
    assert!(given_back(&sweeper) > 0);
    versions.check(&c);
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, &dbs);
}

/// A commit that wrote its blocks and was never added is kept by its client. Its blocks stay
/// while it may still be added. Resumed in time it is committed, and every one of its blocks
/// is there. Another is resumed once its blocks are cleared, and is refused.
#[test]
fn a_commit_in_doubt_keeps_its_blocks_while_it_may_be_added() {
    // Longer than a client tries before it leaves a commit in doubt.
    let protected = Duration::from_secs(40);
    let mut c = cluster_with("clear_doubt", SimConfig::default(), protected);
    let engine = c.engine(settings());
    let dbs = [client_partition(&engine, "one", PLAIN)];
    let db = &dbs[0];
    let mut versions = Versions::default();
    let sweeper = Sweeper::start_with(&mut c, clearing());
    for in_time in [true, false] {
        let mut tx = db.begin().unwrap();
        for key in 0..6 {
            tx.put(rk(key), &[u8::from(in_time); 100]).unwrap();
        }
        for i in 0..3 {
            c.stop_partition_server(i);
        }
        let Err(Error::InDoubt(pending)) = tx.commit() else {
            panic!("in doubt");
        };
        for i in 0..3 {
            c.start_partition_server(i);
        }
        if !in_time {
            clear_all(&c, &sweeper);
        }
        let result = match db.resume(pending) {
            Ok(_) => None,
            Err(Error::Rejected { reason, .. }) => Some(reason),
            Err(err) => panic!("{err}"),
        };
        let expected = (!in_time).then_some(CommitRejection::Expired);
        assert_eq!(result, expected);
        versions.note(&c, &dbs);
        clear_all(&c, &sweeper);
        versions.check(&c);
    }
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, &dbs);
}

/// Two sweepers work at once, as after a failover that left the old one running. One of them
/// is slow by turns, so that it acts on what it found out long before.
#[test]
fn two_sweepers_at_once_do_no_harm() {
    for_seeds(|seed| {
        let (mut c, _engine, dbs) = setup(&format!("clear_two_{seed}"), SimConfig::default());
        let mut rng = Rng::new(100 + seed);
        let mut versions = Versions::default();
        let mut kept = Vec::new();
        let sweeper = Sweeper::start_with(&mut c, clearing());
        let second = Sweeper::start_in(&mut c, clearing(), "reclaim-2");
        for _ in 0..5 {
            second.slow_down(&c, Duration::from_millis(rng.below(450)));
            for _ in 0..10 {
                let n = rng.below(3) as usize;
                kept.clear();
                match work(&dbs[n], &mut kept, &mut rng) {
                    Ok(()) | Err(Error::Rejected { .. } | Error::UploadExpired) => {}
                    Err(err) => panic!("{err}"),
                }
                c.network.run_for(Duration::from_millis(rng.below(500)));
            }
            versions.note(&c, &dbs);
            versions.check(&c);
        }
        second.slow_down(&c, Duration::ZERO);
        clear_all(&c, &sweeper);
        clear_all(&c, &second);
        versions.check(&c);
        second.stop(&c);
        sweeper.stop(&c);
        only_what_is_used_is_left(&mut c, &dbs);
    });
}

/// A transaction wrote some of its changes early and then outlived its protection, so those
/// blocks are gone. Its client keeps nothing in its cache. Reading the changes fails, and so
/// does the commit, whether they were read or not.
#[test]
fn a_transaction_that_outlived_its_protection_fails_and_harms_nothing() {
    let mut c = cluster("clear_outlived", SimConfig::default());
    let mut small = Settings {
        tree_memory_budget: 64,
        ..settings()
    };
    small.block_client.cache_budget = 0;
    let engine = c.engine(small);
    let dbs = [client_partition(&engine, "one", PLAIN)];
    let mut versions = Versions::default();
    let sweeper = Sweeper::start_with(&mut c, clearing());
    let fill = |tx: &mut Tx<SimConnector>, keys: std::ops::Range<u128>| {
        keys.into_iter()
            .try_for_each(|key| tx.put(rk(key), &[key as u8; 60]))
    };
    let mut commits = dbs[0].begin().unwrap();
    fill(&mut commits, 0..8).unwrap();
    let mut reads = dbs[0].begin().unwrap();
    fill(&mut reads, 0..8).unwrap();
    clear_all(&c, &sweeper);
    // What it wrote itself is not there to read any more.
    let read = reads.get(rk(1));
    let gone = matches!(read, Err(Error::Partition(PartitionError::Reclaimed)));
    assert!(gone, "{read:?}");
    for tx in [reads, commits] {
        let result = tx.commit();
        let expired = matches!(
            result,
            Err(Error::Rejected {
                reason: CommitRejection::Expired,
                ..
            })
        );
        assert!(expired, "{result:?}");
    }
    let mut again = dbs[0].begin().unwrap();
    fill(&mut again, 0..16).unwrap();
    again.commit().unwrap();
    versions.note(&c, &dbs);
    clear_all(&c, &sweeper);
    versions.check(&c);
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, &dbs);
}

/// A group is stopped by a fault while there is space to give back. Nothing goes until it is
/// started again, and then every version is still there and the rest goes.
#[test]
fn a_group_started_again_is_cleared_as_before() {
    let (mut c, _engine, dbs) = setup("clear_restart", SimConfig::default());
    let mut rng = Rng::new(5);
    let mut versions = Versions::default();
    let mut kept = Vec::new();
    let mut work_all = |rng: &mut Rng, versions: &mut Versions, c: &SimCluster| {
        for n in 0..24 {
            // Only what could not be committed fails here.
            let _ = work(&dbs[n % 3], &mut kept, rng);
            kept.clear();
            c.network.run_for(Duration::from_millis(200));
        }
        versions.note(c, &dbs);
    };
    let sweeper = Sweeper::start_with(&mut c, clearing());
    work_all(&mut rng, &mut versions, &c);
    clear_all(&c, &sweeper);
    sweeper.stop(&c);

    // A block that the newest version uses after more work, and that was noted before it.
    work_all(&mut rng, &mut versions, &c);
    let info = dbs[0].info().clone();
    let (_, live) = Oracle::new(&mut c).versions(&mut c, "one");
    let reclaim = c.dir().join("reclaim");
    let noted = links_of(&reclaim, info.id);
    let lost = noted.iter().find(|link| live.contains_key(&link.0));
    lose_link(&reclaim, info.id, lost.expect("a block in use").0);

    // There are new versions, so the check comes before the first pass.
    let sweeper = Sweeper::start_with(&mut c, clearing());
    let group = |s: &Sweeper| {
        let groups = s.space(false).groups;
        groups.into_iter().find(|g| g.group == info.group).unwrap()
    };
    c.network.run_for(Duration::from_secs(12));
    let stopped = group(&sweeper);
    assert!(stopped.stopped.is_some(), "{stopped:?}");
    work_all(&mut rng, &mut versions, &c);
    c.network.run_for(Duration::from_secs(12));
    assert_eq!(group(&sweeper).given_back, stopped.given_back);

    sweeper.restart(info.group).unwrap();
    clear_all(&c, &sweeper);
    assert!(group(&sweeper).given_back > stopped.given_back);
    versions.check(&c);
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, &dbs);
}

/// A block server is away. Nothing is rewritten without it, every version stays readable, and
/// the work is done once it is back.
#[test]
fn a_server_that_is_away_holds_rewrites_up_and_harms_nothing() {
    let (mut c, _engine, dbs) = setup("clear_away", SimConfig::default());
    let mut rng = Rng::new(9);
    let mut versions = Versions::default();
    let sweeper = Sweeper::start_with(&mut c, clearing());
    let mut kept = Vec::new();
    for n in 0..30 {
        if n == 10 {
            c.stop_server(1);
        }
        let _ = work(&dbs[n % 3], &mut kept, &mut rng);
        kept.clear();
        c.network.run_for(Duration::from_millis(400));
    }
    versions.note(&c, &dbs);
    c.start_server(1);
    clear_all(&c, &sweeper);
    versions.check(&c);
    sweeper.stop(&c);
    only_what_is_used_is_left(&mut c, &dbs);
}
