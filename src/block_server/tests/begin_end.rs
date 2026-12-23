//! Syncs begun and ended apart, as the runner's sync thread runs them: what a sync
//! covers, and what happens to a block while its sync is in flight.

use super::support::{CLIENT, LOOKUP, file_len, id, new_block, server, write_message};
use crate::block_server::*;
use crate::service::{SyncDone, SyncJob};
use crate::test_support::{NoHost, TempDir, failing_syncs, synced, tiny_server_config as tiny};
use crate::wire::NO_GROUP;

/// Hands `message` from `from` to the server, with no sync after it, and returns its
/// immediate and its held replies.
fn handle(
    server: &mut BlockServer<NoHost>,
    from: NodeId,
    message: Message,
) -> (Vec<Message>, Vec<Message>) {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from,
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

fn append(server: &mut BlockServer<NoHost>, id: AllocId, bytes: &[u8]) {
    let (now, held) = handle(server, CLIENT, write_message(id, bytes));
    assert!(now.is_empty(), "{now:?}");
    assert!(matches!(held[..], [Message::Written { .. }]), "{held:?}");
}

/// Whether a read of `id` is answered at once, as one of durable data is.
fn read_is_immediate(server: &mut BlockServer<NoHost>, id: AllocId) -> bool {
    let read = Message::Read {
        alloc_id: id.as_u128(),
        neighbours: false,
    };
    let (now, held) = handle(server, CLIENT, read);
    assert_eq!(now.len() + held.len(), 1, "{now:?} {held:?}");
    !now.is_empty()
}

fn begin(server: &mut BlockServer<NoHost>) -> SyncJob {
    server.begin_sync().unwrap().expect("a sync begins")
}

fn syncing_server(dir: &Path) -> BlockServer<NoHost> {
    let config = BlockServerConfig {
        sync_writes: true,
        ..tiny()
    };
    BlockServer::open_inline(dir, config, LOOKUP).unwrap()
}

#[test]
fn the_synced_length_moves_at_the_end_and_only_to_the_length_noted() {
    let dir = TempDir::new("begin_end_lengths");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    let path = s.open_path(1);
    append(&mut s, id(1, 0, 0), b"first");
    let noted = file_len(&s, 1);
    assert!(s.unsynced());
    let job = begin(&mut s);
    // With syncing off the job names no file, but the lengths still move.
    assert!(job.is_empty());
    assert!(!s.unsynced());
    assert!(synced::get(&path).unwrap() < noted);
    append(&mut s, id(1, 0, 1), b"appended during the sync");
    assert!(s.unsynced());
    s.end_sync(job.run()).unwrap();
    assert_eq!(synced::get(&path), Some(noted));
    assert!(file_len(&s, 1) > noted);
    // The next sync covers the rest.
    s.sync().unwrap();
    assert_eq!(synced::get(&path), Some(file_len(&s, 1)));
    // Nothing is left to sync.
    assert!(s.begin_sync().unwrap().is_none());
}

/// With syncing on, the job syncs the file through its second handle, here on
/// another thread while the server appends.
#[test]
fn a_job_syncs_through_the_second_handle_while_the_server_appends() {
    let dir = TempDir::new("begin_end_handle");
    let mut s = syncing_server(dir.path());
    new_block(&mut s, 1);
    new_block(&mut s, 2);
    append(&mut s, id(1, 0, 0), b"one");
    append(&mut s, id(2, 0, 0), b"two");
    let noted = (file_len(&s, 1), file_len(&s, 2));
    let job = begin(&mut s);
    assert!(!job.is_empty());
    let syncing = std::thread::spawn(move || job.run());
    for seq in 1..10 {
        append(&mut s, id(1, 0, seq), &[seq as u8; 40]);
    }
    let done = syncing.join().unwrap();
    s.end_sync(done).unwrap();
    assert_eq!(synced::get(&s.open_path(1)), Some(noted.0));
    assert_eq!(synced::get(&s.open_path(2)), Some(noted.1));
    s.sync().unwrap();
    assert_eq!(synced::get(&s.open_path(1)), Some(file_len(&s, 1)));
    drop(s);
    // Every append reads back.
    let mut s = syncing_server(dir.path());
    for seq in 1..10 {
        assert_eq!(
            super::support::read(&mut s, id(1, 0, seq)),
            Some(vec![seq as u8; 40])
        );
    }
}

/// A read of an allocation the sync in flight covers is held until it ends, and one
/// appended after the sync began is not covered by its end.
#[test]
fn a_read_waits_for_the_sync_that_covers_its_allocation() {
    let dir = TempDir::new("begin_end_reads");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    let (x, y) = (id(1, 0, 0), id(1, 0, 1));
    append(&mut s, x, b"x");
    let job = begin(&mut s);
    assert!(!read_is_immediate(&mut s, x));
    append(&mut s, y, b"y");
    s.end_sync(job.run()).unwrap();
    assert!(read_is_immediate(&mut s, x));
    assert!(!read_is_immediate(&mut s, y));
    s.sync().unwrap();
    assert!(read_is_immediate(&mut s, y));
}

/// A freeze syncs the whole file in its handler while a sync of it is in flight. The
/// end of that sync moves nothing back, whether its job ran before the freeze or
/// after it.
#[test]
fn a_freeze_during_a_sync_leaves_the_file_synced_whole() {
    for job_first in [false, true] {
        let dir = TempDir::new("begin_end_freeze");
        let mut s = syncing_server(dir.path());
        new_block(&mut s, 1);
        let path = s.open_path(1);
        append(&mut s, id(1, 0, 0), b"covered by the sync");
        let mut job = Some(begin(&mut s));
        append(&mut s, id(1, 0, 1), b"covered by the freeze");
        let early = job_first.then(|| job.take().expect("begun").run());
        let (_, frozen) = handle(&mut s, LOOKUP, Message::Freeze { block_id: 1 });
        assert!(
            matches!(frozen[..], [Message::Frozen { .. }, ..]),
            "{frozen:?}"
        );
        let whole = file_len(&s, 1);
        assert_eq!(synced::get(&path), Some(whole));
        let done = early.unwrap_or_else(|| job.take().expect("begun").run());
        s.end_sync(done).unwrap();
        assert_eq!(synced::get(&path), Some(whole), "job first: {job_first}");
        assert!(read_is_immediate(&mut s, id(1, 0, 1)));
    }
}

/// A block dropped, a block sealed, and a block dropped and created again while a
/// sync of each is in flight. The job still runs on their files, which are gone, and
/// its end passes them over, leaving the new block's synced length alone.
#[test]
fn blocks_dropped_or_sealed_during_a_sync_are_passed_over() {
    let dir = TempDir::new("begin_end_dropped");
    let mut s = syncing_server(dir.path());
    for block_id in 1..=3 {
        new_block(&mut s, block_id);
        append(&mut s, id(block_id, 0, 0), &[block_id as u8; 200]);
    }
    let job = begin(&mut s);
    // Block 1 is dropped.
    handle(&mut s, LOOKUP, Message::Drop { block_id: 1 });
    assert!(!s.open_path(1).exists());
    // Block 2 is sealed: frozen, then built here from its own allocations.
    let (_, frozen) = handle(&mut s, LOOKUP, Message::Freeze { block_id: 2 });
    for reply in frozen {
        let Message::Frozen { piece, .. } = reply else {
            panic!("{reply:?}");
        };
        let build = Message::Build {
            block_id: 2,
            attempt: 1,
            sources: Vec::new(),
            piece,
        };
        handle(&mut s, LOOKUP, build);
    }
    assert_eq!(s.sealed_blocks(), [2]);
    assert!(!s.open_path(2).exists());
    // Block 3 is dropped and created again, with an allocation of its own.
    handle(&mut s, LOOKUP, Message::Drop { block_id: 3 });
    handle(
        &mut s,
        CLIENT,
        Message::NewBlock {
            block_id: 3,
            group: NO_GROUP,
        },
    );
    append(&mut s, id(3, 0, 9), b"new");
    let new_synced = synced::get(&s.open_path(3)).unwrap();
    assert!(new_synced < file_len(&s, 3));

    let done = job.run();
    assert!(done.into_results().iter().all(|(_, r)| r.is_ok()));
    s.end_sync(failed_for(&[1, 2, 3])).unwrap();
    assert_eq!(synced::get(&s.open_path(3)), Some(new_synced));
    assert!(!read_is_immediate(&mut s, id(3, 0, 9)));
    s.sync().unwrap();
    assert!(read_is_immediate(&mut s, id(3, 0, 9)));
}

/// A report in which the sync of every block in `blocks` failed.
fn failed_for(blocks: &[u64]) -> SyncDone {
    SyncDone::new(
        blocks
            .iter()
            .map(|&b| (b, Err(std::io::Error::other("the disk is gone"))))
            .collect(),
    )
}

/// A sync that fails is learned at its end, and marks the file, so that every later
/// sync of it fails too. A failure for a block the server no longer holds is passed
/// over.
#[test]
fn a_failed_sync_fails_at_its_end_and_marks_the_file() {
    let dir = TempDir::new("begin_end_failed");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    new_block(&mut s, 2);
    append(&mut s, id(1, 0, 0), b"x");
    let job = begin(&mut s);
    let path = s.open_path(1);
    failing_syncs::fail(&path);
    assert!(s.end_sync(job.run()).is_err());
    failing_syncs::heal(&path);
    append(&mut s, id(1, 0, 1), b"y");
    assert!(
        s.sync().is_err(),
        "a file whose sync failed is never trusted"
    );

    // A job's own failure for a held block.
    let dir = TempDir::new("begin_end_failed_job");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    append(&mut s, id(1, 0, 0), b"x");
    begin(&mut s);
    assert!(s.end_sync(failed_for(&[1])).is_err());

    // A failure for a dropped block.
    let dir = TempDir::new("begin_end_failed_dropped");
    let mut s = server(dir.path());
    new_block(&mut s, 2);
    append(&mut s, id(2, 0, 0), b"x");
    begin(&mut s);
    failing_syncs::fail(&s.open_path(2));
    handle(&mut s, LOOKUP, Message::Drop { block_id: 2 });
    s.end_sync(failed_for(&[2])).unwrap();
    failing_syncs::heal(&s.open_path(2));
    s.sync().unwrap();
}

/// A sync in a handler that failed is reported by whichever of the two the runner
/// calls next, so that no held message leaves in between.
#[test]
fn a_failed_sync_in_a_handler_fails_the_end_of_the_sync_in_flight() {
    let dir = TempDir::new("begin_end_handler_failed");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    new_block(&mut s, 2);
    append(&mut s, id(1, 0, 0), b"x");
    let job = begin(&mut s);
    let path = s.open_path(2);
    failing_syncs::fail(&path);
    handle(&mut s, LOOKUP, Message::Freeze { block_id: 2 });
    failing_syncs::heal(&path);
    assert!(s.end_sync(job.run()).is_err());
    assert!(s.begin_sync().is_err());
}
