//! What stops a statement, and what is left of its transaction.

use std::thread;
use std::time::{Duration, Instant};

use super::support::{code, config, endless, failure, one, serve_with, until};
use crate::protocol::{Code, Execute, Part, Request, Value};

const ROWS: u32 = 200;

fn served(name: &str) -> super::support::Served {
    serve_with(name, config(), ROWS)
}

/// The rows a statement counts in a transaction that a stop did not end.
const COUNT: &str = "SELECT count(*) FROM t";

#[test]
fn a_request_is_cancelled_while_it_runs_while_it_waits_and_after_its_answer() {
    let served = served("cancelled");
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let running = client.send(tx, &Request::Execute(endless())).unwrap();
    let delete = Request::Execute(Execute::new("DELETE FROM t"));
    let waiting = client.send(tx, &delete).unwrap();
    let after = client
        .send(tx, &Request::Execute(Execute::new(COUNT)))
        .unwrap();
    for of in [waiting, running] {
        client.send(0, &Request::Cancel { of }).unwrap();
        let cancelled = match of == waiting {
            // Its turn has not come.
            true => continue,
            false => client.rows(running),
        };
        assert_eq!(code(cancelled), (Code::Cancelled, false));
    }
    assert_eq!(code(client.rows(waiting)), (Code::Cancelled, false));
    assert_eq!(one(&client.rows(after).unwrap()), Value::Integer(200));
    // Too late, for a request answered and for one there never was: nothing is stopped.
    for of in [after, 9_999] {
        client.send(0, &Request::Cancel { of }).unwrap();
    }
    let rows = client.execute(tx, Execute::new(COUNT)).unwrap();
    assert_eq!(one(&rows), Value::Integer(200));
    client.commit(tx).unwrap();
}

/// Its time starts with the statement, not with the request: one that waits longer than its time
/// behind another still runs.
#[test]
fn a_statement_runs_out_of_its_own_time() {
    let served = served("timed_out");
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let timed = |execute, timeout_ms| {
        Request::Execute(Execute {
            timeout_ms,
            ..execute
        })
    };
    let start = Instant::now();
    let first = client.send(tx, &timed(endless(), 800)).unwrap();
    let second = client.send(tx, &timed(Execute::new(COUNT), 400)).unwrap();
    assert_eq!(code(client.rows(first)), (Code::TimedOut, false));
    let took = start.elapsed();
    let soon = Duration::from_millis(800)..Duration::from_secs(5);
    assert!(soon.contains(&took), "{took:?}");
    assert_eq!(one(&client.rows(second).unwrap()), Value::Integer(200));
}

/// In a batch each statement has its own time too, and the flag is the batch's: the one that is
/// stopped fails it.
#[test]
fn a_batch_is_stopped_at_any_part() {
    let served = served("stopped_batch");
    let mut client = served.client();
    let timed = |execute, timeout_ms| {
        Part::Execute(Execute {
            timeout_ms,
            ..execute
        })
    };
    let begin = Part::Begin {
        database: "shop".into(),
    };
    let commit = Part::Commit {
        unless_failed: false,
    };
    let insert = Part::Execute(Execute::new("INSERT INTO t VALUES (1000, 0)"));
    let parts = vec![begin, insert, timed(endless(), 300), commit];
    let tx = client.new_transaction();
    let failed = failure(client.batch(tx, parts.clone()));
    assert_eq!((failed.code, failed.ended), (Code::TimedOut, false));
    assert_eq!(failed.detail("part"), Some("2"));
    client.rollback(tx).unwrap();
    // Cancelled while it waits: at its first part.
    let tx = client.begin("shop").unwrap();
    let running = client.send(tx, &Request::Execute(endless())).unwrap();
    let batch = client
        .send(tx, &Request::Batch(parts[1..].to_vec()))
        .unwrap();
    for of in [batch, running] {
        client.send(0, &Request::Cancel { of }).unwrap();
    }
    assert_eq!(code(client.rows(running)), (Code::Cancelled, false));
    let failed = failure(client.rows(batch));
    assert_eq!(
        (failed.code, failed.detail("part")),
        (Code::Cancelled, Some("0"))
    );
    let rows = client.execute(tx, Execute::new(COUNT)).unwrap();
    assert_eq!(one(&rows), Value::Integer(200));
    client.commit(tx).unwrap();
    // Cancelled as its last statement ends: found before the commit, or too late for it.
    let mut outcomes = [0, 0];
    for delay in 0..20 {
        let tx = client.begin("shop").unwrap();
        let update = Part::Execute(Execute::new("UPDATE t SET n = n + 1"));
        let parts = vec![update, parts[3].clone()];
        let batch = client.send(tx, &Request::Batch(parts)).unwrap();
        thread::sleep(Duration::from_micros(500 * delay));
        client.send(0, &Request::Cancel { of: batch }).unwrap();
        let before = served.value("SELECT sum(n) FROM t");
        match client.answers(batch).unwrap().1 {
            None => outcomes[0] += 1,
            Some(failed) => {
                assert_eq!(failed.code, Code::Cancelled);
                if !failed.ended {
                    client.rollback(tx).unwrap();
                }
                assert_eq!(served.value("SELECT sum(n) FROM t"), before);
                outcomes[1] += 1;
            }
        }
    }
    println!("committed, cancelled: {outcomes:?}");
    let updates = Value::Integer(outcomes[0] * 200);
    assert_eq!(served.value("SELECT sum(n) FROM t"), updates);
}

