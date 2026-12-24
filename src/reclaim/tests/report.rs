//! What the sweeper reports, on a simulated cluster.

use std::time::Duration;

use super::support::{Blocks, Oracle, Sweeper, cluster, lose_link, settings, total};
use crate::engine::{Engine, Partition};
use crate::test_support::{PLAIN, Rng, SimCluster, SimConnector, client_partition, rk};
use crate::transport::sim::SimConfig;
use crate::wire::NodeId;

type Db = Partition<SimConnector>;

/// Changes a few records of `db` in one commit. One time in four it uploads some bytes too,
/// and either stores them or drops them. Returns the blocks the upload wrote. A record that
/// adopts an upload takes the leaves and not the branches.
fn work(db: &Db, rng: &mut Rng, oracle: &Oracle) -> Blocks {
    let mut uploads = Blocks::new();
    let mut tx = db.begin().unwrap();
    for _ in 0..1 + rng.below(3) {
        let key = rk(rng.below(12).into());
        if rng.one_in(6) {
            tx.remove(key).unwrap();
        } else {
            tx.put(key, &rng.bytes_upto(120)).unwrap();
        }
    }
    if rng.one_in(4) {
        let mut upload = db.upload();
        upload.append(&rng.bytes(100)).unwrap();
        let uploaded = upload.finish().unwrap();
        uploads = oracle.reach_of(&uploaded);
        if rng.one_in(2) {
            tx.adopt(rk(50), &uploaded).unwrap();
        }
    }
    tx.commit().unwrap();
    uploads
}

fn setup(name: &str, sim: SimConfig) -> (SimCluster, Engine<SimConnector>, Vec<Db>) {
    let c = cluster(name, sim);
    let engine = c.engine(settings());
    let names = ["one", "two", "three"];
    let dbs = names.map(|name| client_partition(&engine, name, PLAIN));
    (c, engine, dbs.into())
}

/// The report against a full walk of every version, for partitions of two groups. What is
/// live, what older versions hold and what is dead come out to the byte, and stay so as the
/// sweeper is stopped and started, and when it starts again without its files.
#[test]
fn the_report_agrees_with_a_walk_of_every_version() {
    for seed in 0..3 {
        let (mut c, _engine, dbs) = setup(&format!("sweep_{seed}"), SimConfig::default());
        let oracle = Oracle::new(&mut c);
        let mut rng = Rng::new(seed);
        let mut uploads = [Blocks::new(), Blocks::new()];
        let mut sweeper = Sweeper::start(&mut c);
        for round in 0..5 {
            for _ in 0..12 {
                let n = rng.below(3) as usize;
                let wrote = work(&dbs[n], &mut rng, &oracle);
                uploads[dbs[n].info().group as usize - 1].extend(wrote);
                let pause = rng.below(400);
                c.network.run_for(Duration::from_millis(pause));
            }
            if round == 3 {
                sweeper.stop(&c);
                std::fs::remove_dir_all(c.dir().join("reclaim")).unwrap();
                sweeper = Sweeper::start(&mut c);
            } else if rng.one_in(2) {
                sweeper.stop(&c);
                sweeper = Sweeper::start(&mut c);
            }
            let space = sweeper.settled(&c);
            for group in &space.groups {
                let context = format!("seed {seed} round {round}: {space:?}");
                let (mut all, mut live) = (Blocks::new(), 0);
                for db in dbs.iter().filter(|db| db.info().group == group.group) {
                    let (used, newest) = oracle.versions(&mut c, db.name());
                    all.extend(used);
                    live += total(&newest);
                }
                assert_eq!(group.live, live, "{context}");
                assert_eq!(group.old, total(&all) - live, "{context}");
                let mut unused = uploads[group.group as usize - 1].clone();
                unused.retain(|block, _| !all.contains_key(block));
                assert_eq!(group.dead, total(&unused), "{context}");
                assert_eq!(group.stopped, None, "{context}");
            }
            assert_eq!(space.groups.len(), 2);
            for p in &space.partitions {
                assert!(p.head > 0 && p.marked == p.head, "{space:?}");
            }
        }
        sweeper.stop(&c);
    }
}

