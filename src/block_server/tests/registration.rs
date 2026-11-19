//! Registering with the lookup service, heartbeats, and answers from earlier runs.

use super::support::{CLIENT, LOOKUP, frozen_complete, new_block, plant_sealed, server, tick};
use crate::block_server::*;
use crate::service::Outgoing;
use crate::test_support::{NoHost, TempDir};

fn from_lookup(server: &mut BlockServer<NoHost>, message: Message, now: u64) -> Vec<Message> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: LOOKUP,
        request_id: 1,
        message,
    };
    server.handle(envelope, Time(now), &mut out);
    server.sync().unwrap();
    out.take().into_iter().map(|m| m.message).collect()
}

#[test]
fn registers_until_answered_then_sends_heartbeats() {
    let dir = TempDir::new("register");
    let mut s = server(dir.path());
    new_block(&mut s, 4);
    let register = Message::RegisterServer {
        blocks: vec![(4, BlockState::Open)],
    };

    assert_eq!(tick(&mut s, 0), vec![register.clone()]);
    assert_eq!(tick(&mut s, 50), vec![]);
    assert_eq!(tick(&mut s, 100), vec![register.clone()]);

    // An answer from anyone but the lookup service is ignored.
    let mut out = Outbox::new();
    let forged = Envelope {
        from: CLIENT,
        request_id: 1,
        message: Message::ServerRegistered { existing_below: 1 },
    };
    s.handle(forged, Time(120), &mut out);
    s.sync().unwrap();
    assert_eq!(tick(&mut s, 200), vec![register.clone()]);

    let registered = Message::ServerRegistered { existing_below: 1 };
    assert_eq!(from_lookup(&mut s, registered, 250), vec![]);
    assert_eq!(tick(&mut s, 300), vec![]);
    assert_eq!(tick(&mut s, 350), vec![Message::Heartbeat]);
    assert_eq!(tick(&mut s, 400), vec![]);
    assert_eq!(tick(&mut s, 450), vec![Message::Heartbeat]);

    // A lookup service that has forgotten the server asks it to register again.
    assert_eq!(
        from_lookup(&mut s, Message::Reregister, 460),
        vec![register.clone()]
    );
    assert_eq!(tick(&mut s, 470), vec![]);
    assert_eq!(tick(&mut s, 560), vec![register]);
}

#[test]
fn a_registration_answer_from_an_earlier_run_is_ignored() {
    let dir = TempDir::new("stale_registration");
    let mut s = server(dir.path());
    let first = tick(&mut s, 1000);
    assert!(matches!(first[0], Message::RegisterServer { .. }));
    drop(s);
    // Wiped and restarted. The answer to the first run's registration arrives late,
    // with a cut-off too low for what the server held before the wipe.
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let mut s = server(dir.path());
    let mut out = Outbox::new();
    s.tick(Time(2000), &mut out);
    s.sync().unwrap();
    let register = out.take().pop().expect("a registration");
    let stale = Envelope {
        from: LOOKUP,
        request_id: (1000 << 20) + 1,
        message: Message::ServerRegistered { existing_below: 1 },
    };
    let mut out = Outbox::new();
    s.handle(stale, Time(2001), &mut out);
    s.sync().unwrap();
    // Still unregistered: the next tick registers again, and blocks are incomplete.
    new_block(&mut s, 5);
    assert!(!frozen_complete(&mut s, 5));
    // The answer to this run's registration counts.
    let fresh = Envelope {
        from: LOOKUP,
        request_id: register.request_id,
        message: Message::ServerRegistered { existing_below: 6 },
    };
    s.handle(fresh, Time(2002), &mut out);
    s.sync().unwrap();
    new_block(&mut s, 7);
    assert!(frozen_complete(&mut s, 7));
}

/// Runs a tick at `now` and returns what it sent, with request ids.
fn tick_out(s: &mut BlockServer<NoHost>, now: u64) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    s.tick(Time(now), &mut out);
    s.sync().unwrap();
    out.take()
}

/// The lookup service's answer to registration `request_id`.
fn answer_registration(s: &mut BlockServer<NoHost>, request_id: u64, now: u64) {
    let envelope = Envelope {
        from: LOOKUP,
        request_id,
        message: Message::ServerRegistered { existing_below: 0 },
    };
    s.handle(envelope, Time(now), &mut Outbox::new());
    s.sync().unwrap();
}

/// The scrub sets a file aside after the first registration has left and before its
/// answer comes. That answer, to a registration that still listed the block, does not
/// count: the server registers again without the block, and only the answer to that
/// one ends its registering.
#[test]
fn an_answer_to_a_registration_from_before_a_set_aside_does_not_count() {
    let dir = TempDir::new("scrub_late_registration");
    let whole = plant_sealed(dir.path(), 3);
    let (chunks, _) = crate::block_server::sealed::chunks_and_checksum(&whole);
    let mut damaged = whole.clone();
    damaged[chunks.start + 20] ^= 0x10;
    std::fs::write(block_path(dir.path(), 3, SEALED_EXTENSION), &damaged).unwrap();
    let mut s = server(dir.path());
    let listing = |out: &[Outgoing]| match out {
        [m] => match &m.message {
            Message::RegisterServer { blocks } => (m.request_id, blocks.len()),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    };
    // The registration lists block 3, then the scrub sets its file aside.
    let (first, held) = listing(&tick_out(&mut s, 0));
    assert_eq!(held, 1);
    assert!(s.sealed_blocks().is_empty());
    answer_registration(&mut s, first, 10);
    let (second, held) = listing(&tick_out(&mut s, 20));
    assert_eq!(held, 0);
    assert!(second > first);
    answer_registration(&mut s, second, 30);
    assert_eq!(tick(&mut s, 2000), vec![Message::Heartbeat]);
}
