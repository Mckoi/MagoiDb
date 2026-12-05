//! What `stream.rs` rests on, measured by hand on each system the server runs on
//! (`docs/sql-server-plan.md`, section 15):
//!
//! ```text
//! cargo test --release --test sockets -- --ignored --nocapture --test-threads 1
//! ```

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

fn sockets() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let server = listener.accept().unwrap().0;
    for socket in [&server, &client] {
        socket.set_nodelay(true).unwrap();
    }
    (server, client)
}

fn waited(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

#[test]
#[ignore = "a measurement, up to 120 s on Windows"]
fn a_blocked_read_whose_socket_is_shut_down() {
    let (server, _client) = sockets();
    let mut reading = server.try_clone().unwrap();
    let start = Instant::now();
    let reader = thread::spawn(move || (reading.read(&mut [0]), start.elapsed()));
    thread::sleep(Duration::from_millis(200));
    server.shutdown(Shutdown::Both).unwrap();
    println!(
        "a blocked read, shut down after 200 ms: {:?}",
        reader.join()
    );
}

/// A message of 8 bytes every 2 ms or so for `for_`, read with a 5 ms timeout, `peek` first or
/// not: how many were read and how the reads that gave none ended.
fn timed_reads(peek: bool, for_: Duration) -> String {
    let (mut server, mut client) = sockets();
    server
        .set_read_timeout(Some(Duration::from_millis(5)))
        .unwrap();
    let start = Instant::now();
    let sender = thread::spawn(move || {
        let mut n = 0u64;
        while start.elapsed() < for_ {
            client.write_all(&n.to_le_bytes()).unwrap();
            n += 1;
            thread::sleep(Duration::from_millis(1 + n % 8));
        }
        n
    });
    let (mut got, mut waits, mut pending) = (0u64, 0u64, Vec::new());
    let end = loop {
        if peek {
            match server.peek(&mut [0]) {
                Ok(_) => {}
                Err(err) if waited(err.kind()) => {
                    waits += 1;
                    continue;
                }
                Err(err) => break format!("peek failed: {err}"),
            }
        }
        let mut buf = [0; 64];
        match server.read(&mut buf) {
            Ok(0) => break "ended".to_string(),
            Ok(n) => pending.extend_from_slice(&buf[..n]),
            Err(err) if waited(err.kind()) => waits += 1,
            Err(err) => break format!("read failed: {err}"),
        }
        while pending.len() >= 8 {
            let n = u64::from_le_bytes(pending[..8].try_into().unwrap());
            assert_eq!(n, got, "a message lost");
            got += 1;
            pending.drain(..8);
        }
    };
    drop(server);
    let sent = match sender.join() {
        Ok(n) => n.to_string(),
        Err(_) => "(the sender's socket was closed)".to_string(),
    };
    format!("{got} of {sent} messages, {waits} timeouts, {end}")
}

#[test]
#[ignore = "a measurement, a minute and a half"]
fn reads_with_a_timeout() {
    for _ in 0..2 {
        println!("read: {}", timed_reads(false, Duration::from_secs(20)));
        println!("peek: {}", timed_reads(true, Duration::from_secs(20)));
    }
}

#[test]
#[ignore = "a measurement"]
fn a_write_to_a_client_that_never_reads() {
    let (mut server, _client) = sockets();
    server
        .set_write_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let start = Instant::now();
    let err = loop {
        if let Err(err) = server.write_all(&[7; 1 << 16]) {
            break err;
        }
    };
    println!("ended after {:?}: {err}", start.elapsed());
}

#[test]
#[ignore = "a measurement"]
fn a_round_trip() {
    let (mut server, mut client) = sockets();
    let echo = thread::spawn(move || {
        let mut buf = [0; 100];
        while server.read_exact(&mut buf).is_ok() {
            server.write_all(&buf).unwrap();
        }
    });
    let mut buf = [0; 100];
    let mut times: Vec<Duration> = (0..20_000)
        .map(|_| {
            let start = Instant::now();
            client.write_all(&buf).unwrap();
            client.read_exact(&mut buf).unwrap();
            start.elapsed()
        })
        .collect();
    times.sort();
    println!("a round trip of 100 bytes: {:?}", times[times.len() / 2]);
    drop(client);
    echo.join().unwrap();
}