/// A marker asked for a range gives every id in it that is in use, the first one included
/// and the one at its end left out.
#[test]
fn a_marker_answers_for_the_range_it_is_asked_for() {
    let (mut c, _engine, dbs) = setup("sweep_range", SimConfig::default());
    let oracle = Oracle::new(&mut c);
    let mut rng = Rng::new(2);
    for _ in 0..12 {
        work(&dbs[0], &mut rng, &oracle);
    }
    let sweeper = Sweeper::start(&mut c);
    sweeper.settled(&c);
    let id = dbs[0].info().id;
    let (all, _) = oracle.versions(&mut c, "one");
    let all: Vec<u128> = all.into_keys().collect();
    assert_eq!(sweeper.used(id, 0, u128::MAX), all);
    for (n, pair) in all.windows(2).enumerate() {
        assert_eq!(sweeper.used(id, pair[0], pair[1]), all[n..=n]);
        assert_eq!(
            sweeper.used(id, pair[0] + 1, pair[1] + 1),
            all[n + 1..=n + 1]
        );
    }
    sweeper.stop(&c);
}

/// With messages lost, doubled and out of order, and services that crash, the sweeper still
/// finds every block in use.
#[test]
fn the_report_is_right_after_faults() {
    for seed in 0..3 {
        let sim = SimConfig::crashing(seed, 4000);
        let (mut c, _engine, dbs) = setup(&format!("sweep_faults_{seed}"), sim);
        let mut rng = Rng::new(seed);
        let mut sweeper = Sweeper::start(&mut c);
        for _ in 0..4 {
            for _ in 0..8 {
                let n = rng.below(3) as usize;
                let Ok(mut tx) = dbs[n].begin() else { continue };
                let edited = tx.put(rk(rng.below(12).into()), &rng.bytes_upto(120));
                // A commit may be in doubt or refused here. The log says what happened.
                let _ = edited.and_then(|()| tx.commit().map(drop));
                let pause = rng.below(400);
                c.network.run_for(Duration::from_millis(pause));
            }
            sweeper.stop(&c);
            sweeper = Sweeper::start(&mut c);
        }
        let space = sweeper.settled(&c);
        let oracle = Oracle::new(&mut c);
        for group in &space.groups {
            let mut all = Blocks::new();
            for db in dbs.iter().filter(|db| db.info().group == group.group) {
                all.extend(oracle.versions(&mut c, db.name()).0);
            }
            assert_eq!(
                group.live + group.old,
                total(&all),
                "seed {seed}: {space:?}"
            );
            assert_eq!(group.stopped, None, "seed {seed}");
        }
        sweeper.stop(&c);
    }
}

/// A marker that has missed a block is found out by the check of the newest version. The
/// group is stopped and says why, also after a restart, and the other group goes on.
#[test]
fn a_block_in_use_and_not_noted_stops_the_group() {
    let (mut c, _engine, dbs) = setup("sweep_check", SimConfig::default());
    let oracle = Oracle::new(&mut c);
    for db in &dbs {
        let mut tx = db.begin().unwrap();
        for key in 0..10 {
            tx.put(rk(key), &[key as u8; 50]).unwrap();
        }
        tx.commit().unwrap();
    }
    let sweeper = Sweeper::start(&mut c);
    sweeper.settled(&c);
    sweeper.stop(&c);

    // The files of partition "one" lose a block that its newest version uses.
    let info = dbs[0].info().clone();
    let (_, live) = oracle.versions(&mut c, "one");
    let missing = *live.keys().nth(live.len() / 2).unwrap();
    lose_link(&c.dir().join("reclaim"), info.id, missing);

    let mut sweeper = Sweeper::start(&mut c);
    for _ in 0..2 {
        // The version was checked before, so the check waits for another.
        for db in &dbs {
            let mut tx = db.begin().unwrap();
            tx.append(rk(100), b"more").unwrap();
            tx.commit().unwrap();
        }
        c.network.run_for(Duration::from_secs(10));
        let space = sweeper.space(true);
        for group in &space.groups {
            let why = group.stopped.clone().unwrap_or_default();
            let expected = group.group == info.group;
            assert_eq!(
                why.contains(&format!("{missing:032x}")),
                expected,
                "{space:?}"
            );
            assert_eq!(why.contains("partition one"), expected, "{space:?}");
        }
        sweeper.stop(&c);
        sweeper = Sweeper::start(&mut c);
    }

    // Started again, it finds the block, and the report is right for both groups.
    let other = dbs
        .iter()
        .map(|db| db.info().group)
        .find(|&g| g != info.group);
    let refused = sweeper.restart(other.unwrap()).unwrap_err();
    assert!(refused.contains("is not stopped"), "{refused}");
    sweeper.restart(info.group).unwrap();
    for _ in 0..2 {
        let space = sweeper.settled(&c);
        for group in &space.groups {
            let mut all = Blocks::new();
            for db in dbs.iter().filter(|db| db.info().group == group.group) {
                all.extend(oracle.versions(&mut c, db.name()).0);
            }
            assert_eq!(group.stopped, None, "{space:?}");
            assert_eq!(group.live + group.old, total(&all), "{space:?}");
        }
        sweeper.stop(&c);
        sweeper = Sweeper::start(&mut c);
    }
    sweeper.stop(&c);
}

