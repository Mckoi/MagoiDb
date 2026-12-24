//! A sealed file replaced by one that holds less, and what stops that; and blocks deleted.

use super::support::{
    LOOKUP, Played, PlayedHost, call, exchange, id, plant_sealed, play_worker, read, registered,
    sent_to, server, tick, tick_played,
};
use crate::block_server::*;
use crate::service::Outgoing;
use crate::test_support::{NoHost, TempDir, tiny_server_config as tiny};
use crate::wire::RewriteEnd;
use crate::wire::runs::{Run, pieces};

const BLOCK: u64 = 3;

fn runs(list: &[(u32, u32)]) -> Vec<Run> {
    list.iter()
        .map(|&(first_seq, count)| Run {
            client_id: 0,
            first_seq,
            count,
        })
        .collect()
}

fn version<H: WorkerHost>(s: &BlockServer<H>) -> (u64, u32) {
    match s.blocks.get(&BLOCK) {
        Some(Block::Sealed(b)) => (b.length(), b.checksum()),
        other => panic!("{other:?}"),
    }
}

fn requests((length, checksum): (u64, u32), keep: &[Run]) -> Vec<Message> {
    pieces(keep)
        .into_iter()
        .map(|keep| Message::Rewrite {
            block_id: BLOCK,
            length,
            checksum,
            keep,
        })
        .collect()
}

/// Sends a request from the lookup service with `stamp`, and returns what comes back.
fn from_lookup(s: &mut BlockServer<NoHost>, stamp: u64, message: Message) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: LOOKUP,
        request_id: stamp,
        message,
    };
    s.handle(envelope, Time(0), &mut out);
    s.sync().unwrap();
    out.take()
}

fn rewrite(
    s: &mut BlockServer<NoHost>,
    stamp: u64,
    version: (u64, u32),
    keep: &[Run],
) -> Option<Message> {
    let mut sent: Vec<Outgoing> = Vec::new();
    for message in requests(version, keep) {
        sent.extend(from_lookup(s, stamp, message));
    }
    assert!(sent.len() <= 1);
    sent.pop().map(|m| {
        assert_eq!((m.to, m.request_id), (LOOKUP, stamp));
        m.message
    })
}

fn ended((length, checksum): (u64, u32), end: RewriteEnd) -> Message {
    Message::RewriteEnded {
        block_id: BLOCK,
        length,
        checksum,
        end,
    }
}

fn sealed((length, checksum): (u64, u32)) -> RewriteEnd {
    RewriteEnd::Sealed { length, checksum }
}

#[test]
fn the_new_file_holds_the_ids_kept_and_replaces_the_old_one() {
    let dir = TempDir::new("rewrite_files");
    plant_sealed(dir.path(), BLOCK);
    let mut s = server(dir.path());
    let old = version(&s);
    // The file is open when it is replaced.
    assert_eq!(read(&mut s, id(BLOCK, 0, 4)), Some(vec![5; 30]));
    let keep = runs(&[(0, 1), (3, 4), (9, 1), (15, 5)]);
    let reply = rewrite(&mut s, 5, old, &keep).expect("done");
    let new = version(&s);
    assert_ne!(new, old);
    assert_eq!(reply, ended(old, sealed(new)));
    let kept: Vec<u32> = [0, 3, 4, 5, 6, 9, 15, 16, 17, 18, 19].to_vec();
    let check = |s: &mut BlockServer<NoHost>| {
        for seq in 0..20 {
            let bytes = kept.contains(&seq).then(|| vec![seq as u8 + 1; 30]);
            assert_eq!(read(s, id(BLOCK, 0, seq)), bytes, "{seq}");
        }
    };
    check(&mut s);
    // The lookup service did not hear it, and asks again.
    assert_eq!(
        rewrite(&mut s, 6, old, &keep[..1]),
        Some(ended(old, sealed(new)))
    );
    drop(s);

    // It is a whole sealed file, and the only one.
    let mut s = server(dir.path());
    assert_eq!(version(&s), new);
    tick(&mut s, 0);
    assert_eq!((s.scrubs_left(), s.sealed_blocks()), (0, vec![BLOCK]));
    check(&mut s);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    // After a restart it cannot say how it came to this version, so it only says which.
    let reply = rewrite(&mut s, 7, old, &keep);
    let (length, checksum) = new;
    let which = Message::AlreadySealed {
        block_id: BLOCK,
        length,
        checksum,
    };
    assert_eq!(reply, Some(which));
}

#[test]
fn a_request_that_cannot_be_met_leaves_the_file_alone() {
    let dir = TempDir::new("rewrite_unmet");
    let whole = plant_sealed(dir.path(), BLOCK);
    let mut s = server(dir.path());
    let old = version(&s);
    let missing = |id| Some(ended(old, RewriteEnd::Missing { id }));
    assert_eq!(
        rewrite(&mut s, 5, old, &runs(&[(2, 1), (18, 4)])),
        missing(20)
    );
    let before = Run {
        client_id: 1,
        first_seq: 6,
        count: 1,
    };
    assert_eq!(rewrite(&mut s, 6, old, &[before]), missing((1 << 32) | 6));
    let path = s.sealed_path(BLOCK);
    assert_eq!(std::fs::read(&path).unwrap(), whole);

    // A damaged file is set aside, as one that the scrub finds is.
    let (chunks, _) = crate::block_server::sealed::chunks_and_checksum(&whole);
    let mut bytes = whole.clone();
    bytes[chunks.start + 20] ^= 0x10;
    std::fs::write(&path, &bytes).unwrap();
    let failed = Some(ended(old, RewriteEnd::Failed));
    assert_eq!(rewrite(&mut s, 7, old, &runs(&[(2, 1)])), failed);
    assert!(s.sealed_blocks().is_empty());
    assert!(path.with_extension(CORRUPT_EXTENSION).exists());
    // It has no sealed file now, and an older request is ignored.
    assert_eq!(rewrite(&mut s, 8, old, &runs(&[(2, 1)])), failed);
    assert_eq!(rewrite(&mut s, 7, old, &runs(&[(2, 1)])), None);
    // Nobody but the lookup service may ask.
    let from_client = requests(old, &runs(&[(2, 1)])).remove(0);
    assert_eq!(call(&mut s, from_client), None);
}

