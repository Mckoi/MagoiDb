//! Large values, sent and read in parts.

use std::io::Read;
use std::time::Duration;

use super::support::{Served, code, config, failure, one, serve, serve_with, system, until};
use crate::client::{Client, Rows};
use crate::protocol::{Answer, Code, Execute, Part, Request, Value};
use crate::uploads::Uploads;

/// Bytes that show a piece lost, sent twice or out of its place, `len` of them.
struct Pattern {
    at: u64,
    len: u64,
}

fn pattern(len: u64) -> Pattern {
    Pattern { at: 0, len }
}

fn byte(at: u64) -> u8 {
    (at ^ (at >> 8) ^ (at >> 16)) as u8
}

impl Read for Pattern {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let len = (into.len() as u64).min(self.len - self.at) as usize;
        for slot in &mut into[..len] {
            *slot = byte(self.at);
            self.at += 1;
        }
        Ok(len)
    }
}

/// A server with a table `files` beside `t`, and a client of it.
fn files(served: &Served) -> Client {
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let table = "CREATE TABLE files (id INTEGER PRIMARY KEY, data BLOB, tag BLOB)";
    client.execute(tx, Execute::new(table)).unwrap();
    client.commit(tx).unwrap();
    client
}

fn insert(id: i64, data: Value) -> Execute {
    Execute::new("INSERT INTO files (id, data) VALUES (?, ?)").with([Value::Integer(id), data])
}

/// The query's rows, large values by reference.
fn refer(client: &mut Client, tx: u32, sql: &str) -> Rows {
    let select = Execute {
        references: true,
        ..Execute::new(sql)
    };
    client.execute(tx, select).unwrap()
}

fn reference(value: &Value) -> (u64, u64) {
    match value {
        Value::Reference { id, len } => (*id, *len),
        value => panic!("no reference: {value:?}"),
    }
}

/// A large value read back in parts, each byte compared.
fn assert_whole(client: &mut Client, tx: u32, value: &Value, len: u64) {
    let (id, there) = reference(value);
    assert_eq!(there, len);
    let mut at = 0;
    while at < len {
        let piece = client.read(tx, id, at, 1 << 20).unwrap();
        assert!(!piece.is_empty());
        for (i, b) in piece.iter().enumerate() {
            assert_eq!(*b, byte(at + i as u64), "at {}", at + i as u64);
        }
        at += piece.len() as u64;
    }
    assert_eq!(at, len);
}

/// Two uploads at once on one connection, their pieces interleaved, beside a transaction that
/// commits; each in two rows, and read back.
#[test]
fn two_uploads_run_beside_a_transaction() {
    const LEN: u64 = 6 << 20;
    let served = serve("uploads");
    let mut client = files(&served);
    let begin = |client: &mut Client| {
        let database = "shop".into();
        client.send(0, &Request::Upload { database }).unwrap()
    };
    let numbers = [begin(&mut client), begin(&mut client)];
    let ahead = u64::from(client.welcome.ahead);
    let mut sources = [pattern(LEN), pattern(LEN)];
    let mut taken = [0; 2];
    let mut committed = 0;
    while sources[0].at < LEN || sources[1].at < LEN {
        for i in 0..2 {
            let mut piece = vec![0; 1 << 18];
            let len = sources[i].read(&mut piece).unwrap();
            if len == 0 {
                continue;
            }
            while sources[i].at > taken[i] + ahead {
                match client.answer_to(numbers[i]).unwrap() {
                    Answer::More { taken: now } => taken[i] = now,
                    answer => panic!("{answer:?}"),
                }
            }
            piece.truncate(len);
            client
                .send_as(numbers[i], 0, &Request::Data(piece))
                .unwrap();
        }
        let tx = client.begin("shop").unwrap();
        let update = Execute::new("UPDATE t SET n = n + 1 WHERE id = 1");
        client.execute(tx, update).unwrap();
        client.commit(tx).unwrap();
        committed += 1;
    }
    for number in numbers {
        client.send_as(number, 0, &Request::Finish).unwrap();
        let uploaded = client.wait(number).unwrap().pop();
        assert_eq!(uploaded, Some(Answer::Uploaded { len: LEN }));
    }
    assert!(committed >= 20);
    assert_eq!(
        served.value("SELECT n FROM t WHERE id = 1"),
        Value::Integer(committed)
    );
    // In one batch, as parameters of a transaction that has not begun yet.
    let begin = Part::Begin {
        database: "shop".into(),
    };
    let commit = Part::Commit {
        unless_failed: false,
    };
    let mut parts = vec![begin];
    for (id, number) in [(1, 0), (2, 1), (3, 0), (4, 1)] {
        parts.push(Part::Execute(insert(id, Value::Upload(numbers[number]))));
    }
    parts.push(commit);
    let tx = client.new_transaction();
    client.batch(tx, parts).unwrap();
    let tx = client.begin("shop").unwrap();
    let rows = refer(&mut client, tx, "SELECT data FROM files ORDER BY id");
    assert_eq!(rows.rows.len(), 4);
    for row in &rows.rows {
        assert_whole(&mut client, tx, &row[0], LEN);
    }
}

