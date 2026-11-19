//! The sync point: what waits for it, syncs at startup, and a failed sync.

use super::support::{CLIENT, LOOKUP, id, new_block, read, server, write, write_message, written};
use crate::block_server::*;
use crate::test_support::{NoHost, TempDir, tiny_server_config as tiny};

/// Sends `message` from a client and returns its immediate and its held replies,
/// with no sync point after it.
fn call_unsynced(
    server: &mut BlockServer<NoHost>,
    message: Message,
) -> (Vec<Message>, Vec<Message>) {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: CLIENT,
        request_id: 7,
        message,
    };
    server.handle(envelope, Time(0), &mut out);
    let now = out
        .take_immediate()
        .into_iter()
        .map(|m| m.message)
        .collect();
    let held = out.take().into_iter().map(|m| m.message).collect();
    (now, held)
}

#[test]
fn synced_writes_survive_a_reopen() {
    let dir = TempDir::new("synced");
    let config = BlockServerConfig {
        sync_writes: true,
        ..tiny()
    };
    {
        let mut s = BlockServer::open_inline(dir.path(), config.clone(), LOOKUP).unwrap();
        new_block(&mut s, 1);
        assert_eq!(write(&mut s, id(1, 0, 0), b"synced"), written(false));
        assert_eq!(write(&mut s, id(1, 0, 1), b"twice"), written(false));
    }
    let mut s = BlockServer::open_inline(dir.path(), config, LOOKUP).unwrap();
    assert_eq!(read(&mut s, id(1, 0, 0)), Some(b"synced".to_vec()));
    assert_eq!(read(&mut s, id(1, 0, 1)), Some(b"twice".to_vec()));
}

/// A write is answered after the sync point, and so is a resent one, answered from the
/// index. A read of an allocation not yet synced waits for the sync point too. Once it
/// is synced, a read leaves at once, and so does `NotFound`.
#[test]
fn replies_that_report_an_unsynced_append_wait_for_the_sync_point() {
    let dir = TempDir::new("held_replies");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    let x = id(1, 0, 0);
    assert_eq!(
        call_unsynced(&mut s, write_message(x, b"x")),
        (vec![], vec![written(false)])
    );
    assert_eq!(
        call_unsynced(&mut s, write_message(x, b"x")),
        (vec![], vec![written(false)])
    );
    let read = Message::Read {
        alloc_id: x.as_u128(),
        neighbours: false,
    };
    let (now, held) = call_unsynced(&mut s, read.clone());
    assert!(now.is_empty(), "{now:?}");
    assert!(matches!(held[..], [Message::Allocation { .. }]), "{held:?}");

    s.sync().unwrap();
    let (now, held) = call_unsynced(&mut s, read);
    assert!(held.is_empty(), "{held:?}");
    assert!(matches!(now[..], [Message::Allocation { .. }]), "{now:?}");
    let missing = Message::Read {
        alloc_id: id(1, 0, 7).as_u128(),
        neighbours: false,
    };
    assert_eq!(
        call_unsynced(&mut s, missing),
        (vec![Message::NotFound], vec![])
    );
}

/// A server that stopped with an unsynced tail has synced its file once it starts
/// again, before it answers a resent write of an allocation in that tail from its
/// index.
#[test]
fn a_restarted_server_syncs_its_open_files_before_it_answers() {
    use crate::test_support::synced;
    let dir = TempDir::new("sync_at_open");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    let x = id(1, 0, 0);
    // Appended, and the process stops before its sync point.
    let (_, held) = call_unsynced(&mut s, write_message(x, b"tail"));
    assert_eq!(held, vec![written(false)]);
    let path = s.open_path(1);
    let len = std::fs::metadata(&path).unwrap().len();
    assert!(synced::get(&path).unwrap() < len);
    drop(s);

    let mut s = server(dir.path());
    assert_eq!(synced::get(&path), Some(len));
    assert_eq!(write(&mut s, x, b"tail"), written(false));
}

/// The sync of a freeze fails, as on a disk error. No `Frozen` is sent, and the
/// service fails at its next sync point, so that it stops with the held replies of
/// its batch, among them a `Written` for an allocation the failed sync did not make
/// durable. A later sync of the same file fails too, even once the disk would allow
/// it, since after a failed sync a later one can report success for lost data.
#[test]
fn a_failed_sync_in_a_freeze_stops_the_service() {
    let dir = TempDir::new("failed_freeze_sync");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    let path = s.open_path(1);
    crate::test_support::failing_syncs::fail(&path);
    let mut out = Outbox::new();
    let write = Envelope {
        from: CLIENT,
        request_id: 7,
        message: write_message(id(1, 0, 0), b"not durable"),
    };
    s.handle(write, Time(0), &mut out);
    let freeze = Envelope {
        from: LOOKUP,
        request_id: 1,
        message: Message::Freeze { block_id: 1 },
    };
    s.handle(freeze, Time(0), &mut out);
    let replies = out.take();
    assert!(
        replies
            .iter()
            .all(|m| !matches!(m.message, Message::Frozen { .. })),
        "{replies:?}"
    );
    assert!(s.sync().is_err());
    crate::test_support::failing_syncs::heal(&path);
    assert!(s.sync().is_err(), "the service stays failed");
}
