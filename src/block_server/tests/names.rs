//! The server's directory synced wherever it goes on to rely on a name
//! (`docs/directory-sync-plan.md`): after a new block, a block a freeze makes, a build,
//! a copy and a rewrite, and as it opens.

use super::support::{
    CLIENT, LOOKUP, id, new_block, plant_sealed, read, server, write, write_message, written,
};
use crate::block_server::*;
use crate::test_support::names::pending;
use crate::test_support::{NoHost, TempDir, failing_syncs};
use crate::wire::NO_GROUP;
use crate::wire::runs::{pieces, runs_from_ids};

type Inline = BlockServer<NoHost>;

/// Where a copied block comes from.
const SOURCE: NodeId = NodeId(9);

/// Hands `message` to the server, with no sync point after it, and returns what it
/// would send.
fn hand(s: &mut Inline, from: NodeId, message: Message) -> Vec<Message> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from,
        request_id: 7,
        message,
    };
    s.handle(envelope, Time(0), &mut out);
    out.take().into_iter().map(|m| m.message).collect()
}

/// The five steps that rely on a name, each with the message that takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relies {
    NewBlock,
    Freeze,
    Build,
    Copy,
    Rewrite,
}

const ALL: [Relies; 5] = [
    Relies::NewBlock,
    Relies::Freeze,
    Relies::Build,
    Relies::Copy,
    Relies::Rewrite,
];

/// Brings a server to just before `step` on block 1, and returns the message that takes
/// the step and who sends it. For a build and a copy the server holds the block open,
/// with one allocation, and for a rewrite it holds the same block sealed.
fn ready(s: &mut Inline, step: Relies, source: &TempDir) -> (NodeId, Message) {
    if matches!(step, Relies::Build | Relies::Copy) {
        new_block(s, 1);
        assert_eq!(write(s, id(1, 0, 0), b"held"), written(false));
    }
    match step {
        Relies::NewBlock => (
            CLIENT,
            Message::NewBlock {
                block_id: 1,
                group: NO_GROUP,
            },
        ),
        Relies::Freeze => (LOOKUP, Message::Freeze { block_id: 1 }),
        Relies::Build => {
            let mut frozen = hand(s, LOOKUP, Message::Freeze { block_id: 1 });
            let Some(Message::Frozen { piece, .. }) = frozen.pop() else {
                panic!("not frozen");
            };
            assert!(frozen.is_empty(), "one id fits in one piece");
            let build = Message::Build {
                block_id: 1,
                attempt: 1,
                sources: Vec::new(),
                piece,
            };
            (LOOKUP, build)
        }
        Relies::Rewrite => {
            let (from, build) = ready(s, Relies::Build, source);
            let built = hand(s, from, build);
            let [
                Message::Built {
                    length, checksum, ..
                },
            ] = built[..]
            else {
                panic!("not built: {built:?}");
            };
            let keep = pieces(&runs_from_ids([id(1, 0, 0).local()])).remove(0);
            let rewrite = Message::Rewrite {
                block_id: 1,
                length,
                checksum,
                keep,
            };
            (LOOKUP, rewrite)
        }
        Relies::Copy => {
            let bytes = plant_sealed(source.path(), 1);
            let path = files::sealed_path(source.path(), 1);
            let (length, checksum) = files::check_sealed(&path, 1).unwrap();
            let fetch = Message::Fetch {
                block_id: 1,
                from: SOURCE,
                length,
                checksum,
            };
            let mut asked = hand(s, LOOKUP, fetch);
            loop {
                let Some(Message::ReadSealed { offset, length, .. }) = asked.pop() else {
                    panic!("no piece asked for");
                };
                let end = offset as usize + length as usize;
                let piece = Message::SealedPiece {
                    block_id: 1,
                    offset,
                    bytes: bytes[offset as usize..end].to_vec(),
                };
                // The last piece starts the check, which the server does inline.
                if end == bytes.len() {
                    return (SOURCE, piece);
                }
                asked = hand(s, SOURCE, piece);
            }
        }
    }
}

/// Whether `out` says the step was done.
fn answered(step: Relies, out: &[Message]) -> bool {
    out.iter().any(|m| match step {
        Relies::NewBlock => matches!(m, Message::Ok),
        Relies::Freeze => matches!(m, Message::Frozen { .. }),
        Relies::Build => matches!(m, Message::Built { .. }),
        Relies::Copy => matches!(m, Message::Fetched { .. }),
        Relies::Rewrite => matches!(m, Message::RewriteEnded { .. }),
    })
}

