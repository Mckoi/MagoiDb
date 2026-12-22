//! Several transactions on one connection, their requests interleaved, and results sent in parts.

use std::time::{Duration, Instant};

use super::support::{code, endless, failure, one, serve, serve_with};
use crate::client::Client;
use crate::protocol::{Answer, Code, Execute, HEADER, MAX_FRAME, ROWS_FRAME, Request, Value};

fn begin(client: &mut Client) -> u32 {
    client.begin("shop").unwrap()
}

#[test]
fn a_transaction_is_begun_written_committed_and_seen() {
    let served = serve("first");
    let mut client = served.client();
    let tx = begin(&mut client);
    let insert = Execute {
        named: vec![(":n".into(), Value::Integer(7))],
        ..Execute::new("INSERT INTO t VALUES (?, :n)")
    };
    let rows = client.execute(tx, insert.with([Value::Integer(11)]));
    assert_eq!(rows.unwrap().changed, 1);
    // Its own, until it commits.
    assert_eq!(served.value("SELECT count(*) FROM t"), Value::Integer(10));
    client.commit(tx).unwrap();
    let mut other = served.client();
    let tx = begin(&mut other);
    let select = "SELECT id, n AS m, id = 11, n = 'x', 'é', x'00ff', NULL FROM t WHERE n = 7";
    let rows = other.execute(tx, Execute::new(select));
    let refused = failure(rows);
    assert_eq!(refused.code, Code::Type, "{refused}");
    assert_eq!(refused.detail("found"), Some("INTEGER, TEXT"));
    let select = select.replace("n = 'x'", "CAST(n AS REAL)");
    let rows = other.execute(tx, Execute::new(select)).unwrap();
    let names: Vec<&str> = rows.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names[..2], ["id", "m"]);
    let expected = [
        Value::Integer(11),
        Value::Integer(7),
        Value::Boolean(true),
        Value::Real(7.0),
        Value::text("é"),
        Value::Blob(vec![0, 255]),
        Value::Null,
    ];
    assert_eq!(rows.rows, [expected]);
    other.rollback(tx).unwrap();
    // Nothing runs in one that has ended.
    let late = other.execute(tx, Execute::new("SELECT id FROM t"));
    assert_eq!(code(late), (Code::NoTransaction, false));
}

/// A statement that never ends in one transaction, and another that commits meanwhile on the same
/// connection; then the first is cancelled, and can go on.
#[test]
fn one_transaction_commits_while_anothers_statement_runs() {
    let served = serve_with("beside", super::support::config(), 200);
    let mut client = served.client();
    let (slow, quick) = (begin(&mut client), begin(&mut client));
    let running = client.send(slow, &Request::Execute(endless())).unwrap();
    let update = Execute::new("UPDATE t SET n = 1 WHERE id = 1");
    assert_eq!(client.execute(quick, update).unwrap().changed, 1);
    client.commit(quick).unwrap();
    client.send(0, &Request::Cancel { of: running }).unwrap();
    assert_eq!(code(client.rows(running)), (Code::Cancelled, false));
    let rows = client.execute(slow, Execute::new("SELECT n FROM t WHERE id = 1"));
    assert_eq!(one(&rows.unwrap()), Value::Integer(0));
}

/// All of a transaction sent without waiting for an answer, which then come in order.
#[test]
fn requests_of_a_transaction_run_in_the_order_sent() {
    let served = serve("pipelined");
    let mut client = served.client();
    let tx = client.new_transaction();
    let begun = Request::Begin {
        database: "shop".into(),
    };
    let mut sent = vec![client.send(tx, &begun).unwrap()];
    for _ in 0..20 {
        let update = Execute::new("UPDATE t SET n = n * 2 + 1 WHERE id = 1");
        sent.push(client.send(tx, &Request::Execute(update)).unwrap());
    }
    let unless_failed = true;
    sent.push(client.send(tx, &Request::Commit { unless_failed }).unwrap());
    let answered: Vec<u32> = (0..sent.len())
        .map(|_| client.next_answer().unwrap().request)
        .collect();
    assert_eq!(answered, sent);
    let n = served.value("SELECT n FROM t WHERE id = 1");
    assert_eq!(n, Value::Integer((1 << 20) - 1));
}

