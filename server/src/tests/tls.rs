//! The server with encryption.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::time::Duration;

use rustls::pki_types::ServerName;

use super::support::{ADMIN, PASSWORD, config, serve_with_tls};
use crate::client::{Client, Error, Tls};
use crate::protocol::{Execute, Value};
use crate::test_support::{client_tls, server_tls};

fn trusting(ca: &str) -> Option<Tls> {
    Some((client_tls(ca), ServerName::try_from("localhost").unwrap()))
}

#[test]
fn a_client_speaks_to_a_server_that_encrypts() {
    let mut config = config();
    config.tls = Some(server_tls());
    let served = serve_with_tls("tls", config, trusting("ca.pem"));
    let address = served.server().address();
    let mut client = Client::connect(address, trusting("ca.pem")).unwrap();
    client.login(ADMIN, PASSWORD).unwrap();
    let tx = client.begin("shop").unwrap();
    // Far more than a record, both ways.
    let text = Value::text("x".repeat(3 << 20));
    let echo = Execute::new("SELECT ? FROM t LIMIT 1").with([text.clone()]);
    assert_eq!(client.execute(tx, echo).unwrap().rows, [[text]]);
    client.commit(tx).unwrap();
    // A server that a client does not trust, and one it speaks plain text to: neither is given a
    // password, since `connect` fails before there is a client to log in with.
    match Client::connect(address, trusting("other-ca.pem")).map(|_| ()) {
        Err(Error::Io(err)) => assert_eq!(err.kind(), ErrorKind::InvalidData),
        other => panic!("{other:?}"),
    }
    assert!(Client::connect(address, None).is_err());
}

#[test]
fn a_listener_off_the_loopback_address_needs_encryption() {
    let dir = crate::test_support::TempDir::new("off_loopback");
    let engine = magoidb::engine::Engine::local(dir.path(), super::support::system()).unwrap();
    let listener = || TcpListener::bind("0.0.0.0:0").unwrap();
    let refused = crate::Server::start(engine.clone(), listener(), config()).map(|_| ());
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::InvalidInput);
    let mut config = config();
    config.tls = Some(server_tls());
    // Every address there is, of IPv4 and of IPv6 where the machine has it: stopped, the server
    // listens no more.
    let every = [
        (Some(listener()), Ipv4Addr::LOCALHOST.into()),
        (TcpListener::bind("[::]:0").ok(), Ipv6Addr::LOCALHOST.into()),
    ];
    for (listener, host) in every {
        let Some(listener) = listener else { continue };
        let server = crate::Server::start(engine.clone(), listener, config.clone()).unwrap();
        let mut address = server.address();
        address.set_ip(host);
        server.stop();
        let stopped = TcpStream::connect_timeout(&address, Duration::from_millis(500));
        assert!(stopped.is_err(), "{address}");
    }
}
