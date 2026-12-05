//! How connections, transactions and the server end, and each limit that ends one.

use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use super::support::{
    Served, code, config, endless, failure, one, serve, serve_with, system, until,
};
use crate::client::{Client, Error};
use crate::protocol::{Answer, Code, Execute, Request, Value};

const COMMIT: Request = Request::Commit {
    unless_failed: false,
};

fn update() -> Execute {
    Execute::new("UPDATE t SET n = n + 1 WHERE id = 1")
}

const N: &str = "SELECT n FROM t WHERE id = 1";

/// A connection lost while its transaction commits: a commit that has started runs to its end, though
/// no one waits for its answer, and one that has not is rolled back, all of it. When it starts is the
/// clock's to say, so it is tried, well within the time a commit takes, until it has been seen.
#[test]
fn a_commit_that_has_started_outlives_its_connection() {
    let served = serve_with("lost_commit", config(), 3_000);
    let write = |client: &mut Client| {
        let tx = client.begin("shop").unwrap();
        let all = Execute::new("UPDATE t SET n = n + 1");
        client.execute(tx, all).unwrap();
        tx
    };
    let mut client = served.client();
    let tx = write(&mut client);
    let start = Instant::now();
    client.commit(tx).unwrap();
    let whole = start.elapsed();
    for n in 0..200 {
        let mut client = served.client();
        let tx = write(&mut client);
        client.send(tx, &COMMIT).unwrap();
        // Taken in, at the least: the answer to the next one is the reader's own.
        client.ask(0, &Request::Ping).unwrap();
        thread::sleep(whole.mul_f64(f64::from(n % 5) / 10.0));
        drop(client);
        until("its transaction ends", || served.transactions() == 0);
        let sum = served.value("SELECT sum(n) FROM t");
        if sum != Value::Integer(3_000) {
            assert_eq!(sum, Value::Integer(6_000));
            return;
        }
    }
    panic!("no commit was under way in 200 tries of {whole:?} each");
}

#[test]
fn a_transaction_with_no_request_is_ended() {
    let mut config = config();
    config.limits.idle_transaction = Duration::from_millis(400);
    let served = serve_with("idle_transaction", config, 5);
    let mut client = served.client();
    let (idle, busy) = (client.begin("shop").unwrap(), client.begin("shop").unwrap());
    client.execute(idle, update()).unwrap();
    let start = Instant::now();
    while !client.ended.contains_key(&idle) {
        client.execute(busy, Execute::new(N)).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(start.elapsed() < Duration::from_secs(10));
    }
    let ended = &client.ended[&idle];
    assert_eq!((ended.code, ended.ended), (Code::Idle, true));
    assert_eq!(
        code(client.ask(idle, &COMMIT)),
        (Code::NoTransaction, false)
    );
    client.commit(busy).unwrap();
    assert_eq!(served.value(N), Value::Integer(0));
}

#[test]
fn a_connection_with_no_frame_and_nothing_running_is_closed() {
    let mut config = config();
    config.limits.idle_connection = Duration::from_millis(600);
    let served = serve_with("idle_connection", config, 200);
    // One that runs a statement for longer than that is not idle.
    let mut busy = served.client();
    let tx = busy.begin("shop").unwrap();
    let slow = Execute {
        timeout_ms: 1_500,
        ..endless()
    };
    let running = busy.send(tx, &Request::Execute(slow)).unwrap();
    let mut idle = served.client();
    assert_eq!(idle.goodbye().unwrap().code, Code::Idle);
    assert_eq!(code(busy.rows(running)), (Code::TimedOut, false));
    busy.commit(tx).unwrap();
}

#[test]
fn a_client_that_does_not_log_in_is_closed() {
    let mut config = config();
    config.limits.login = Duration::from_millis(700);
    let served = serve_with("login_time", config, 1);
    let start = Instant::now();
    assert_eq!(served.connect().goodbye().unwrap().code, Code::Idle);
    assert!(start.elapsed() >= Duration::from_millis(700));
    // One that says nothing at all, too.
    let silent = TcpStream::connect(served.server().address()).unwrap();
    until("the silent one is gone", || served.connections() == 0);
    drop(silent);
}

#[test]
fn a_server_takes_so_many_connections() {
    let mut config = config();
    config.limits.connections = 2;
    let served = serve_with("connections", config, 1);
    until("the setup's connection ends", || served.connections() == 0);
    let (first, _second) = (served.client(), served.client());
    let refused = Client::connect(served.server().address(), None).map(|_| ());
    match refused {
        Err(Error::Closed(failure)) => assert_eq!(failure.code, Code::TooManyConnections),
        other => panic!("{other:?}"),
    }
    drop(first);
    until("there is room again", || served.connections() == 1);
    served.client();
}