/// A failed statement between two that work, then a `Commit` with the flag and without.
#[test]
fn a_commit_only_if_no_statement_failed() {
    let served = serve("unless_failed");
    let mut client = served.client();
    for (id, unless_failed) in [(21, false), (31, true)] {
        let tx = begin(&mut client);
        let insert = |id: i64| {
            let insert = Execute::new("INSERT INTO t VALUES (?, 0)").with([Value::Integer(id)]);
            Request::Execute(insert)
        };
        // The second has a key the table has.
        let sent: Vec<u32> = [id, 1, id + 1]
            .map(|id| client.send(tx, &insert(id)).unwrap())
            .into();
        let commit = client.send(tx, &Request::Commit { unless_failed }).unwrap();
        assert_eq!(client.rows(sent[0]).unwrap().changed, 1);
        let duplicate = failure(client.rows(sent[1]));
        assert_eq!((duplicate.code, duplicate.ended), (Code::Duplicate, false));
        assert!(duplicate.detail("index").is_some(), "{duplicate:?}");
        assert_eq!(client.rows(sent[2]).unwrap().changed, 1);
        let committed = client.wait(commit);
        let there = match unless_failed {
            false => {
                committed.unwrap();
                2
            }
            true => {
                assert_eq!(code(committed), (Code::StatementFailed, true));
                0
            }
        };
        let count = format!(
            "SELECT count(*) FROM t WHERE id >= {id} AND id < {}",
            id + 5
        );
        assert_eq!(served.value(&count), Value::Integer(there));
    }
}

/// Fills `t` with rows of about 1 KiB each: `rows` of them.
fn wide(client: &mut Client, table: &str, rows: usize) {
    let tx = begin(client);
    let create = format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, s TEXT NOT NULL)");
    client.execute(tx, Execute::new(create)).unwrap();
    for from in (0..rows).step_by(200) {
        let ids: Vec<String> = (from..rows.min(from + 200))
            .map(|id| format!("({id}, ?)"))
            .collect();
        let values = ids.iter().map(|_| Value::text("x".repeat(1_000)));
        let insert = format!("INSERT INTO {table} VALUES {}", ids.join(", "));
        client
            .execute(tx, Execute::new(insert).with(values))
            .unwrap();
    }
    client.commit(tx).unwrap();
}

/// Two results of a few MiB, sent side by side: frames of both come before either ends, though
/// the first is never taken further than its window.
#[test]
fn results_come_in_windows_and_hold_up_nothing() {
    let served = serve("windows");
    let mut client = served.client();
    wide(&mut client, "w", 3_000);
    let (first, second) = (begin(&mut client), begin(&mut client));
    let select = |window| Execute {
        window,
        ..Execute::new("SELECT id, s FROM w ORDER BY id")
    };
    let number = client
        .send(first, &Request::Execute(select(100_000)))
        .unwrap();
    let part = client.rows(number).unwrap();
    assert!(part.paused);
    let sent = part.rows.len();
    assert!(
        (95..110).contains(&sent),
        "{sent} rows of 1 KiB in 100,000 bytes"
    );
    // The other goes to its end meanwhile, in frames.
    let whole = client.send(second, &Request::Execute(select(0))).unwrap();
    let answers = client.wait(whole).unwrap();
    let frames = (answers.iter())
        .filter(|answer| matches!(answer, Answer::Rows(_)))
        .count();
    assert!(frames >= 3_000 * 1_000 / ROWS_FRAME, "{frames} frames");
    // The first goes on where it was, a row at the least each time, under its own number.
    let fetch = |window| Request::Fetch { of: number, window };
    let next = client.send(first, &fetch(1)).unwrap();
    let row = client.rows(next).unwrap();
    assert!(row.paused && row.columns.is_empty());
    let id = Value::Integer(sent as i64);
    assert_eq!((row.rows.len(), &row.rows[0][0]), (1, &id));
    let rest = client.send(first, &fetch(0)).unwrap();
    let rest = client.rows(rest).unwrap();
    assert_eq!((rest.paused, rest.rows.len()), (false, 3_000 - sent - 1));
    // It is whole, and gone; another is let go of.
    assert_eq!(code(client.ask(first, &fetch(0))), (Code::NoSuch, false));
    let number = client.send(first, &Request::Execute(select(1))).unwrap();
    assert!(client.rows(number).unwrap().paused);
    let discard = Request::Discard { of: number };
    assert_eq!(client.ask(first, &discard).unwrap(), Answer::Ok);
    assert_eq!(code(client.ask(first, &discard)), (Code::NoSuch, false));
}

