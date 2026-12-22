//! What `Welcome` says: each limit the server keeps to, in its own field.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::time::Duration;

use magoidb::engine::Engine;

use super::support::{Served, config, system};
use crate::protocol::{MAX_FRAME, VERSION, Welcome};
use crate::test_support::TempDir;
use crate::{Limits, Server};

/// What a server of `limits` says first. No one logs in, so none of them is met.
fn welcome(name: &str, limits: Limits) -> Welcome {
    let mut config = config();
    config.limits = limits;
    let served = Served::again(TempDir::new(name), system(), config);
    served.connect().welcome
}

#[test]
fn welcome_gives_each_limit_in_its_own_field() {
    let limits = Limits {
        transactions_each: 11,
        requests: 12,
        results: 13,
        ahead: 14,
        upload: 15,
        uploads: 16,
        transactions: 17,
        request_bytes: 18,
        idle_transaction: Duration::from_millis(19),
        idle_connection: Duration::from_millis(20),
        ..Limits::default()
    };
    let expected = Welcome {
        version: VERSION,
        frame: MAX_FRAME as u32,
        transactions: 11,
        requests: 12,
        results: 13,
        ahead: 14,
        upload: 15,
        uploads: 16,
        server_transactions: 17,
        request_bytes: 18,
        idle_transaction: 19,
        idle_connection: 20,
    };
    assert_eq!(welcome("welcome", limits), expected);
}

/// The numbers `docs/client-implementors/sql-protocol.md` and the guides give, which the vector has.
#[test]
fn the_defaults_are_those_documented() {
    let welcome = welcome("welcome_defaults", Limits::default());
    assert_eq!((welcome.transactions, welcome.requests), (32, 64));
    assert_eq!((welcome.results, welcome.ahead), (64 << 20, 1 << 20));
    assert_eq!((welcome.upload, welcome.uploads), (u64::MAX, 4));
    assert_eq!(welcome.server_transactions, 64);
    assert_eq!(welcome.request_bytes, 64 << 20);
    assert_eq!(welcome.idle_transaction, 5 * 60_000);
    assert_eq!(welcome.idle_connection, 10 * 60_000);
}

/// A client is never told of more time than it has.
#[test]
fn times_are_rounded_down_and_one_too_long_is_all_ones() {
    let limits = |idle_transaction, idle_connection| Limits {
        idle_transaction,
        idle_connection,
        ..Limits::default()
    };
    let short = welcome(
        "welcome_short",
        limits(Duration::from_micros(1_900), Duration::from_micros(2_999)),
    );
    assert_eq!((short.idle_transaction, short.idle_connection), (1, 2));
    let most = Duration::from_millis(u64::from(u32::MAX));
    let long = welcome("welcome_long", limits(Duration::MAX, most));
    let all_ones = (u32::MAX, u32::MAX);
    assert_eq!((long.idle_transaction, long.idle_connection), all_ones);
}

/// With 0 bytes every request behind a `Begin` would be refused: such a server does not start. With
/// 1 it does.
#[test]
fn a_server_that_would_take_no_request_does_not_start() {
    let dir = TempDir::new("no_request_bytes");
    let engine = Engine::local(dir.path(), system()).unwrap();
    let start = |request_bytes| {
        let mut config = config();
        config.limits.request_bytes = request_bytes;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        Server::start(engine.clone(), listener, config).map(|_| ())
    };
    let refused = start(0).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidInput);
    assert!(refused.to_string().contains("request_bytes"), "{refused}");
    start(1).unwrap();
}