/// A transaction that conflicts stores the same upload again under another number; rolled back, it
/// leaves nothing; and the upload ends with its connection.
#[test]
fn an_upload_serves_any_transaction_of_its_connection() {
    let served = serve("upload_again");
    let mut client = files(&served);
    let tx = client.begin("shop").unwrap();
    client.execute(tx, insert(1, Value::Null)).unwrap();
    client.commit(tx).unwrap();
    let (number, len) = client.upload("shop", pattern(300_000)).unwrap();
    assert_eq!(len, 300_000);
    let store = |client: &mut Client| {
        let tx = client.begin("shop").unwrap();
        let update = Execute::new("UPDATE files SET data = ?").with([Value::Upload(number)]);
        client.execute(tx, update).unwrap();
        tx
    };
    let (first, second, dropped) = (store(&mut client), store(&mut client), store(&mut client));
    client.commit(first).unwrap();
    assert_eq!(code(client.commit(second)), (Code::Conflict, true));
    client.rollback(dropped).unwrap();
    let again = store(&mut client);
    client.commit(again).unwrap();
    let length = served.value("SELECT length(data) FROM files");
    assert_eq!(length, Value::Integer(300_000));
    // Let go of, and another connection's: no such upload.
    let mut other = served.client();
    let tx = other.begin("shop").unwrap();
    let stored = other.execute(tx, insert(2, Value::Upload(number)));
    assert_eq!(code(stored), (Code::NoSuch, false));
    let discard = Request::Discard { of: number };
    assert_eq!(client.ask(0, &discard).unwrap(), Answer::Ok);
    assert_eq!(code(client.ask(0, &discard)), (Code::NoSuch, false));
    let tx = client.begin("shop").unwrap();
    let stored = client.execute(tx, insert(2, Value::Upload(number)));
    assert_eq!(code(stored), (Code::NoSuch, false));
}

#[test]
fn an_upload_is_refused_where_it_cannot_be_stored() {
    let served = serve("upload_refused");
    let mut client = files(&served);
    let tx = client.begin("shop").unwrap();
    client
        .execute(tx, Execute::new("CREATE INDEX by_tag ON files (tag)"))
        .unwrap();
    client.commit(tx).unwrap();
    let name = "other".into();
    client.ask(0, &Request::CreateDatabase { name }).unwrap();
    let (here, _) = client.upload("shop", pattern(5_000)).unwrap();
    let (there, _) = client.upload("other", pattern(5_000)).unwrap();
    let tx = client.begin("shop").unwrap();
    let run = |client: &mut Client, sql: &str, upload| {
        failure(client.execute(tx, Execute::new(sql).with([Value::Upload(upload)])))
    };
    let tag = "INSERT INTO files (id, tag) VALUES (1, ?)";
    let refused = run(&mut client, tag, here);
    assert_eq!(
        (refused.code, refused.detail("column")),
        (Code::BadUpload, Some("tag"))
    );
    let data = "INSERT INTO files (id, data) VALUES (1, ?)";
    assert_eq!(run(&mut client, data, there).code, Code::BadUpload);
    let read = run(&mut client, "SELECT length(?) FROM files", here);
    assert_eq!((read.code, read.span), (Code::Invalid, Some((14, 15))));
    let typed = "INSERT INTO files (id) VALUES (?)";
    assert_eq!(run(&mut client, typed, here).code, Code::Type);
    let number = client.requests_sent() + 1;
    assert_eq!(
        code(client.upload("nosuch", pattern(5))),
        (Code::NoDatabase, false)
    );
    // Its number is free again.
    client.send_as(number, 0, &Request::Ping).unwrap();
    client.wait(number).unwrap();
    client.commit(tx).unwrap();
}