/// A transaction may hold results of a number of bytes, those paused among them.
#[test]
fn results_have_a_limit_together() {
    let mut config = super::support::config();
    config.limits.results = 2 << 20;
    let served = serve_with("results", config, 1);
    let mut client = served.client();
    wide(&mut client, "w", 3_000);
    let tx = begin(&mut client);
    let select = |rows: u32| Execute {
        window: 1,
        ..Execute::new(format!("SELECT s FROM w LIMIT {rows}"))
    };
    let too_long = client.execute(tx, select(3_000));
    assert_eq!(code(too_long), (Code::ResultTooLong, false));
    let first = client.send(tx, &Request::Execute(select(1_500))).unwrap();
    assert!(client.rows(first).unwrap().paused);
    let second = client.execute(tx, select(1_500));
    assert_eq!(code(second), (Code::ResultTooLong, false));
    client.ask(tx, &Request::Discard { of: first }).unwrap();
    assert!(client.execute(tx, select(1_500)).unwrap().paused);
}

/// A row that no frame holds is refused, with the results' limit past a frame's length.
#[test]
fn a_row_longer_than_a_frame_is_refused() {
    let mut config = super::support::config();
    config.limits.results = 1 << 30;
    config.limits.memory = 1 << 30;
    let served = serve_with("long_row", config, 1);
    let mut client = served.client();
    let tx = begin(&mut client);
    let create = "CREATE TABLE b (id INTEGER PRIMARY KEY, data BLOB)";
    client.execute(tx, Execute::new(create)).unwrap();
    let half = Value::Blob(vec![7; MAX_FRAME / 2]);
    let insert = Execute::new("INSERT INTO b VALUES (1, ?)").with([half]);
    client.execute(tx, insert).unwrap();
    let start = Instant::now();
    let one = client
        .execute(tx, Execute::new("SELECT data FROM b"))
        .unwrap();
    assert_eq!(one.rows.len(), 1, "{:?}", start.elapsed());
    let twice = client.execute(tx, Execute::new("SELECT data, data FROM b"));
    assert_eq!(code(twice), (Code::ResultTooLong, false));
}

#[test]
fn a_connection_has_its_transactions_and_the_server_its_own() {
    let mut config = super::support::config();
    config.limits.transactions_each = 2;
    config.limits.transactions = 3;
    let served = serve_with("caps", config, 1);
    super::support::until("the setup's transactions end", || {
        served.transactions() == 0
    });
    let (mut a, mut b) = (served.client(), served.client());
    let first = begin(&mut a);
    begin(&mut a);
    let third = failure(a.begin("shop"));
    assert_eq!(third.code, Code::TooManyTransactions);
    assert!(third.ended && third.retry);
    let third = begin(&mut b);
    let fourth = failure(b.begin("shop"));
    assert_eq!(fourth.code, Code::TooManyTransactions);
    assert!(fourth.ended && fourth.retry);
    // The last answer of a transaction gives its place back first.
    for tx in [first, third] {
        a.rollback(tx).unwrap_or_else(|_| b.rollback(tx).unwrap());
        let next = begin(&mut a);
        a.commit(next).unwrap();
    }
}

#[test]
fn a_database_there_is_not_and_one_that_is_none() {
    let served = serve("databases");
    let mut client = served.client();
    for name in ["nosuch", "", "Shop"] {
        let refused = failure(client.begin(name));
        assert_eq!((refused.code, refused.ended), (Code::NoDatabase, true));
        assert_eq!(refused.detail("name"), Some(name));
    }
    let engine = &served.server().inner.engine;
    let caps = magoidb::engine::TreeCaps::DEFAULT;
    let named = magoidb::model::named::KIND;
    engine.create_partition("other", named, caps).unwrap();
    assert_eq!(code(client.begin("other")), (Code::NoDatabase, true));
    let create = |name: &str| Request::CreateDatabase { name: name.into() };
    let made = client.ask(0, &create("other"));
    assert_eq!(code(made), (Code::DatabaseExists, false));
    assert_eq!(client.ask(0, &create("new")).unwrap(), Answer::Ok);
    client.begin("new").unwrap();
}