/// A server whose disk worker the test plays, with the rewrite of its one block handed to
/// the worker. Returns the worker, what it was sent, and the version of the file.
fn under_way(dir: &Path) -> (Played, NodeId, Vec<Outgoing>, (u64, u32)) {
    plant_sealed(dir, BLOCK);
    let host = PlayedHost::default();
    let mut s = BlockServer::open(dir, tiny(), LOOKUP, host.clone()).unwrap();
    // Registered, with the scrub over.
    let out = tick_played(&mut s, 0);
    let registered = out.iter().find(|m| m.to == LOOKUP).unwrap().request_id;
    let worker = host.started()[0];
    for (job, answer) in play_worker(dir, worker, &out) {
        exchange(&mut s, worker, job, answer, 0);
    }
    let accept = Message::ServerRegistered { existing_below: 9 };
    exchange(&mut s, LOOKUP, registered, accept, 0);
    let old = version(&s);
    let mut out = Vec::new();
    for message in requests(old, &runs(&[(1, 1), (5, 2)])) {
        out = exchange(&mut s, LOOKUP, 5, message, 1);
    }
    assert!(!sent_to(&out, worker).is_empty());
    (s, worker, out, old)
}

/// Each of these says something about the version the server holds now, or takes the block
/// away. The rewrite under way is given up, and its file with it.
#[test]
fn a_freeze_a_copy_a_drop_and_a_registration_give_a_rewrite_up() {
    let another = Message::Fetch {
        block_id: BLOCK,
        from: NodeId(2),
        length: 99,
        checksum: 98,
    };
    let events = [
        Some(Message::Freeze { block_id: BLOCK }),
        Some(another),
        Some(Message::Drop { block_id: BLOCK }),
        // The lookup service asks for a new registration.
        Some(Message::Reregister),
    ];
    for (i, event) in events.into_iter().enumerate() {
        let dir = TempDir::new(&format!("rewrite_given_up_{i}"));
        let (mut s, worker, job, old) = under_way(dir.path());
        let answers = play_worker(dir.path(), worker, &job);
        exchange(&mut s, LOOKUP, 6, event.clone().unwrap(), 2);
        for (job, answer) in answers {
            let out = exchange(&mut s, worker, job, answer, 3);
            assert!(sent_to(&out, LOOKUP).is_empty(), "{event:?}");
        }
        let dropped = matches!(event, Some(Message::Drop { .. }));
        assert_eq!(s.sealed_blocks().is_empty(), dropped);
        if !dropped {
            assert_eq!(version(&s), old, "{event:?}");
        }
        let left = std::fs::read_dir(dir.path()).unwrap();
        let builds = left.filter(|e| {
            let path = e.as_ref().unwrap().path();
            path.extension().is_some_and(|e| e == BUILD_EXTENSION)
        });
        assert_eq!(builds.count(), 0, "{event:?}");
    }
}

/// A repeated request joins the rewrite under way, and the answer goes to the latest.
#[test]
fn a_repeated_request_gets_the_answer_of_the_rewrite_under_way() {
    let dir = TempDir::new("rewrite_repeated");
    let (mut s, worker, job, old) = under_way(dir.path());
    for message in requests(old, &runs(&[(1, 1), (5, 2)])) {
        assert!(exchange(&mut s, LOOKUP, 8, message, 2).is_empty());
    }
    let mut replies = Vec::new();
    for (job, answer) in play_worker(dir.path(), worker, &job) {
        replies.extend(exchange(&mut s, worker, job, answer, 3));
    }
    replies.retain(|m| m.to == LOOKUP);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].request_id, 8);
    assert_eq!(replies[0].message, ended(old, sealed(version(&s))));
}

/// The server says that a block is gone only when its files are. Something keeps the file
/// from being deleted here, as another program can on Windows.
#[test]
fn a_drop_is_confirmed_once_the_files_are_gone() {
    let dir = TempDir::new("rewrite_drop");
    plant_sealed(dir.path(), BLOCK);
    let mut s = server(dir.path());
    registered(&mut s, 9);
    // A directory of the open file's name cannot be deleted as a file.
    let blocked = s.open_path(BLOCK);
    std::fs::create_dir(&blocked).unwrap();
    let drop_it = Message::Drop { block_id: BLOCK };
    assert!(from_lookup(&mut s, 5, drop_it.clone()).is_empty());
    assert!(s.sealed_blocks().is_empty());
    std::fs::remove_dir(&blocked).unwrap();
    let confirmed = |sent: Vec<Outgoing>, stamp: u64| {
        assert_eq!(sent.len(), 1);
        assert_eq!((sent[0].to, sent[0].request_id), (LOOKUP, stamp));
        assert_eq!(sent[0].message, Message::Dropped { block_id: BLOCK });
    };
    confirmed(from_lookup(&mut s, 6, drop_it.clone()), 6);
    // A repeat is confirmed again, and a client's is ignored.
    confirmed(from_lookup(&mut s, 7, drop_it.clone()), 7);
    assert_eq!(call(&mut s, drop_it), None);
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "the cut-off"
    );
}