/// The bytes sent past what `More` allows close the connection, and one dropped part way leaves
/// nothing running.
#[test]
fn a_client_sends_no_further_ahead_than_it_may() {
    let mut config = config();
    config.limits.ahead = 100_000;
    let served = serve_with("ahead", config, 1);
    let mut client = served.client();
    assert_eq!(client.welcome.ahead, 100_000);
    let begin = |client: &mut Client, database: &str| {
        let database = database.into();
        client.send(0, &Request::Upload { database }).unwrap()
    };
    // Exactly as far is well.
    let number = begin(&mut client, "shop");
    let data = |len| Request::Data(vec![7; len]);
    client.send_as(number, 0, &data(100_000)).unwrap();
    assert_eq!(
        client.answer_to(number).unwrap(),
        Answer::More { taken: 100_000 }
    );
    client.send_as(number, 0, &data(100_000)).unwrap();
    client.send_as(number, 0, &Request::Finish).unwrap();
    client.wait(number).unwrap();
    let number = begin(&mut client, "shop");
    client.send_as(number, 0, &data(100_001)).unwrap();
    assert_eq!(client.goodbye().unwrap().code, Code::TooFarAhead);

    let mut client = served.client();
    let number = begin(&mut client, "shop");
    client.send_as(number, 0, &data(100_000)).unwrap();
    client.answer_to(number).unwrap();
    assert_eq!(served.transactions(), 1);
    drop(client);
    until("the upload ends", || served.transactions() == 0);

    // After a failure the client's next pieces are passed over, as it does not know yet.
    let mut client = served.client();
    let number = begin(&mut client, "nosuch");
    client.send_as(number, 0, &data(50_000)).unwrap();
    assert_eq!(code(client.wait(number)), (Code::NoDatabase, false));
    for _ in 0..5 {
        client.send_as(number, 0, &data(50_000)).unwrap();
    }
    client.send_as(number, 0, &Request::Finish).unwrap();
    client.ask(0, &Request::Ping).unwrap();
    // `Data` of nothing.
    client.send_as(9_999, 0, &data(1)).unwrap();
    assert_eq!(client.goodbye().unwrap().code, Code::Unexpected);
}

#[test]
fn uploads_have_limits() {
    let mut config = config();
    config.limits.uploads = 2;
    config.limits.upload = 1_000;
    config.limits.transactions = 3;
    let served = serve_with("upload_limits", config, 1);
    until("the setup's transactions end", || {
        served.transactions() == 0
    });
    let mut client = served.client();
    let begin = || Request::Upload {
        database: "shop".into(),
    };
    let running = [(); 2].map(|()| client.send(0, &begin()).unwrap());
    let third = failure(client.ask(0, &begin()));
    assert_eq!((third.code, third.retry), (Code::TooManyUploads, true));
    // Each counts among the server's transactions.
    let mut other = served.client();
    other.begin("shop").unwrap();
    assert_eq!(
        code(other.ask(0, &begin())),
        (Code::TooManyTransactions, false)
    );
    // Let go of while it runs: the upload's own request is answered too.
    let of = running[0];
    client.ask(0, &Request::Discard { of }).unwrap();
    assert_eq!(code(client.wait(of)), (Code::Cancelled, false));
    client
        .send_as(running[1], 0, &Request::Data(vec![0; 1_001]))
        .unwrap();
    assert_eq!(code(client.wait(running[1])), (Code::UploadTooLong, false));
    assert_eq!(client.upload("shop", pattern(1_000)).unwrap().1, 1_000);
    // Of nothing at all, it is the empty value.
    let (empty, _) = client.upload("shop", pattern(0)).unwrap();
    let mut client = {
        let tx = client.begin("shop").unwrap();
        let table = "CREATE TABLE b (data BLOB)";
        client.execute(tx, Execute::new(table)).unwrap();
        let insert = Execute::new("INSERT INTO b VALUES (?)").with([Value::Upload(empty)]);
        client.execute(tx, insert).unwrap();
        client.commit(tx).unwrap();
        client
    };
    let tx = client.begin("shop").unwrap();
    let rows = client
        .execute(tx, Execute::new("SELECT data FROM b"))
        .unwrap();
    assert_eq!(one(&rows), Value::Blob(Vec::new()));
}

/// A client sends the first pieces with the `Upload`, before it can know that it is refused.
#[test]
fn an_upload_refused_leaves_its_connection_open() {
    let mut config = config();
    config.limits.uploads = 1;
    let served = serve_with("upload_past_limit", config, 1);
    let mut client = served.client();
    let database = "shop".into();
    let of = client.send(0, &Request::Upload { database }).unwrap();
    let refused = failure(client.upload("shop", pattern(1_000)));
    assert_eq!((refused.code, refused.retry), (Code::TooManyUploads, true));
    client.ask(0, &Request::Ping).unwrap();
    client.ask(0, &Request::Discard { of }).unwrap();
    assert_eq!(code(client.wait(of)), (Code::Cancelled, false));
    client.upload("shop", pattern(1_000)).unwrap();
}

