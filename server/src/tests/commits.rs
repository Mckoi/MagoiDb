//! Each outcome of a commit that a client can bring about, and the others by the function that
//! names them.

use std::time::Duration;

use magoidb::engine::{self, BTreeError, CommitRejection, PartitionError};

use super::support::{ADMIN, PASSWORD, Served, code, config, failure, serve, system};
use crate::client::{Client, Error};
use crate::failures::{self, Named};
use crate::protocol::{Code, Execute, Request, Value};

fn commit() -> Request {
    Request::Commit {
        unless_failed: false,
    }
}

#[test]
fn a_row_two_commits_write_is_a_conflict_worth_another_attempt() {
    let served = serve("conflict");
    let mut client = served.client();
    let update = || Execute::new("UPDATE t SET n = n + 1 WHERE id = 3");
    let (first, second) = (client.begin("shop").unwrap(), client.begin("shop").unwrap());
    for tx in [first, second] {
        client.execute(tx, update()).unwrap();
    }
    client.commit(first).unwrap();
    let refused = failure(client.commit(second));
    assert_eq!(
        (refused.code, refused.detail("table")),
        (Code::Conflict, Some("t"))
    );
    assert!(refused.ended && refused.retry);
    assert_eq!(
        code(client.ask(second, &commit())),
        (Code::NoTransaction, false)
    );
    let again = client.begin("shop").unwrap();
    client.execute(again, update()).unwrap();
    client.commit(again).unwrap();
    assert_eq!(
        served.value("SELECT n FROM t WHERE id = 3"),
        Value::Integer(2)
    );
}

#[test]
fn a_unique_key_two_commits_take_is_named_and_not_worth_another_attempt() {
    let served = serve("unique");
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let index = "CREATE UNIQUE INDEX by_name ON names (name)";
    for sql in ["CREATE TABLE names (name TEXT)", index] {
        client.execute(tx, Execute::new(sql)).unwrap();
    }
    client.commit(tx).unwrap();
    let insert = || Execute::new("INSERT INTO names VALUES ('ann')");
    let transactions = [(); 3].map(|()| client.begin("shop").unwrap());
    let [first, second, third] = transactions;
    for tx in transactions {
        client.execute(tx, insert()).unwrap();
    }
    client.commit(first).unwrap();
    let refused = failure(client.commit(second));
    assert_eq!(refused.code, Code::UniqueViolation);
    assert_eq!(refused.detail("table"), Some("names"));
    assert_eq!(refused.detail("index"), Some("by_name"));
    assert!(refused.ended && !refused.retry);
    // A table dropped meanwhile goes unnamed, and is a conflict.
    let tx = client.begin("shop").unwrap();
    client
        .execute(tx, Execute::new("DROP TABLE names"))
        .unwrap();
    client.commit(tx).unwrap();
    let refused = failure(client.commit(third));
    assert_eq!((refused.code, refused.details), (Code::Conflict, vec![]));
}

#[test]
fn a_transaction_that_wrote_nothing_commits_at_its_base() {
    let served = serve("nothing");
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let first = client.commit(tx).unwrap();
    let tx = client.begin("shop").unwrap();
    assert_eq!(client.commit(tx).unwrap(), first);
}