/// A request's number that still waits, and a transaction's that does not rise: each closes the
/// connection, since no answer could say which of the two it meant.
#[test]
fn numbers_misused_close_the_connection() {
    let served = serve("numbers");
    let mut client = served.client();
    let tx = begin(&mut client);
    client
        .send_as(50, tx, &Request::Execute(endless()))
        .unwrap();
    client.send_as(50, tx, &Request::Ping).unwrap();
    assert_eq!(client.goodbye().unwrap().code, Code::Number);

    let mut client = served.client();
    let tx = begin(&mut client);
    client.commit(tx).unwrap();
    let database = || "shop".to_string();
    let begin = Request::Begin {
        database: database(),
    };
    client.send(tx, &begin).unwrap();
    assert_eq!(client.goodbye().unwrap().code, Code::Number);
    let mut client = served.client();
    client.send_as(0, 0, &Request::Ping).unwrap();
    assert_eq!(client.goodbye().unwrap().code, Code::Number);
    super::support::until("their transactions end", || served.transactions() == 0);
}

/// More requests than may wait: the first past them is refused, and `Cancel` gets through.
#[test]
fn a_transactions_queue_has_an_end_and_the_reader_never_waits() {
    let mut config = super::support::config();
    config.limits.requests = 5;
    let served = serve_with("queue", config, 200);
    let mut client = served.client();
    let tx = begin(&mut client);
    let running = client.send(tx, &Request::Execute(endless())).unwrap();
    // It is taken out of the queue when its turn comes: at once.
    std::thread::sleep(Duration::from_millis(200));
    let select = Request::Execute(Execute::new("SELECT count(*) FROM t"));
    let waiting: Vec<u32> = (0..6).map(|_| client.send(tx, &select).unwrap()).collect();
    assert_eq!(
        code(client.rows(waiting[5])),
        (Code::TooManyRequests, false)
    );
    client.ask(0, &Request::Ping).unwrap();
    client.send(0, &Request::Cancel { of: running }).unwrap();
    assert_eq!(code(client.rows(running)), (Code::Cancelled, false));
    for number in &waiting[..5] {
        assert_eq!(one(&client.rows(*number).unwrap()), Value::Integer(200));
    }
}

/// The bytes of requests waiting have a limit too: once they reach it the next is refused, one of no
/// bytes among them, and one longer than the limit is taken where nothing else waits.
#[test]
fn a_transactions_queue_has_an_end_in_bytes() {
    let mut config = super::support::config();
    config.limits.request_bytes = 1_000;
    let served = serve_with("queue_bytes", config, 200);
    let mut client = served.client();
    // A statement whose body has `bytes` in all, its text padded.
    let select = |bytes: usize| {
        let of = |pad: usize| {
            let sql = format!("SELECT count(*) FROM t{}", " ".repeat(pad));
            Request::Execute(Execute::new(sql))
        };
        let body = |request: &Request| request.encode(1, 1).len() - 4 - HEADER;
        let request = of(bytes - body(&of(0)));
        assert_eq!(body(&request), bytes);
        request
    };
    let tx = begin(&mut client);
    let running = client.send(tx, &Request::Execute(endless())).unwrap();
    // It is taken out of the queue when its turn comes: at once.
    std::thread::sleep(Duration::from_millis(200));
    // 999 bytes wait before the last, so it is taken, whatever its length.
    let waiting = [400, 599, 300].map(|bytes| client.send(tx, &select(bytes)).unwrap());
    let refused = client.send(tx, &select(100)).unwrap();
    assert_eq!(code(client.rows(refused)), (Code::TooManyRequests, false));
    assert_eq!(
        code(client.ask(tx, &Request::Rollback)),
        (Code::TooManyRequests, false)
    );
    client.send(0, &Request::Cancel { of: running }).unwrap();
    assert_eq!(code(client.rows(running)), (Code::Cancelled, false));
    for number in waiting {
        assert_eq!(one(&client.rows(number).unwrap()), Value::Integer(200));
    }
    // One alone, of just the limit and far past it: it is behind nothing.
    for bytes in [1_000, 5_000] {
        let running = client.send(tx, &Request::Execute(endless())).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let alone = client.send(tx, &select(bytes)).unwrap();
        let refused = client.ask(tx, &Request::Rollback);
        assert_eq!(code(refused), (Code::TooManyRequests, false), "{bytes}");
        client.send(0, &Request::Cancel { of: running }).unwrap();
        assert_eq!(code(client.rows(running)), (Code::Cancelled, false));
        assert_eq!(one(&client.rows(alone).unwrap()), Value::Integer(200));
    }
    client.rollback(tx).unwrap();
}
