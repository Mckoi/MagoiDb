//! Batches: their shapes, where each stops and what it leaves.

use super::support::{code, failure, one, serve, until};
use crate::client::Client;
use crate::protocol::{Answer, Code, Execute, Failure, Part, Request, Value};

fn begin() -> Part {
    Part::Begin {
        database: "shop".into(),
    }
}

const COMMIT: Part = Part::Commit {
    unless_failed: false,
};

fn run(sql: &str) -> Part {
    Part::Execute(Execute::new(sql))
}

fn insert(id: i64) -> Part {
    run(&format!("INSERT INTO t VALUES ({id}, 0)"))
}

/// Sends a batch: the answers that came, and the failure if it failed.
fn batch(client: &mut Client, tx: u32, parts: Vec<Part>) -> (Vec<Answer>, Option<Failure>) {
    let number = client.send(tx, &Request::Batch(parts)).unwrap();
    client.answers(number).unwrap()
}

/// With a `Begin` and without one, with an end and without one.
#[test]
fn a_batch_of_each_shape() {
    let served = serve("shapes");
    let mut client = served.client();
    // Both.
    let tx = client.new_transaction();
    let select = run("SELECT count(*) FROM t");
    let parts = vec![begin(), insert(11), select.clone(), COMMIT];
    let (answers, failed) = batch(&mut client, tx, parts);
    assert_eq!(failed, None);
    assert_eq!(answers[..2], [Answer::Began, Answer::Done { changed: 1 }]);
    assert_eq!(answers[3], Answer::Rows(vec![vec![Value::Integer(11)]]));
    assert!(matches!(answers[5], Answer::Committed { .. }));
    assert_eq!(answers.len(), 6);
    let late = client.execute(tx, Execute::new("SELECT id FROM t"));
    assert_eq!(code(late), (Code::NoTransaction, false));
    // A `Begin` alone, statements alone, then an end alone.
    let tx = client.new_transaction();
    assert_eq!(batch(&mut client, tx, vec![begin(), insert(12)]).1, None);
    let results = client.batch(tx, vec![insert(13), select.clone()]).unwrap();
    assert_eq!(one(&results[1]), Value::Integer(13));
    assert_eq!(
        batch(&mut client, tx, vec![insert(14), Part::Rollback]).1,
        None
    );
    assert_eq!(served.value("SELECT count(*) FROM t"), Value::Integer(11));
    let tx = client.begin("shop").unwrap();
    assert_eq!(batch(&mut client, tx, vec![insert(14), COMMIT]).1, None);
    assert_eq!(served.value("SELECT count(*) FROM t"), Value::Integer(12));
    let (answers, _) = batch(&mut client, tx, vec![COMMIT]);
    assert_eq!(answers, []);
}

/// A failure at the first, a middle and the last statement, in a transaction the batch began and in
/// one already open: what came before it stays, nothing after it runs, the `Commit` least of all,
/// and the transaction is open.
#[test]
fn a_batch_stops_at_its_first_failure_and_leaves_its_transaction_open() {
    let served = serve("failures");
    let mut client = served.client();
    for own in [true, false] {
        for failing in 0..3usize {
            let tx = match own {
                true => client.new_transaction(),
                false => client.begin("shop").unwrap(),
            };
            let mut parts = vec![insert(101), insert(102), insert(103), COMMIT];
            // A key the table has.
            parts[failing] = insert(1);
            if own {
                parts.insert(0, begin());
            }
            let first = usize::from(own);
            let (answers, failed) = batch(&mut client, tx, parts);
            let failed = failed.unwrap();
            assert_eq!((failed.code, failed.ended), (Code::Duplicate, false));
            let part = (first + failing).to_string();
            assert_eq!(failed.detail("part"), Some(part.as_str()));
            assert_eq!(answers.len(), first + failing);
            let count = Execute::new("SELECT count(*) FROM t WHERE id > 100");
            let there = one(&client.execute(tx, count).unwrap());
            assert_eq!(there, Value::Integer(failing as i64));
            // It knows that a statement failed.
            let commit = Request::Commit {
                unless_failed: true,
            };
            assert_eq!(code(client.ask(tx, &commit)), (Code::StatementFailed, true));
        }
    }
    assert_eq!(served.value("SELECT count(*) FROM t"), Value::Integer(10));
}