/// A system whose clients wait a millisecond for a commit, and a commit that takes longer: one of
/// thousands of rows, off the head, which the partition has to merge. It ends in doubt, and each
/// `Resume` gives the real outcome or the doubt again. The doubt is the transaction's number's, and
/// the server's word for it is never that it may be run again.
#[test]
fn a_commit_in_doubt_is_resumed_to_its_real_outcome() {
    let served = serve("in_doubt");
    let dir = served.stop();
    let mut hasty = system();
    hasty.settings.partition_client.commit_timeout = Duration::from_millis(1);
    let served = Served::again(dir, hasty, config());
    // Everything else the partition is asked has as little time, and is asked again.
    fn insist<T>(mut ask: impl FnMut() -> Result<T, Error>) -> T {
        loop {
            match ask() {
                Err(Error::Failed(failure)) if failure.code == Code::Unavailable => {}
                answer => return answer.unwrap_or_else(|err| panic!("{err}")),
            }
        }
    }
    let mut client = served.connect();
    insist(|| client.login(ADMIN, PASSWORD));
    let insert = |from: i64, rows: i64| {
        let rows: Vec<String> = (from..from + rows).map(|id| format!("({id}, 0)")).collect();
        Execute::new(format!("INSERT INTO t VALUES {}", rows.join(", ")))
    };
    let large = insist(|| client.begin("shop"));
    let small = insist(|| client.begin("shop"));
    // Its row ids are a commit's too, which can itself take too long.
    let run = |client: &mut Client, tx, execute: Execute| {
        while let Err(err) = client.execute(tx, execute.clone()) {
            let failure = err.failure().expect("the server's word").clone();
            assert!(!failure.ended, "{failure}");
            match failure.code {
                Code::LeaseInDoubt => assert!(!failure.retry),
                code => assert_eq!(code, Code::Unavailable),
            }
        }
    };
    // Commits, and gives how often it was in doubt.
    let settle = |client: &mut Client, tx| {
        let (mut request, mut doubts) = (commit(), 0);
        while let Err(err) = client.ask(tx, &request) {
            // Refused for want of a thread, it can still be asked after.
            let state = &served.server().inner.state;
            let busy = std::mem::replace(&mut crate::lock(state).tasks, crate::TASKS);
            let refused = failure(client.ask(tx, &Request::Resume));
            crate::lock(state).tasks = busy;
            assert_eq!(refused.code, Code::TooManyRequests);
            assert!(!refused.ended && !refused.retry);
            let doubt = err.failure().expect("the server's word").clone();
            assert_eq!(doubt.code, Code::InDoubt, "{doubt}");
            assert!(doubt.ended && !doubt.retry);
            (request, doubts) = (Request::Resume, doubts + 1);
        }
        doubts
    };
    run(&mut client, large, insert(1_000, 8_000));
    run(&mut client, small, insert(100, 1));
    settle(&mut client, small);
    let doubts = settle(&mut client, large);
    assert!(doubts > 0, "the commit was quick");
    for tx in [large, small] {
        let again = client.ask(tx, &Request::Resume);
        assert_eq!(code(again), (Code::NoSuch, false));
    }
    assert_eq!(
        served.value("SELECT count(*) FROM t"),
        Value::Integer(8_011)
    );
}

#[test]
fn every_other_outcome_has_its_code_and_flags() {
    let head = engine::Head {
        index: 1,
        root: None,
    };
    let rejected = |reason| engine::Error::Rejected { reason, head };
    let cases = [
        (rejected(CommitRejection::Stale), Code::Conflict, true),
        (rejected(CommitRejection::BaseTooOld), Code::Conflict, true),
        (rejected(CommitRejection::Expired), Code::Expired, true),
        (
            rejected(CommitRejection::Superseded),
            Code::CommitRefused,
            false,
        ),
        (
            rejected(CommitRejection::WrongGroup),
            Code::CommitRefused,
            false,
        ),
        (
            engine::Error::Partition(PartitionError::Reclaimed),
            Code::Reclaimed,
            true,
        ),
        (
            engine::Error::Partition(PartitionError::Unavailable),
            Code::Unavailable,
            true,
        ),
        (
            engine::Error::Tree(BTreeError::TooLarge),
            Code::CommitFailed,
            false,
        ),
        (
            magoidb::model::tables::Error::Interrupted.into(),
            Code::CommitFailed,
            false,
        ),
    ];
    for (err, code, retry) in cases {
        let failure = failures::commit(&err, &Named::NOTHING);
        assert_eq!((failure.code, failure.retry), (code, retry), "{err}");
        assert!(failure.ended);
    }
}