#[test]
fn a_statement_that_takes_too_much_memory_is_stopped() {
    let mut config = config();
    config.limits.memory = 100_000;
    let served = serve_with("memory", config, ROWS);
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let sort = "SELECT a.id FROM t a, t b ORDER BY a.n, b.id";
    let stopped = client.execute(tx, Execute::new(sort));
    assert_eq!(code(stopped), (Code::TooMuchMemory, false));
    let rows = client.execute(tx, Execute::new(COUNT)).unwrap();
    assert_eq!(one(&rows), Value::Integer(200));
}

/// A connection lost in a statement, in a batch and with nothing running: its transactions end.
#[test]
fn a_lost_connection_stops_its_statements() {
    let served = served("lost");
    for running in [None, Some(false), Some(true)] {
        let mut client = served.client();
        let tx = client.begin("shop").unwrap();
        let idle = client.begin("shop").unwrap();
        let insert = Execute::new("INSERT INTO t VALUES (1000, 0)");
        client.execute(idle, insert).unwrap();
        match running {
            None => {}
            Some(false) => drop(client.send(tx, &Request::Execute(endless())).unwrap()),
            Some(true) => {
                let batch = Request::Batch(vec![Part::Execute(endless())]);
                client.send(tx, &batch).unwrap();
            }
        }
        assert!(served.transactions() >= 2);
        thread::sleep(Duration::from_millis(100));
        drop(client);
        until("its transactions end", || served.transactions() == 0);
    }
    assert_eq!(served.value(COUNT), Value::Integer(200));
}

/// A write stopped among its edits ends its transaction, and the two requests that wait for it are
/// told that there is none. One stopped before them does not. Where it is stopped is the clock's to
/// say, so it is tried at each part of its time until both have been seen.
#[test]
fn a_write_stopped_part_way_ends_its_transaction() {
    let served = serve_with("write", config(), 6_000);
    let mut client = served.client();
    let update = Request::Execute(Execute::new("UPDATE t SET id = id + 1, n = n + 1"));
    let tx = client.begin("shop").unwrap();
    let start = Instant::now();
    let whole = client.send(tx, &update).unwrap();
    assert_eq!(client.rows(whole).unwrap().changed, 6_000);
    let whole = start.elapsed();
    client.rollback(tx).unwrap();
    let (mut over, mut open) = (0, 0);
    for step in (0..60).cycle().step_by(7).take(60) {
        if over > 0 && open > 0 {
            return;
        }
        let tx = client.begin("shop").unwrap();
        let write = client.send(tx, &update).unwrap();
        let count = client
            .send(tx, &Request::Execute(Execute::new(COUNT)))
            .unwrap();
        let unless_failed = false;
        let commit = client.send(tx, &Request::Commit { unless_failed }).unwrap();
        thread::sleep(whole.mul_f64(f64::from(step) / 60.0));
        client.send(0, &Request::Cancel { of: write }).unwrap();
        match client.answers(write).unwrap().1 {
            // It finished first.
            None => drop((client.rows(count).unwrap(), client.wait(commit).unwrap())),
            Some(failed) => {
                assert_eq!(failed.code, Code::Cancelled);
                let (count, commit) = (client.rows(count), client.wait(commit));
                match failed.ended {
                    true => {
                        over += 1;
                        assert_eq!(code(count), (Code::NoTransaction, false));
                        assert_eq!(code(commit), (Code::NoTransaction, false));
                    }
                    false => {
                        open += 1;
                        assert_eq!(one(&count.unwrap()), Value::Integer(6_000));
                        commit.unwrap();
                    }
                }
            }
        }
    }
    panic!("in 60 tries, {over} were ended and {open} were not");
}