/// Late pieces are passed over for the uploads that failed last, and no more are remembered than
/// twice as many.
#[test]
fn a_connection_remembers_so_many_failed_uploads() {
    let uploads = Uploads::default();
    for number in 1..=10_000 {
        uploads.failed(number);
    }
    let known = |number| uploads.data(number, vec![1], 1).is_ok();
    assert!((9_001..=10_000).all(known));
    assert!(!(1..=8_000).any(known));
}

/// Let go of at any moment of its end, an upload is gone once both are answered.
#[test]
fn an_upload_is_let_go_of_as_it_ends() {
    let served = serve("upload_discarded");
    let mut client = served.client();
    for i in 0..40 {
        let database = "shop".into();
        let of = client.send(0, &Request::Upload { database }).unwrap();
        client
            .send_as(of, 0, &Request::Data(vec![7; 400_000]))
            .unwrap();
        client.send_as(of, 0, &Request::Finish).unwrap();
        std::thread::sleep(Duration::from_micros(i * 100));
        client.ask(0, &Request::Discard { of }).unwrap();
        client.answers(of).unwrap();
        // Its number is free.
        client.send_as(of, 0, &Request::Ping).unwrap();
        client.wait(of).unwrap();
    }
}

/// The rows left are let go of, and the references given before stay good.
#[test]
fn a_fetch_cancelled_keeps_the_references_given() {
    let served = serve("fetch_cancelled");
    let mut client = files(&served);
    let tx = client.begin("shop").unwrap();
    for id in 0..300 {
        let blob = Value::Blob(vec![id as u8; 600]);
        client.execute(tx, insert(id, blob)).unwrap();
    }
    let select = Execute {
        references: true,
        window: 1,
        ..Execute::new("SELECT data, ? FROM files ORDER BY id")
    };
    let select = select.with([Value::text("x".repeat(100_000))]);
    let of = client.send(tx, &Request::Execute(select)).unwrap();
    let first = client.wait(of).unwrap();
    let [Answer::Columns(_), Answer::Rows(rows), Answer::Paused] = &first[..] else {
        panic!("{first:?}");
    };
    let (id, _) = reference(&rows[0][0]);
    // 30 MB that nobody reads.
    let fetch = client.send(tx, &Request::Fetch { of, window: 0 }).unwrap();
    client.answer_to(fetch).unwrap();
    client.send(0, &Request::Cancel { of: fetch }).unwrap();
    let (sent, stopped) = client.answers(fetch).unwrap();
    assert_eq!(stopped.map(|failure| failure.code), Some(Code::Cancelled));
    assert_eq!(client.read(tx, id, 0, 5).unwrap(), [0; 5]);
    let last = sent.iter().rev().find_map(|answer| match answer {
        Answer::Rows(rows) => Some(reference(&rows[rows.len() - 1][0]).0),
        _ => None,
    });
    let last = last.expect("some rows came");
    assert_eq!(client.read(tx, last, 0, 5).unwrap().len(), 5);
    // That of a row that was not sent was not kept.
    assert_eq!(code(client.read(tx, last + 1, 0, 5)), (Code::NoSuch, false));
    let again = client.ask(tx, &Request::Fetch { of, window: 0 });
    assert_eq!(code(again), (Code::NoSuch, false));
    client.ask(tx, &Request::Discard { of }).unwrap();
    assert_eq!(code(client.read(tx, id, 0, 5)), (Code::NoSuch, false));
}