/// A partition that cannot be read holds up its own group, which says so. The other group is
/// looked at as before, and the first one again once the partition is back.
#[test]
fn a_partition_that_does_not_answer_holds_up_its_group_alone() {
    let (mut c, engine, dbs) = setup("sweep_held", SimConfig::default());
    let oracle = Oracle::new(&mut c);
    let mut rng = Rng::new(1);
    for db in &dbs {
        work(db, &mut rng, &oracle);
    }
    let sweeper = Sweeper::start(&mut c);
    sweeper.settled(&c);
    // A damaged root in the log of one partition: its version cannot be read.
    let lost = crate::block_store::BlockKey::from_u128(1 << 100);
    let mut client = c.partition_client();
    let info = client.open("two").unwrap();
    let head = client.head("two").unwrap();
    let written = crate::block_store::Written {
        group: info.group,
        oldest: None,
    };
    client.commit("two", head, Some(lost), written).unwrap();
    for db in [&dbs[0], &dbs[2]] {
        work(db, &mut rng, &oracle);
    }
    c.network.run_for(Duration::from_secs(8));
    let space = sweeper.space(true);
    for group in &space.groups {
        let why = group.held_by.clone().unwrap_or_default();
        let expected = group.group == info.group;
        assert_eq!(why.contains("partition two"), expected, "{space:?}");
    }
    let marked = |name: &str| {
        let p = space.partitions.iter().find(|p| p.name == name).unwrap();
        p.marked == p.head && p.head > 0
    };
    assert_eq!(["one", "two", "three"].map(marked), [true, false, true]);
    sweeper.stop(&c);
    drop(engine);
}

/// A group waits for a partition whose log does not hold the group's line. Until it does,
/// the partition may still take what was written below the line. The report keeps the last
/// sums and says what it waits for.
#[test]
fn a_group_waits_until_every_partition_has_its_line() {
    let (mut c, _engine, dbs) = setup("sweep_line", SimConfig::default());
    let oracle = Oracle::new(&mut c);
    let mut rng = Rng::new(4);
    let work_all = |rng: &mut Rng| {
        for db in &dbs {
            work(db, rng, &oracle);
        }
    };
    work_all(&mut rng);
    let sweeper = Sweeper::start(&mut c);
    // Long enough for the blocks to be sealed and the first lines to be picked.
    c.network.run_for(Duration::from_secs(8));
    let before = sweeper.settled(&c);
    assert!(before.groups.iter().all(|g| g.line > 0), "{before:?}");

    // Nothing from the lookup service reaches a partition server in time.
    let delay = |by: Duration| {
        for &server in &c.partition_servers {
            c.network.set_link_delay(NodeId::LOOKUP, server, by);
        }
    };
    delay(Duration::from_secs(3600));
    work_all(&mut rng);
    c.network.run_for(Duration::from_secs(10));
    let held = sweeper.space(true);
    c.network.run_for(Duration::from_secs(3));
    let later = sweeper.space(true);
    for (n, group) in held.groups.iter().enumerate() {
        let why = group.held_by.clone().unwrap_or_default();
        assert!(why.contains("the new line"), "{held:?}");
        assert_eq!(group.line, before.groups[n].line, "{held:?}");
        assert_eq!(group, &later.groups[n]);
    }
    for p in &held.partitions {
        assert_eq!(p.marked, p.head, "{held:?}");
    }

    delay(Duration::ZERO);
    let after = sweeper.settled(&c);
    for (group, old) in after.groups.iter().zip(&before.groups) {
        assert!(group.line > old.line, "{after:?}");
    }
    sweeper.stop(&c);
}