/// A client that reads nothing of a long result: its connection ends once a write has waited, and
/// holds up no one meanwhile.
#[test]
fn a_client_that_never_reads_is_closed() {
    let mut config = config();
    config.limits.write = Duration::from_millis(500);
    let served = serve_with("never_reads", config, 5);
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let long = Execute::new("SELECT ?1, ?1, ?1, ?1 FROM t");
    let long = long.with([Value::text("x".repeat(1 << 20))]);
    client.send(tx, &Request::Execute(long)).unwrap();
    assert_eq!(served.value(N), Value::Integer(0));
    until("its transaction ends", || served.transactions() == 0);
    until("its connection ends", || served.connections() == 0);
    drop(client);
}

/// One that asks and asks, and reads no answer: the answers the reader's thread gives do not wait,
/// and past some MiB of them the connection is closed.
#[test]
fn a_client_that_asks_and_never_reads_is_closed() {
    let mut config = config();
    config.limits.write = Duration::from_millis(500);
    let served = serve_with("never_reads_answers", config, 1);
    let mut client = served.client();
    // Many to a write: a packet for each makes TCP itself stall for a minute, now and then.
    let many = vec![Request::Ping; 1_000];
    let sent = (0..4_000).find(|_| client.send_all(0, &many).is_err());
    assert!(sent.is_some(), "4 million answers were kept");
    until("its connection ends", || served.connections() == 0);
}

#[test]
fn a_panic_ends_its_transaction_alone() {
    let served = serve("panic");
    let mut client = served.client();
    let (broken, other) = (client.begin("shop").unwrap(), client.begin("shop").unwrap());
    client.execute(broken, update()).unwrap();
    let panics = Execute::new(crate::worker::PANICS);
    assert_eq!(code(client.execute(broken, panics)), (Code::Internal, true));
    assert_eq!(
        code(client.ask(broken, &COMMIT)),
        (Code::NoTransaction, false)
    );
    client.execute(other, update()).unwrap();
    client.commit(other).unwrap();
    assert_eq!(served.value(N), Value::Integer(1));
    until("every transaction ends", || served.transactions() == 0);
}

/// Stopped while one transaction waits, one runs a statement and one is yet to commit: the last
/// has the time to, no other begins, and what is left is stopped.
#[test]
fn a_server_stops_with_work_open() {
    let mut config = config();
    config.limits.stop = Duration::from_millis(1_500);
    let served = serve_with("stop", config, 200);
    let (mut client, mut admin) = (served.client(), served.client());
    let transactions = [(); 3].map(|()| client.begin("shop").unwrap());
    let [waiting, running, committing] = transactions;
    client.execute(committing, update()).unwrap();
    client.execute(waiting, update()).unwrap();
    let statement = client.send(running, &Request::Execute(endless())).unwrap();
    let after = client
        .send(running, &Request::Execute(Execute::new(N)))
        .unwrap();
    let start = Instant::now();
    assert_eq!(admin.ask(0, &Request::Stop).unwrap(), Answer::Ok);
    let stopping = thread::spawn(move || served.wait());
    until("no other begins", || match client.begin("shop") {
        Err(Error::Failed(refused)) => refused.code == Code::Closing,
        begun => {
            client.rollback(begun.unwrap()).unwrap();
            false
        }
    });
    client.commit(committing).unwrap();
    let stopped = failure(client.rows(statement));
    assert_eq!(stopped.code, Code::Closing);
    assert!(start.elapsed() >= Duration::from_millis(1_400));
    assert_eq!(code(client.rows(after)), (Code::Closing, true));
    for client in [&mut client, &mut admin] {
        assert_eq!(client.goodbye().unwrap().code, Code::Closing);
    }
    let dir = stopping.join().unwrap();
    let served = Served::again(dir, system(), super::support::config());
    // The one that committed, and nothing of the one that waited.
    assert_eq!(served.value(N), Value::Integer(1));
}

/// A server dropped ends at once: no commit that was acknowledged is lost, and nothing is left
/// running in its system, which can be opened again.
#[test]
fn a_server_dropped_lets_go_of_its_system() {
    let served = serve("dropped");
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    client.execute(tx, update()).unwrap();
    client.commit(tx).unwrap();
    let tx = client.begin("shop").unwrap();
    client.execute(tx, update()).unwrap();
    let dir = served.drop_server();
    assert_eq!(client.goodbye().unwrap().code, Code::Closing);
    let served = Served::again(dir, system(), config());
    let mut client = served.client();
    let tx = client.begin("shop").unwrap();
    let rows = client.execute(tx, Execute::new(N)).unwrap();
    assert_eq!(one(&rows), Value::Integer(1));
}
