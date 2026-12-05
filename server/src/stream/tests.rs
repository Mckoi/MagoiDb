//! Both kinds of connection, on real sockets.

use std::io::{ErrorKind, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::{Read, Reader, Side, Writer, split};
use crate::test_support::{client_tls, server_tls};

const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

fn sockets() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    (listener.accept().unwrap().0, client)
}

fn trusting(ca: &str) -> Side {
    Side::Client(client_tls(ca), "localhost".try_into().unwrap())
}

/// The two ends of a connection.
fn ends(tls: bool) -> ((Reader, Writer), (Reader, Writer)) {
    let (server, client) = sockets();
    let (server_side, client_side) = match tls {
        false => (Side::Plain, Side::Plain),
        true => (Side::Server(server_tls()), trusting("ca.pem")),
    };
    let server = thread::spawn(move || split(server, server_side, WRITE_TIMEOUT, || false));
    let client = split(client, client_side, WRITE_TIMEOUT, || false).unwrap();
    (server.join().unwrap().unwrap(), client)
}

/// Bytes that show a piece lost, sent twice or out of its place.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8).collect()
}

/// Reads until the other side ends.
fn read_all(reader: &mut Reader) -> Vec<u8> {
    let mut all = Vec::new();
    while reader.read(&mut all).unwrap() != Read::End {}
    all
}

/// Each end sends far more than the sockets and TLS buffer (64 KiB), and reads on another
/// thread meanwhile: a lock held across a write would stop both for good.
#[test]
fn data_goes_both_ways_at_once() {
    const LEN: usize = 32 << 20;
    for tls in [false, true] {
        let (server, client) = ends(tls);
        let (done, all_done) = mpsc::channel();
        let (mut senders, mut receivers) = (Vec::new(), Vec::new());
        for (mut reader, mut writer) in [server, client] {
            let (sent, received) = (done.clone(), done.clone());
            senders.push(thread::spawn(move || {
                for piece in pattern(LEN).chunks(100_000) {
                    writer.send(piece).unwrap();
                }
                writer.finish().unwrap();
                sent.send(()).unwrap();
                // Kept until the other end has read it all: dropping it ends both halves.
                writer
            }));
            receivers.push(thread::spawn(move || {
                assert!(read_all(&mut reader) == pattern(LEN), "tls: {tls}");
                received.send(()).unwrap();
            }));
        }
        for _ in 0..4 {
            all_done
                .recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|_| panic!("stopped for good, or failed (tls: {tls})"));
        }
        for thread in receivers {
            thread.join().unwrap();
        }
        for thread in senders {
            drop(thread.join().unwrap());
        }
    }
}

/// What a client sends right behind its handshake, in one piece with it, is not lost.
#[test]
fn bytes_behind_the_handshake_are_read() {
    let (mut server, mut client) = ends(true);
    client.1.send(b"at once").unwrap();
    client.1.finish().unwrap();
    assert_eq!(read_all(&mut server.0), b"at once");
}

#[test]
fn a_reader_with_nothing_to_read_is_idle_and_a_dropped_peer_ends_it() {
    for tls in [false, true] {
        let ((mut reader, _writer), client) = ends(tls);
        let mut bytes = Vec::new();
        let start = Instant::now();
        // A TLS client's tickets come first, and are nothing of the application's.
        while reader.read(&mut bytes).unwrap() == Read::Idle
            && start.elapsed() < Duration::from_millis(400)
        {}
        assert!(start.elapsed() >= Duration::from_millis(400));
        drop(client);
        let ended = match reader.read(&mut bytes) {
            Ok(read) => read == Read::End,
            Err(err) => err.kind() == ErrorKind::ConnectionReset,
        };
        assert!(ended, "tls: {tls}");
        assert!(bytes.is_empty());
    }
}

#[test]
fn a_certificate_the_client_does_not_trust_fails_both() {
    let (server, client) = sockets();
    let server = thread::spawn(move || {
        let side = Side::Server(server_tls());
        split(server, side, WRITE_TIMEOUT, || false).err()
    });
    let err = split(client, trusting("other-ca.pem"), WRITE_TIMEOUT, || false)
        .err()
        .unwrap();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("UnknownIssuer"), "{err}");
    let err = server.join().unwrap().unwrap();
    assert!(err.to_string().contains("UnknownCA"), "{err}");
}

#[test]
fn plain_text_to_a_tls_side_fails() {
    let (server, mut client) = sockets();
    client.write_all(b"\x20\0\0\0 plain text, not TLS").unwrap();
    let side = Side::Server(server_tls());
    let err = split(server, side, WRITE_TIMEOUT, || false).err().unwrap();
    assert_eq!(err.kind(), ErrorKind::InvalidData, "{err}");
}

#[test]
fn a_handshake_that_does_not_go_on_is_given_up() {
    let (server, _client) = sockets();
    let start = Instant::now();
    let side = Side::Server(server_tls());
    let err = split(server, side, WRITE_TIMEOUT, || {
        start.elapsed() >= Duration::from_millis(300)
    });
    assert_eq!(err.err().unwrap().kind(), ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_write_to_a_peer_that_never_reads_fails_in_time() {
    for tls in [false, true] {
        let (server, client) = sockets();
        let (server_side, client_side) = match tls {
            false => (Side::Plain, Side::Plain),
            true => (Side::Server(server_tls()), trusting("ca.pem")),
        };
        let quick = Duration::from_millis(500);
        let server = thread::spawn(move || split(server, server_side, quick, || false));
        let _client = split(client, client_side, WRITE_TIMEOUT, || false).unwrap();
        let (_reader, mut writer) = server.join().unwrap().unwrap();
        let start = Instant::now();
        let piece = vec![7; 1 << 20];
        let err = (0..64).find_map(|_| writer.send(&piece).err());
        assert!(super::is_wait(&err.unwrap()), "tls: {tls}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