/// Refused whole, nothing of it run: a mistake in the last text, a part out of its place, a window,
/// a database of the server's own. A transaction it would have begun is not, and its number is used.
#[test]
fn a_batch_refused_before_it_runs_changes_nothing() {
    let served = serve("refused_batches");
    let mut client = served.client();
    let own = Part::Begin {
        database: "_server".into(),
    };
    let windowed = Part::Execute(Execute {
        window: 1,
        ..Execute::new("SELECT id FROM t")
    });
    let referring = Part::Execute(Execute {
        references: true,
        ..Execute::new("SELECT id FROM t")
    });
    let cases = [
        (
            vec![begin(), insert(201), run("INSERT INTO"), COMMIT],
            2,
            Code::Parse,
        ),
        (
            vec![begin(), insert(201), begin(), COMMIT],
            2,
            Code::Invalid,
        ),
        (
            vec![begin(), insert(201), COMMIT, insert(202)],
            2,
            Code::Invalid,
        ),
        (vec![begin(), Part::Rollback, COMMIT], 1, Code::Invalid),
        (
            vec![begin(), insert(201), windowed, COMMIT],
            2,
            Code::Invalid,
        ),
        (
            vec![begin(), insert(201), referring, COMMIT],
            2,
            Code::Invalid,
        ),
        (vec![own, insert(201), COMMIT], 0, Code::NotAllowed),
    ];
    for (parts, part, expected) in cases {
        let tx = client.new_transaction();
        let (answers, failed) = batch(&mut client, tx, parts);
        let failed = failed.unwrap();
        assert_eq!((answers.len(), failed.code), (0, expected), "{failed}");
        assert_eq!(failed.detail("part"), Some(part.to_string().as_str()));
        assert!(failed.ended, "{failed}");
        assert_eq!(
            code(client.ask(tx, &Request::Rollback)),
            (Code::NoTransaction, false)
        );
    }
    // In a transaction already open, which goes on.
    let tx = client.begin("shop").unwrap();
    client.batch(tx, vec![insert(201)]).unwrap();
    for parts in [vec![insert(202), run("SELECT")], vec![]] {
        let (answers, failed) = batch(&mut client, tx, parts);
        assert_eq!((answers.len(), failed.unwrap().ended), (0, false));
    }
    let count = Execute::new("SELECT count(*) FROM t");
    let there = one(&client.execute(tx, count).unwrap());
    assert_eq!(there, Value::Integer(11));
    client.rollback(tx).unwrap();
    until("every transaction ends", || served.transactions() == 0);
    assert_eq!(served.value("SELECT count(*) FROM t"), Value::Integer(10));
}

/// Two batches that write one row, each from the head the other had: the second conflicts, and goes
/// through as it is under another number.
#[test]
fn a_batch_that_conflicts_can_be_sent_again() {
    let served = serve("again");
    let mut client = served.client();
    let update = || run("UPDATE t SET n = n + 1 WHERE id = 1");
    let tx = client.begin("shop").unwrap();
    client.batch(tx, vec![update()]).unwrap();
    let other = client.new_transaction();
    client
        .batch(other, vec![begin(), update(), COMMIT])
        .unwrap();
    let (answers, failed) = batch(&mut client, tx, vec![COMMIT]);
    let failed = failed.unwrap();
    assert_eq!((answers.len(), failed.code), (0, Code::Conflict));
    assert!(failed.ended && failed.retry);
    let whole = vec![begin(), update(), COMMIT];
    let tx = client.new_transaction();
    client.batch(tx, whole).unwrap();
    assert_eq!(
        served.value("SELECT n FROM t WHERE id = 1"),
        Value::Integer(2)
    );
}

/// A client that reads nothing holds up no commit: the batch's answers are sent once it has ended.
#[test]
fn a_slow_reader_does_not_delay_a_batchs_commit() {
    let served = serve("slow_reader");
    let mut client = served.client();
    let tx = client.new_transaction();
    let long = "SELECT ?1, ?1, ?1, ?1 FROM t";
    let long = Execute::new(long).with([Value::text("x".repeat(1 << 20))]);
    let parts = vec![begin(), insert(11), Part::Execute(long), COMMIT];
    let number = client.send(tx, &Request::Batch(parts)).unwrap();
    // 40 MiB of rows that nobody reads yet, and it has committed.
    until("the batch commits", || {
        served.value("SELECT count(*) FROM t") == Value::Integer(11)
    });
    let (answers, failed) = client.answers(number).unwrap();
    assert_eq!(failed, None);
    assert!(matches!(answers.last(), Some(Answer::Committed { .. })));
}

/// A batch of one part is as any other: its result is sent whole, though it is cancelled
/// meanwhile, and what was held under its number is let go of.
#[test]
fn a_batch_of_one_statement_is_a_batch() {
    let served = serve("batch_of_one");
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let long = Execute::new("SELECT ? FROM t").with([Value::text("x".repeat(3 << 20))]);
    let parts = vec![Part::Execute(long)];
    let number = client.send(tx, &Request::Batch(parts)).unwrap();
    // It is being sent.
    client.answer_to(number).unwrap();
    client.send(0, &Request::Cancel { of: number }).unwrap();
    let (answers, failed) = client.answers(number).unwrap();
    assert_eq!(failed, None);
    assert!(matches!(answers.last(), Some(Answer::Done { .. })));

    let paused = Execute {
        window: 1,
        ..Execute::new("SELECT ?, id FROM t").with([Value::text("x".repeat(1_000))])
    };
    let of = client.send(tx, &Request::Execute(paused)).unwrap();
    assert_eq!(client.wait(of).unwrap().last(), Some(&Answer::Paused));
    let parts = vec![run("SELECT id FROM t")];
    client.send_as(of, tx, &Request::Batch(parts)).unwrap();
    client.wait(of).unwrap();
    let rest = client.ask(tx, &Request::Fetch { of, window: 0 });
    assert_eq!(code(rest), (Code::NoSuch, false));
}

#[test]
fn a_batchs_results_have_the_transactions_limit_together() {
    let mut config = super::support::config();
    config.limits.results = 3 << 20;
    let served = super::support::serve_with("batch_results", config, 1);
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let long = || {
        let text = Value::text("x".repeat(1 << 20));
        Part::Execute(Execute::new("SELECT ? FROM t").with([text]))
    };
    assert_eq!(client.batch(tx, vec![long(), long()]).unwrap().len(), 2);
    let failed = failure(client.batch(tx, vec![long(), long(), long()]));
    assert_eq!(failed.code, Code::ResultTooLong);
    assert_eq!(failed.detail("part"), Some("2"));
}
