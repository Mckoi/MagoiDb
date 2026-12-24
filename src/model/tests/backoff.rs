//! The backoff parts (`docs/data-model-plan.md`, section 11), and the commit loop the
//! tests write from them (`test_support::transact`), which keeps the rules
//! `Partition::transact` had: these were its tests, moved in build step 4 when it went.

use std::time::Duration;

use super::support::{cluster, get, partition, put_all, rk, settings};
use crate::engine::*;
use crate::model::named::{self, WRITE_SET};
use crate::model::{Backoff, worth_another_attempt};
use crate::test_support::{SimCluster, SimConnector, ask, transact, transact_with};
use crate::wire::{Message, NodeId};

#[test]
fn the_defaults_and_the_bounds() {
    let backoff = Backoff::default();
    assert_eq!(
        backoff,
        Backoff {
            max_attempts: 10,
            first: Duration::from_millis(2),
            max: Duration::from_millis(250),
        }
    );
    let bounds: Vec<u64> = (1..=9)
        .map(|a| backoff.bound(a).as_millis() as u64)
        .collect();
    assert_eq!(bounds, [2, 4, 8, 16, 32, 64, 128, 250, 250]);
    assert!(backoff.another_after(9));
    assert!(!backoff.another_after(10));
    // A loop of no attempts still makes one.
    let none = Backoff {
        max_attempts: 0,
        ..backoff
    };
    assert!(!none.another_after(1));
    assert_eq!(backoff.bound(u32::MAX), Duration::from_millis(250));
    for reason in [
        CommitRejection::Stale,
        CommitRejection::Conflict(vec![1]),
        CommitRejection::BaseTooOld,
        CommitRejection::Expired,
    ] {
        assert!(worth_another_attempt(&reason), "{reason:?}");
    }
    assert!(!worth_another_attempt(&CommitRejection::Unavailable));
}

fn primary(c: &mut SimCluster, name: &str) -> NodeId {
    let probe = c.endpoint();
    let message = Message::LocatePartition {
        name: name.to_string(),
    };
    match ask(&probe, NodeId::LOOKUP, message) {
        Message::PartitionLocated {
            primary: Some(primary),
            ..
        } => primary,
        other => panic!("unexpected reply {other:?}"),
    }
}

#[test]
fn the_loop_retries_a_conflict_waits_between_attempts_and_gives_up() {
    let c = cluster("magoi_transact");
    let engine = c.engine(settings());
    let backoff = Backoff {
        max_attempts: 3,
        first: Duration::from_millis(100),
        max: Duration::from_millis(150),
    };
    let db = partition(&engine, "db", named::KIND);
    let other = db.clone();
    let network = c.network.clone();

    // Each attempt, another writer changes the record first.
    let mut starts = Vec::new();
    let result = transact_with(&db, &backoff, |tx| {
        starts.push(network.now());
        put_all(&other, &[(1, b"theirs")]);
        tx.put(rk(1), b"mine")?;
        Ok::<_, Error>(())
    });
    assert!(matches!(
        result,
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(_),
            ..
        })
    ));
    assert_eq!(starts.len(), 3);
    assert_eq!(get(&db, 1), b"theirs");
    // Two waits, each within a bound that doubled up to `max_backoff`, made on the
    // network's clock.
    let waits = engine.waits();
    let bounds: Vec<Duration> = waits.iter().map(|w| w.0).collect();
    assert_eq!(
        bounds,
        [Duration::from_millis(100), Duration::from_millis(150)]
    );
    for (n, &(bound, wait)) in waits.iter().enumerate() {
        assert!(wait <= bound, "{waits:?}");
        assert!(
            starts[n + 1].since(starts[n]) >= wait,
            "{starts:?} {waits:?}"
        );
    }

    // A conflict on the first attempt only: the second commits.
    let mut attempts = 0;
    let ((), head) = transact_with(&db, &backoff, |tx| {
        attempts += 1;
        if attempts == 1 {
            put_all(&other, &[(1, b"theirs again")]);
        }
        tx.put(rk(1), b"mine")?;
        Ok::<_, Error>(())
    })
    .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(db.head().unwrap(), head);
    assert_eq!(get(&db, 1), b"mine");
    assert_eq!(engine.waits().len(), 3);
}

#[test]
fn an_error_from_the_closure_is_returned_and_nothing_is_sent() {
    #[derive(Debug)]
    enum Mine {
        Api,
        Gave,
    }
    impl From<Error> for Mine {
        fn from(_: Error) -> Self {
            Mine::Api
        }
    }
    let c = cluster("magoi_closure_error");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    let start = db.head().unwrap();
    let result: Result<((), Head), Mine> = transact(&db, |tx| {
        tx.put(rk(1), b"lost")?;
        Err(Mine::Gave)
    });
    assert!(matches!(result, Err(Mine::Gave)));
    assert_eq!(db.head().unwrap(), start);
    // A system key refused inside the closure comes back through `From`.
    let result: Result<((), Head), Mine> = transact(&db, |tx| Ok(tx.put(WRITE_SET, b"x")?));
    assert!(matches!(result, Err(Mine::Api)));
    assert_eq!(engine.idle_addresses().len(), 1);
}