/// A reference gives any part of its value, until the transaction writes the row, ends, or lets go
/// of it. A value too long to be loaded stops what would load it.
#[test]
fn a_reference_gives_parts_of_its_value() {
    let mut config = config();
    config.limits.loaded = 100_000;
    let served = serve_with("references", config, 1);
    let mut client = files(&served);
    let (number, _) = client.upload("shop", pattern(200_000)).unwrap();
    let tx = client.begin("shop").unwrap();
    for id in 1..=3 {
        client
            .execute(tx, insert(id, Value::Upload(number)))
            .unwrap();
    }
    client
        .execute(tx, insert(4, Value::Blob(vec![1, 2])))
        .unwrap();
    client.commit(tx).unwrap();

    let tx = client.begin("shop").unwrap();
    let rows = refer(&mut client, tx, "SELECT id, data FROM files ORDER BY id");
    assert_eq!(rows.rows[3][1], Value::Blob(vec![1, 2]));
    let ids: Vec<u64> = (rows.rows[..3].iter())
        .map(|row| reference(&row[1]).0)
        .collect();
    assert_whole(&mut client, tx, &rows.rows[0][1], 200_000);
    let part = client.read(tx, ids[1], 199_990, 100).unwrap();
    let expected: Vec<u8> = (199_990..200_000).map(byte).collect();
    assert_eq!(part, expected);
    assert_eq!(client.read(tx, ids[1], 200_000, 5).unwrap(), []);
    assert_eq!(client.read(tx, ids[1], u64::MAX, 5).unwrap(), []);
    assert_eq!(code(client.read(tx, 77, 0, 5)), (Code::NoSuch, false));

    for (sql, expected) in [
        ("SELECT data FROM files", Some(Code::ResultTooLong)),
        ("SELECT length(data) FROM files", Some(Code::ResultTooLong)),
        ("SELECT count(*) FROM files", None),
    ] {
        match expected {
            Some(expected) => {
                let refused = client.execute(tx, Execute::new(sql));
                assert_eq!(code(refused), (expected, false), "{sql}");
            }
            None => drop(client.execute(tx, Execute::new(sql)).unwrap()),
        }
    }
    // The row written, whatever of it: its own reference is refused, and no other.
    let update = Execute::new("UPDATE files SET tag = x'01' WHERE id = 1");
    client.execute(tx, update).unwrap();
    assert_eq!(code(client.read(tx, ids[0], 0, 5)), (Code::NoSuch, false));
    assert_eq!(client.read(tx, ids[1], 0, 5).unwrap().len(), 5);
    let of = (ids[1] >> 32) as u32;
    client.ask(tx, &Request::Discard { of }).unwrap();
    assert_eq!(code(client.read(tx, ids[1], 0, 5)), (Code::NoSuch, false));
    // Another transaction's is no reference of this one's.
    let rows = refer(&mut client, tx, "SELECT data FROM files WHERE id = 2");
    let other = client.begin("shop").unwrap();
    let id = reference(&rows.rows[0][0]).0;
    assert_eq!(code(client.read(other, id, 0, 5)), (Code::NoSuch, false));
    client.rollback(tx).unwrap();
    assert_eq!(
        code(client.read(tx, id, 0, 5)),
        (Code::NoTransaction, false)
    );
}

/// An upload grows too old while a transaction that stored it is open: the commit is
/// refused, and worth another attempt. In that attempt the statement is refused, the
/// transaction goes on without it, and the bytes uploaded again are stored.
#[test]
fn an_upload_that_is_too_old_has_to_be_sent_again() {
    let dir = serve("uploads_expired").stop();
    let mut system = system();
    let second = Duration::from_secs(1);
    system.lookup.max_open_age = second;
    system.reclaim.unfinished_for = second;
    system.reclaim.sweep_every = second / 4;
    let served = Served::again(dir, system, config());
    let mut client = files(&served);
    let (old, _) = client.upload("shop", &mut pattern(100_000)).unwrap();
    let tx = client.begin("shop").unwrap();
    client.execute(tx, insert(1, Value::Upload(old))).unwrap();

    // Once a transaction begun now is refused the upload, the first one's commit is too old.
    let mut refused = None;
    until("the upload is too old", || {
        let tx = client.begin("shop").unwrap();
        let result = client.execute(tx, insert(2, Value::Upload(old)));
        client.rollback(tx).unwrap();
        refused = result.is_err().then(|| failure(result));
        refused.is_some()
    });
    let refused = refused.expect("a failure");
    assert_eq!(refused.code, Code::UploadExpired);
    assert!(!refused.retry && !refused.ended, "{refused}");
    let late = failure(client.commit(tx));
    assert_eq!(late.code, Code::Expired);
    assert!(late.retry && late.ended, "{late}");

    let tx = client.begin("shop").unwrap();
    let again = client.execute(tx, insert(1, Value::Upload(old)));
    assert_eq!(failure(again).code, Code::UploadExpired);
    let (new, _) = client.upload("shop", &mut pattern(100_000)).unwrap();
    client.execute(tx, insert(1, Value::Upload(new))).unwrap();
    client.commit(tx).unwrap();
    let count = served.value("SELECT count(*) FROM files WHERE length(data) = 100000");
    assert_eq!(count, Value::Integer(1));
}