#[test]
fn every_name_is_durable_when_the_handler_that_relies_on_it_returns() {
    for step in ALL {
        let (dir, source) = (TempDir::new("names_kept"), TempDir::new("names_source"));
        let mut s = server(dir.path());
        let (from, message) = ready(&mut s, step, &source);
        let out = hand(&mut s, from, message);
        assert!(answered(step, &out), "{step:?}: {out:?}");
        assert_eq!(pending(dir.path()), Vec::<PathBuf>::new(), "{step:?}");
        if !matches!(step, Relies::NewBlock | Relies::Freeze) {
            assert_eq!(s.sealed_blocks(), vec![1]);
            assert!(!s.open_path(1).exists(), "{step:?}");
        }
        s.sync().unwrap();
    }
}

/// With the directory's sync failing, the step is not answered and deletes nothing, and
/// the server stops at its next sync point. Started again, it holds what it held.
#[test]
fn a_directory_sync_that_fails_answers_nothing_deletes_nothing_and_stops_the_server() {
    for step in ALL {
        let (dir, source) = (TempDir::new("names_failed"), TempDir::new("names_source"));
        let mut s = server(dir.path());
        let (from, message) = ready(&mut s, step, &source);
        s.sync().unwrap();
        failing_syncs::fail(dir.path());
        let out = hand(&mut s, from, message);
        failing_syncs::heal(dir.path());
        assert!(out.is_empty(), "{step:?}: {out:?}");
        // A rewrite replaces a sealed file, and there was no open one.
        assert_eq!(s.open_path(1).exists(), step != Relies::Rewrite, "{step:?}");
        // The sync would succeed now, and is not trusted to: no other name is relied on.
        assert!(
            hand(
                &mut s,
                CLIENT,
                Message::NewBlock {
                    block_id: 2,
                    group: NO_GROUP
                }
            )
            .is_empty()
        );
        assert!(s.begin_sync().is_err(), "{step:?}");
        drop(s);

        let mut s = server(dir.path());
        assert_eq!(pending(dir.path()), Vec::<PathBuf>::new(), "{step:?}");
        match step {
            Relies::Build | Relies::Rewrite => {
                assert_eq!(read(&mut s, id(1, 0, 0)), Some(b"held".to_vec()))
            }
            Relies::Copy => assert_eq!(read(&mut s, id(1, 0, 0)), Some(vec![1; 30])),
            Relies::NewBlock | Relies::Freeze => assert_eq!(s.open_blocks(), vec![1, 2]),
        }
    }
}

/// A sync in flight when the directory's fails ends in a failure too, so that nothing
/// held is let go by its end.
#[test]
fn a_directory_sync_that_fails_during_a_sync_fails_its_end() {
    let dir = TempDir::new("names_failed_in_flight");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    hand(&mut s, CLIENT, write_message(id(1, 0, 0), b"x"));
    let job = s.begin_sync().unwrap().expect("an append to sync");
    failing_syncs::fail(dir.path());
    assert!(
        hand(
            &mut s,
            CLIENT,
            Message::NewBlock {
                block_id: 2,
                group: NO_GROUP
            }
        )
        .is_empty()
    );
    failing_syncs::heal(dir.path());
    assert!(s.end_sync(job.run()).is_err());
}

/// A process that died between a rename and the sync leaves both files of the block. A
/// start syncs the directory before it deletes the open file, or anything else.
#[test]
fn a_start_syncs_the_directory_before_it_deletes_anything() {
    let dir = TempDir::new("names_open");
    {
        let mut s = server(dir.path());
        new_block(&mut s, 1);
    }
    plant_sealed(dir.path(), 1);
    let open = files::open_path(dir.path(), 1);
    let sealed = files::sealed_path(dir.path(), 1);
    let left = temp_path(dir.path(), 2, 3, BUILD_EXTENSION);
    std::fs::write(&left, b"part of a build").unwrap();
    crate::service::names::created(&sealed);

    failing_syncs::fail(dir.path());
    assert!(
        BlockServer::open_inline(
            dir.path(),
            crate::test_support::tiny_server_config(),
            LOOKUP
        )
        .is_err()
    );
    failing_syncs::heal(dir.path());
    for path in [&open, &sealed, &left] {
        assert!(path.exists(), "{}", path.display());
    }

    let s = server(dir.path());
    assert_eq!(pending(dir.path()), Vec::<PathBuf>::new());
    assert_eq!(s.sealed_blocks(), vec![1]);
    assert!(!open.exists());
    assert!(!left.exists());
}