/// Commits for which `meddle` makes trouble on the first attempt, with a 2-second
/// commit timeout, so a commit in doubt is resumed while its base is young.
fn in_doubt_cluster(name: &str) -> (SimCluster, Engine<SimConnector>) {
    let c = cluster(name);
    let mut settings = settings();
    settings.partition_client.commit_timeout = Duration::from_secs(2);
    let engine = c.engine(settings);
    (c, engine)
}

const AN_HOUR: Duration = Duration::from_secs(3600);

#[test]
fn the_loop_resumes_a_commit_in_doubt_that_was_added() {
    let (mut c, engine) = in_doubt_cluster("magoi_doubt_added");
    let db = partition(&engine, "db", named::KIND);
    let primary = primary(&mut c, "db");
    let start = db.head().unwrap();
    let before = engine.idle_addresses();
    assert_eq!(before.len(), 1);

    // The primary adds the commit, but its answer is lost to this client.
    let mut attempts = 0;
    let ((), head) = transact(&db, |tx| {
        attempts += 1;
        c.network
            .set_link_delay(primary, tx.partition_client_address(), AN_HOUR);
        tx.put(rk(1), b"once")?;
        Ok::<_, Error>(())
    })
    .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(head.index, start.index + 1);
    assert_eq!(db.head().unwrap(), head);
    assert_eq!(get(&db, 1), b"once");
    // A new partition client on a new address, and the same block client. The old
    // address is released, and only it.
    let after = engine.idle_addresses();
    assert_eq!(after.len(), 1);
    assert_ne!(after[0].0, before[0].0);
    assert_eq!(after[0].1, before[0].1);
    assert_eq!(c.released(), [before[0].0]);
}

#[test]
fn the_loop_runs_again_when_a_resumed_commit_is_rejected() {
    let (mut c, engine) = in_doubt_cluster("magoi_doubt_rejected");
    let db = partition(&engine, "db", named::KIND);
    let other = db.clone();
    let primary = primary(&mut c, "db");

    // The commit is held up on its way, and meanwhile another writer changes the
    // record: the resumed commit is the first the primary sees, and conflicts.
    let mut attempts = 0;
    let mut held_up = None;
    let ((), _) = transact(&db, |tx| {
        attempts += 1;
        if attempts == 1 {
            held_up = Some(tx.partition_client_address());
            c.network
                .set_link_delay(tx.partition_client_address(), primary, AN_HOUR);
            put_all(&other, &[(1, b"theirs")]);
        }
        tx.put(rk(1), b"mine")?;
        Ok::<_, Error>(())
    })
    .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(get(&db, 1), b"mine");
    assert_eq!(engine.waits().len(), 1);
    // The commit ended in doubt: the client that sent it was replaced.
    let held_up = held_up.unwrap();
    assert!(engine.idle_addresses().iter().all(|&(p, _)| p != held_up));
}

#[test]
fn the_loop_returns_a_commit_still_in_doubt_and_resume_finishes_it() {
    let (c, engine) = in_doubt_cluster("magoi_doubt_still");
    let db = partition(&engine, "db", named::KIND);
    let elsewhere = partition(&engine, "elsewhere", named::KIND);

    // Every partition server stops before the commit is sent.
    let mut attempts = 0;
    let mut sent_by = None;
    let result = transact(&db, |tx| {
        attempts += 1;
        sent_by = Some(tx.partition_client_address());
        for i in 0..3 {
            c.stop_partition_server(i);
        }
        tx.put(rk(1), b"late")?;
        Ok::<_, Error>(())
    });
    let Err(Error::InDoubt(pending)) = result else {
        panic!("unexpected {result:?}");
    };
    assert_eq!(attempts, 1);
    assert_eq!(pending.partition(), "db");
    // The client that sent the commit was replaced, and so was the one that resumed
    // it, since that ended in doubt too.
    let released = c.released();
    assert_eq!(released.len(), 2, "{released:?}");
    assert_eq!(released[0], sent_by.unwrap());
    assert!(
        engine
            .idle_addresses()
            .iter()
            .all(|(p, _)| !released.contains(p))
    );

    // Another partition's handle refuses it.
    assert!(matches!(
        elsewhere.resume(pending.clone()),
        Err(Error::Partition(PartitionError::NotFound))
    ));
    // Once the servers are back, resuming adds it.
    for i in 0..3 {
        c.start_partition_server(i);
    }
    c.network.run_for(Duration::from_secs(1));
    let head = db.resume(pending).unwrap();
    assert_eq!(db.head().unwrap().root, head.root);
    assert_eq!(get(&db, 1), b"late");
}
