//! Tests of one block server, driven by calling its handler directly.

use super::open::{ENTRY_HEADER_LEN, HEADER_LEN};
use super::*;
use crate::service::Outgoing;
use crate::test_support::{NoHost, Rng, TempDir, tiny_server_config as tiny};

const CLIENT: NodeId = NodeId(100);
const LOOKUP: NodeId = NodeId::LOOKUP;

fn server(dir: &Path) -> BlockServer<NoHost> {
    BlockServer::open_inline(dir, tiny(), LOOKUP).unwrap()
}

/// A server whose reads of sealed blocks go through `workers` read workers, each job
/// done at once in the handler, or with none on the server's thread.
fn server_with_workers(dir: &Path, workers: usize) -> BlockServer<NoHost> {
    let config = BlockServerConfig {
        read_workers: workers,
        ..tiny()
    };
    BlockServer::open_inline(dir, config, LOOKUP).unwrap()
}

/// The lookup service accepts the server's registration. Blocks with ids below
/// `existing_below` already existed.
fn registered(server: &mut BlockServer<NoHost>, existing_below: u64) {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: LOOKUP,
        request_id: 1,
        message: Message::ServerRegistered { existing_below },
    };
    server.handle(envelope, Time(0), &mut out);
    server.sync().unwrap();
    assert!(out.take().is_empty());
}

fn id(block_id: u64, client_id: u32, seq: u32) -> AllocId {
    AllocId {
        block_id,
        client_id,
        seq,
    }
}

/// Sends `message` from a client and returns the reply, if any.
fn call<H: crate::host::WorkerHost>(
    server: &mut BlockServer<H>,
    message: Message,
) -> Option<Message> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: CLIENT,
        request_id: 7,
        message,
    };
    server.handle(envelope, Time(0), &mut out);
    server.sync().unwrap();
    let mut replies = out.take();
    assert!(replies.len() <= 1, "{replies:?}");
    replies.pop().map(|m| {
        assert_eq!((m.to, m.request_id), (CLIENT, 7));
        m.message
    })
}

fn new_block(server: &mut BlockServer<NoHost>, block_id: u64) {
    assert_eq!(
        call(server, Message::NewBlock { block_id }),
        Some(Message::Ok)
    );
}

fn write(server: &mut BlockServer<NoHost>, id: AllocId, bytes: &[u8]) -> Message {
    let message = Message::WriteTo {
        alloc_id: id.as_u128(),
        checksum: allocation_checksum(id, bytes),
        bytes: bytes.to_vec(),
    };
    call(server, message).expect("a write is always answered")
}

fn read<H: crate::host::WorkerHost>(server: &mut BlockServer<H>, id: AllocId) -> Option<Vec<u8>> {
    let message = Message::Read {
        alloc_id: id.as_u128(),
        neighbours: true,
    };
    match call(server, message).expect("a read of a healthy file is answered") {
        Message::Allocation {
            alloc_id,
            checksum,
            bytes,
        } => {
            assert_eq!(alloc_id, id.as_u128());
            assert_eq!(checksum, allocation_checksum(id, &bytes));
            Some(bytes)
        }
        Message::Chunk {
            block_id,
            raw_length,
            checksum,
            bytes,
            ..
        } => {
            assert_eq!(block_id, id.block_id);
            assert_eq!(crate::wire::crc32c(&bytes), checksum);
            assert_eq!(bytes.len(), raw_length as usize);
            let entries = crate::wire::chunk::decode(&bytes).unwrap();
            entries
                .into_iter()
                .find(|(local, _)| *local == id.local())
                .map(|(_, bytes)| bytes)
        }
        Message::NotFound => None,
        other => panic!("unexpected reply {other:?}"),
    }
}

fn written(full: bool) -> Message {
    Message::Written { full }
}

fn write_message(id: AllocId, bytes: &[u8]) -> Message {
    Message::WriteTo {
        alloc_id: id.as_u128(),
        checksum: allocation_checksum(id, bytes),
        bytes: bytes.to_vec(),
    }
}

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

fn rejected(reason: RejectReason) -> Message {
    Message::Rejected { reason }
}

fn file_len(server: &BlockServer<NoHost>, block_id: u64) -> u64 {
    std::fs::metadata(server.open_path(block_id)).unwrap().len()
}

#[test]
fn writes_read_back() {
    let dir = TempDir::new("writes_read_back");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    new_block(&mut s, 2);
    let mut rng = Rng::new(1);
    let mut stored = Vec::new();
    for n in 0..20u32 {
        let id = id(1 + u64::from(n % 2), n % 3, n);
        let bytes = rng.bytes_upto(40);
        assert_eq!(write(&mut s, id, &bytes), written(false));
        stored.push((id, bytes));
    }
    for (id, bytes) in &stored {
        assert_eq!(read(&mut s, *id).as_ref(), Some(bytes));
    }
    assert_eq!(read(&mut s, id(1, 0, 999)), None);
    assert_eq!(read(&mut s, id(3, 0, 0)), None);
    assert_eq!(s.open_blocks(), vec![1, 2]);
}

#[test]
fn an_empty_allocation_is_stored() {
    let dir = TempDir::new("empty_allocation");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    assert_eq!(write(&mut s, id(1, 0, 0), b""), written(false));
    assert_eq!(read(&mut s, id(1, 0, 0)), Some(Vec::new()));
}

#[test]
fn new_block_is_repeatable() {
    let dir = TempDir::new("new_block_repeatable");
    let mut s = server(dir.path());
    new_block(&mut s, 5);
    assert_eq!(write(&mut s, id(5, 1, 0), b"kept"), written(false));
    let len = file_len(&s, 5);
    new_block(&mut s, 5);
    assert_eq!(file_len(&s, 5), len);
    assert_eq!(read(&mut s, id(5, 1, 0)), Some(b"kept".to_vec()));
}

#[test]
fn a_repeated_write_stores_nothing() {
    let dir = TempDir::new("repeated_write");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    assert_eq!(write(&mut s, id(1, 2, 3), b"once"), written(false));
    let len = file_len(&s, 1);
    assert_eq!(write(&mut s, id(1, 2, 3), b"once"), written(false));
    assert_eq!(file_len(&s, 1), len);
}

#[test]
fn the_same_id_with_other_bytes_is_rejected() {
    let dir = TempDir::new("conflict");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    assert_eq!(write(&mut s, id(1, 2, 3), b"first"), written(false));
    let conflict = rejected(RejectReason::Conflict);
    assert_eq!(write(&mut s, id(1, 2, 3), b"other"), conflict);
    assert_eq!(write(&mut s, id(1, 2, 3), b"longer one"), conflict);
    assert_eq!(read(&mut s, id(1, 2, 3)), Some(b"first".to_vec()));
}

#[test]
fn damaged_large_and_misdirected_writes_are_rejected() {
    let dir = TempDir::new("rejected");
    let mut s = server(dir.path());
    new_block(&mut s, 1);

    let corrupt = Message::WriteTo {
        alloc_id: id(1, 0, 0).as_u128(),
        checksum: allocation_checksum(id(1, 0, 0), b"abc") ^ 1,
        bytes: b"abc".to_vec(),
    };
    assert_eq!(call(&mut s, corrupt), Some(rejected(RejectReason::Corrupt)));

    // A checksum made for another block does not match.
    let wrong_block = Message::WriteTo {
        alloc_id: id(1, 0, 0).as_u128(),
        checksum: allocation_checksum(id(2, 0, 0), b"abc"),
        bytes: b"abc".to_vec(),
    };
    assert_eq!(
        call(&mut s, wrong_block),
        Some(rejected(RejectReason::Corrupt))
    );

    assert_eq!(write(&mut s, id(1, 0, 1), &[1; 256]), written(false));
    assert_eq!(
        write(&mut s, id(1, 0, 2), &[1; 257]),
        rejected(RejectReason::TooLarge)
    );
    assert_eq!(
        write(&mut s, id(9, 0, 0), b"x"),
        rejected(RejectReason::UnknownBlock)
    );
    assert_eq!(read(&mut s, id(1, 0, 0)), None);
}

#[test]
fn the_soft_and_hard_limits() {
    let dir = TempDir::new("limits");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    let config = tiny();
    let mut seq = 0;
    // Below the soft limit: plain acknowledgements.
    loop {
        let before = file_len(&s, 1);
        let reply = write(&mut s, id(1, 0, seq), &[seq as u8 + 1; 90]);
        seq += 1;
        let after = file_len(&s, 1);
        assert_eq!(after, before + ENTRY_HEADER_LEN + 90);
        assert_eq!(reply, written(after >= config.soft_limit));
        if after >= config.soft_limit {
            break;
        }
    }
    // Past it: still stored, always with `full`, until the hard limit.
    loop {
        let before = file_len(&s, 1);
        let reply = write(&mut s, id(1, 0, seq), &[seq as u8 + 1; 90]);
        if before + ENTRY_HEADER_LEN + 90 > config.hard_limit {
            assert_eq!(reply, rejected(RejectReason::Full));
            assert_eq!(file_len(&s, 1), before);
            break;
        }
        assert_eq!(reply, written(true));
        seq += 1;
    }
    // A smaller allocation can still fit, and a repeat of a stored one is still
    // acknowledged.
    let room = config.hard_limit - file_len(&s, 1) - ENTRY_HEADER_LEN;
    assert!(room < 90);
    assert_eq!(
        write(&mut s, id(1, 1, 0), &vec![9; room as usize]),
        written(true)
    );
    assert_eq!(file_len(&s, 1), config.hard_limit);
    assert_eq!(write(&mut s, id(1, 0, 0), &[1; 90]), written(true));
    assert_eq!(
        write(&mut s, id(1, 1, 1), b""),
        rejected(RejectReason::Full)
    );
    for n in 0..seq {
        assert_eq!(read(&mut s, id(1, 0, n)), Some(vec![n as u8 + 1; 90]));
    }
}

#[test]
fn a_reopened_server_has_the_same_blocks() {
    let dir = TempDir::new("reopen");
    let mut rng = Rng::new(2);
    let mut stored = Vec::new();
    {
        let mut s = server(dir.path());
        for block in [3, 1, 2] {
            new_block(&mut s, block);
        }
        for n in 0..30 {
            let id = id(1 + n % 3, 4, n as u32);
            let bytes = rng.bytes_upto(30);
            assert_eq!(write(&mut s, id, &bytes), written(false));
            stored.push((id, bytes));
        }
    }
    let mut s = server(dir.path());
    assert_eq!(s.open_blocks(), vec![1, 2, 3]);
    for (id, bytes) in &stored {
        assert_eq!(read(&mut s, *id).as_ref(), Some(bytes));
        assert_eq!(write(&mut s, *id, bytes), written(false));
    }
    assert_eq!(write(&mut s, id(2, 4, 100), b"more"), written(false));
    assert_eq!(read(&mut s, id(2, 4, 100)), Some(b"more".to_vec()));
}

#[test]
fn a_file_cut_at_any_offset_recovers_to_its_last_whole_entry() {
    let dir = TempDir::new("cut");
    let source = dir.sub("source");
    let mut rng = Rng::new(3);
    let mut entries = Vec::new();
    let path;
    {
        let mut s = server(&source);
        registered(&mut s, 0);
        new_block(&mut s, 7);
        for n in 0..6 {
            let id = id(7, 1, n);
            let bytes = rng.bytes_upto(20);
            assert_eq!(write(&mut s, id, &bytes), written(false));
            entries.push((id, bytes, file_len(&s, 7)));
        }
        path = s.open_path(7);
    }
    let whole = std::fs::read(&path).unwrap();

    for cut in 0..=whole.len() {
        let target = dir.sub(&format!("cut-{cut}"));
        let file = target.join(path.file_name().unwrap());
        std::fs::write(&file, &whole[..cut]).unwrap();

        let mut s = server(&target);
        let kept: Vec<_> = entries.iter().filter(|e| e.2 <= cut as u64).collect();
        let end = kept.last().map_or(HEADER_LEN, |e| e.2);
        assert_eq!(file_len(&s, 7), end, "cut at {cut}");
        for (id, bytes, until) in &entries {
            let want = (*until <= cut as u64).then(|| bytes.clone());
            assert_eq!(read(&mut s, *id), want, "cut at {cut}");
        }
        // The block takes writes again, including the ones that were lost.
        for (id, bytes, _) in &entries {
            assert_eq!(write(&mut s, *id, bytes), written(false), "cut at {cut}");
        }
        // Any cut may have taken acknowledged allocations, so it leaves the block
        // incomplete. A file that ends at the end of an entry was not cut.
        let whole_entries = cut as u64 == HEADER_LEN || entries.iter().any(|e| e.2 == cut as u64);
        assert_eq!(frozen_complete(&mut s, 7), whole_entries, "cut at {cut}");
        drop(s);
        std::fs::remove_dir_all(&target).unwrap();
    }
}

#[test]
fn a_damaged_entry_ends_recovery() {
    let dir = TempDir::new("damaged");
    let path;
    {
        let mut s = server(dir.path());
        registered(&mut s, 0);
        new_block(&mut s, 1);
        assert!(frozen_complete_without_freezing(&s, 1));
        for n in 0..4 {
            assert_eq!(write(&mut s, id(1, 0, n), &[n as u8; 10]), written(false));
        }
        path = s.open_path(1);
    }
    let mut bytes = std::fs::read(&path).unwrap();
    // The last byte of the third entry.
    let at = (HEADER_LEN + 3 * (ENTRY_HEADER_LEN + 10)) as usize - 1;
    bytes[at] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();

    let mut s = server(dir.path());
    assert_eq!(file_len(&s, 1), HEADER_LEN + 2 * (ENTRY_HEADER_LEN + 10));
    assert_eq!(read(&mut s, id(1, 0, 1)), Some(vec![1; 10]));
    assert_eq!(read(&mut s, id(1, 0, 2)), None);
    assert_eq!(read(&mut s, id(1, 0, 3)), None);
    // Acknowledged allocations were cut with the damage: the block is incomplete,
    // and stays so after another restart.
    assert!(!frozen_complete(&mut s, 1));
    drop(s);
    let mut s = server(dir.path());
    assert!(!frozen_complete(&mut s, 1));
}

#[test]
fn a_damaged_last_entry_marks_the_block_incomplete() {
    let dir = TempDir::new("damaged_last");
    let path;
    {
        let mut s = server(dir.path());
        registered(&mut s, 0);
        new_block(&mut s, 1);
        assert!(frozen_complete_without_freezing(&s, 1));
        for n in 0..3 {
            assert_eq!(write(&mut s, id(1, 0, n), &[n as u8; 10]), written(false));
        }
        path = s.open_path(1);
    }
    let mut bytes = std::fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();
    let mut s = server(dir.path());
    assert_eq!(read(&mut s, id(1, 0, 2)), None);
    assert!(!frozen_complete(&mut s, 1));
}

#[test]
fn a_file_with_another_blocks_header_is_an_error() {
    let dir = TempDir::new("bad_header");
    let path;
    {
        let mut s = server(dir.path());
        new_block(&mut s, 1);
        path = s.open_path(1);
    }
    std::fs::rename(&path, dir.path().join("0000000000000002.open")).unwrap();
    let err = BlockServer::open_inline(dir.path(), tiny(), LOOKUP).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn bad_configs_are_rejected() {
    let good = tiny();
    assert_eq!(good.validate(), Ok(()));
    assert_eq!(BlockServerConfig::default().validate(), Ok(()));
    let bad = [
        BlockServerConfig {
            max_allocation: 0,
            ..good.clone()
        },
        BlockServerConfig {
            max_allocation: 4 << 20,
            hard_limit: 64 << 20,
            ..good.clone()
        },
        BlockServerConfig {
            hard_limit: good.soft_limit + u64::from(good.max_allocation) - 1,
            ..good.clone()
        },
        BlockServerConfig {
            soft_limit: HEADER_LEN,
            ..good.clone()
        },
        BlockServerConfig {
            chunk_size: 0,
            ..good.clone()
        },
        BlockServerConfig {
            max_open_files: 0,
            ..good.clone()
        },
    ];
    for config in bad {
        assert!(config.validate().is_err(), "{config:?}");
        let dir = TempDir::new("bad_config");
        let err = BlockServer::open_inline(dir.path(), config, LOOKUP).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

/// Runs a tick at `now` and returns what it sent.
fn tick(server: &mut BlockServer<NoHost>, now: u64) -> Vec<Message> {
    let mut out = Outbox::new();
    server.tick(Time(now), &mut out);
    server.sync().unwrap();
    out.take()
        .into_iter()
        .map(|m| {
            assert_eq!(m.to, LOOKUP);
            m.message
        })
        .collect()
}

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

/// Two clients each send a last allocation to a nearly full block, and two servers
/// receive them in opposite orders.
#[test]
fn the_capacity_race_on_two_servers() {
    for (case, fill_to) in [("leeway", 900u64), ("one_fits", 1100)] {
        let dir = TempDir::new(&format!("race-{case}"));
        let mut a = server(&dir.sub("a"));
        let mut b = server(&dir.sub("b"));
        for s in [&mut a, &mut b] {
            new_block(s, 1);
            let mut seq = 0;
            while file_len(s, 1) + ENTRY_HEADER_LEN + 20 <= fill_to {
                let reply = write(s, id(1, 0, seq), &[1; 20]);
                assert!(matches!(reply, Message::Written { .. }), "{reply:?}");
                seq += 1;
            }
        }
        let x = (id(1, 1, 0), vec![2; 256]);
        let y = (id(1, 2, 0), vec![3; 256]);
        let a_replies = [write(&mut a, x.0, &x.1), write(&mut a, y.0, &y.1)];
        let b_replies = [write(&mut b, y.0, &y.1), write(&mut b, x.0, &x.1)];
        match case {
            "leeway" => {
                for s in [&mut a, &mut b] {
                    assert_eq!(read(s, x.0), Some(x.1.clone()));
                    assert_eq!(read(s, y.0), Some(y.1.clone()));
                }
                assert!(
                    a_replies
                        .iter()
                        .all(|r| matches!(r, Message::Written { .. }))
                );
                assert!(
                    b_replies
                        .iter()
                        .all(|r| matches!(r, Message::Written { .. }))
                );
            }
            _ => {
                // Each server took whichever arrived first and refused the other, so
                // neither client has its allocation on both servers.
                assert_eq!(a_replies[1], rejected(RejectReason::Full));
                assert_eq!(b_replies[1], rejected(RejectReason::Full));
                assert_eq!(read(&mut a, x.0), Some(x.1.clone()));
                assert_eq!(read(&mut a, y.0), None);
                assert_eq!(read(&mut b, y.0), Some(y.1.clone()));
                assert_eq!(read(&mut b, x.0), None);
            }
        }
    }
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

/// Sends `message` from the lookup service and returns every reply.
fn from_lookup_all(server: &mut BlockServer<NoHost>, message: Message) -> Vec<Message> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: LOOKUP,
        request_id: 1,
        message,
    };
    server.handle(envelope, Time(0), &mut out);
    server.sync().unwrap();
    out.take().into_iter().map(|m| m.message).collect()
}

/// Whether an open block is complete, without freezing it.
fn frozen_complete_without_freezing(server: &BlockServer<NoHost>, block_id: u64) -> bool {
    match server.blocks.get(&block_id) {
        Some(Block::Open(block)) => !block.is_incomplete(),
        other => panic!("not an open block: {other:?}"),
    }
}

/// Whether a server says, when frozen, that its list of the block is complete.
fn frozen_complete(server: &mut BlockServer<NoHost>, block_id: u64) -> bool {
    let replies = from_lookup_all(server, Message::Freeze { block_id });
    assert!(!replies.is_empty());
    let flags: Vec<bool> = replies
        .iter()
        .map(|r| match r {
            Message::Frozen { complete, .. } => *complete,
            other => panic!("unexpected reply {other:?}"),
        })
        .collect();
    assert!(flags.iter().all(|&f| f == flags[0]));
    flags[0]
}

/// The ids a server lists when frozen.
fn frozen_ids(server: &mut BlockServer<NoHost>, block_id: u64) -> Vec<u64> {
    let mut pieces = crate::wire::runs::Pieces::default();
    for reply in from_lookup_all(server, Message::Freeze { block_id }) {
        match reply {
            Message::Frozen {
                block_id: b, piece, ..
            } => {
                assert_eq!(b, block_id);
                pieces.add(piece);
            }
            other => panic!("unexpected reply {other:?}"),
        }
    }
    crate::wire::runs::ids_of(&pieces.complete().unwrap()).collect()
}

#[test]
fn a_frozen_block_takes_repeats_but_nothing_new() {
    let dir = TempDir::new("frozen");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    for seq in 0..10 {
        assert_eq!(write(&mut s, id(1, seq % 3, seq), b"x"), written(false));
    }
    let ids = frozen_ids(&mut s, 1);
    assert_eq!(ids.len(), 10);
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
    // A repeat is acknowledged, with `full` so the client moves on.
    assert_eq!(write(&mut s, id(1, 0, 0), b"x"), written(true));
    assert_eq!(
        write(&mut s, id(1, 0, 99), b"new"),
        rejected(RejectReason::NotOpen)
    );
    // Frozen stays frozen across a restart, and a second freeze lists the same ids.
    drop(s);
    let mut s = server(dir.path());
    assert_eq!(
        write(&mut s, id(1, 0, 99), b"new"),
        rejected(RejectReason::NotOpen)
    );
    assert_eq!(frozen_ids(&mut s, 1), ids);
}

#[test]
fn freezing_an_unknown_block_creates_it_empty_and_frozen() {
    let dir = TempDir::new("frozen_unknown");
    let mut s = server(dir.path());
    registered(&mut s, 0);
    assert_eq!(frozen_ids(&mut s, 5), Vec::<u64>::new());
    new_block(&mut s, 5);
    assert_eq!(
        write(&mut s, id(5, 0, 0), b"late"),
        rejected(RejectReason::NotOpen)
    );
    // Its empty list may stand for allocations the server once held, so it is
    // incomplete, across a restart too. A block it did have is complete.
    assert!(!frozen_complete(&mut s, 5));
    new_block(&mut s, 6);
    assert!(frozen_complete(&mut s, 6));
    drop(s);
    let mut s = server(dir.path());
    assert!(!frozen_complete(&mut s, 5));
    assert!(frozen_complete(&mut s, 6));
}

#[test]
fn a_new_block_that_may_have_existed_before_is_incomplete() {
    let dir = TempDir::new("new_block_cut_off");
    let mut s = server(dir.path());
    // Before the server has registered, any block may be one it held before.
    new_block(&mut s, 1);
    assert!(!frozen_complete(&mut s, 1));
    // Blocks below the cut-off existed before; blocks from it on are new.
    registered(&mut s, 5);
    new_block(&mut s, 3);
    assert!(!frozen_complete(&mut s, 3));
    new_block(&mut s, 7);
    assert!(frozen_complete(&mut s, 7));
    // The directory's first cut-off holds, across later registrations and restarts.
    registered(&mut s, 9);
    new_block(&mut s, 8);
    assert!(frozen_complete(&mut s, 8));
    drop(s);
    let mut s = server(dir.path());
    registered(&mut s, 12);
    new_block(&mut s, 10);
    assert_eq!(write(&mut s, id(10, 0, 0), b"acked"), written(false));
    assert!(frozen_complete(&mut s, 10));
    drop(s);

    // The directory is wiped, and the server restarts. A client's `NewBlock` creates
    // block 10 again, empty, and incomplete: the server acknowledged a write to it.
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let mut s = server(dir.path());
    registered(&mut s, 13);
    new_block(&mut s, 10);
    assert!(!frozen_complete(&mut s, 10));
    new_block(&mut s, 13);
    assert!(frozen_complete(&mut s, 13));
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

#[test]
fn a_damaged_length_field_marks_the_block_incomplete() {
    let dir = TempDir::new("damaged_length");
    let path;
    {
        let mut s = server(dir.path());
        registered(&mut s, 0);
        new_block(&mut s, 1);
        for n in 0..3 {
            assert_eq!(write(&mut s, id(1, 0, n), &[n as u8; 10]), written(false));
        }
        path = s.open_path(1);
    }
    // The first entry's length grows, so it seems to run past the end of the file.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[HEADER_LEN as usize + 11] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();
    let mut s = server(dir.path());
    for n in 0..3 {
        assert_eq!(read(&mut s, id(1, 0, n)), None);
    }
    assert!(!frozen_complete(&mut s, 1));
}

#[test]
fn a_block_created_incomplete_stays_so_through_a_crash() {
    for cut in [0u64, 8] {
        let dir = TempDir::new(&format!("create_crash_{cut}"));
        let path;
        {
            let mut s = server(dir.path());
            registered(&mut s, 100);
            // `NewBlock` for a block below the cut-off writes the incomplete bit in
            // the header's first write.
            new_block(&mut s, 6);
            let header = std::fs::read(s.open_path(6)).unwrap();
            assert_eq!(u16::from_le_bytes([header[6], header[7]]), 2);
            // A freeze creates block 5 incomplete too.
            assert!(!frozen_complete(&mut s, 5));
            path = s.open_path(5);
        }
        // A crash before the header reached the disk leaves less than a header.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(cut)
            .unwrap();
        // Recovery makes the block incomplete, and writes the header again with the
        // mark, so it outlasts another restart with nothing else written in between.
        let s = server(dir.path());
        assert!(!frozen_complete_without_freezing(&s, 5), "cut at {cut}");
        drop(s);
        let mut s = server(dir.path());
        registered(&mut s, 100);
        assert!(!frozen_complete(&mut s, 5), "cut at {cut}");
    }
}

#[cfg(windows)]
#[test]
fn a_sealed_file_held_by_another_program_is_kept() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = TempDir::new("sealed_locked");
    let path = dir.path().join(format!("{:016x}.sealed", 3));
    let allocations: Vec<(u64, Vec<u8>)> = (0..20).map(|n| (n, vec![n as u8; 30])).collect();
    write_sealed_file(&path, 3, &allocations, 128);
    let good = std::fs::read(&path).unwrap();
    let checksum = crate::wire::crc32c(&good[..good.len() - 8]);
    let read_sealed = Message::ReadSealed {
        block_id: 3,
        checksum,
        offset: 0,
        length: 50,
    };
    for workers in [0, 2] {
        let mut s = server_with_workers(dir.path(), workers);
        // Another program holds the file with no sharing: the read fails, and so does
        // the check, but not because of what the file holds. The file is kept, and the
        // read is not answered, so the copier asks again rather than reporting it
        // lacks the file.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert_eq!(call(&mut s, read_sealed.clone()), None);
        drop(lock);
        assert_eq!(s.sealed_blocks(), vec![3]);
        assert_eq!(std::fs::read(&path).unwrap(), good);
        assert!(matches!(
            call(&mut s, read_sealed.clone()),
            Some(Message::SealedPiece { .. })
        ));
    }
}

#[test]
fn a_damaged_allocation_found_for_a_builder_marks_the_block_incomplete() {
    let dir = TempDir::new("damaged_for_builder");
    let mut s = server(dir.path());
    registered(&mut s, 0);
    new_block(&mut s, 1);
    assert!(frozen_complete_without_freezing(&s, 1));
    for n in 0..3 {
        assert_eq!(write(&mut s, id(1, 0, n), &[n as u8; 10]), written(false));
    }
    // One byte of the second allocation is damaged while the server runs.
    let path = s.open_path(1);
    let mut bytes = std::fs::read(&path).unwrap();
    let at = (HEADER_LEN + 2 * ENTRY_HEADER_LEN + 10) as usize;
    bytes[at] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();

    let ask = Message::FetchAllocations {
        block_id: 1,
        ids: vec![0, 1, 2],
    };
    match call(&mut s, ask) {
        Some(Message::Allocations { found, missing, .. }) => {
            let ids: Vec<u64> = found.iter().map(|f| f.0).collect();
            assert_eq!(ids, vec![0, 2]);
            assert_eq!(missing, vec![1]);
        }
        other => panic!("unexpected reply {other:?}"),
    }
    assert!(!frozen_complete(&mut s, 1));
    assert_eq!(frozen_ids(&mut s, 1), vec![0, 2]);
}

#[test]
fn an_unreadable_sealed_file_is_set_aside() {
    for workers in [0, 2] {
        an_unreadable_sealed_file_is_set_aside_with(workers);
    }
}

fn an_unreadable_sealed_file_is_set_aside_with(workers: usize) {
    let dir = TempDir::new("unreadable_sealed");
    let path = dir.path().join(format!("{:016x}.sealed", 3));
    let allocations: Vec<(u64, Vec<u8>)> = (0..20).map(|n| (n, vec![n as u8; 30])).collect();
    write_sealed_file(&path, 3, &allocations, 128);
    let length = std::fs::metadata(&path).unwrap().len();
    let checksum = crate::wire::crc32c(&std::fs::read(&path).unwrap()[..length as usize - 8]);
    // The last bytes of the file.
    let read_sealed = Message::ReadSealed {
        block_id: 3,
        checksum,
        offset: length - 50,
        length: 50,
    };

    // A file that reads well is served.
    let mut s = server_with_workers(dir.path(), workers);
    assert!(matches!(
        call(&mut s, read_sealed.clone()),
        Some(Message::SealedPiece { .. })
    ));
    drop(s);

    // Cut short on disk while the server runs, it is checked, set aside, and no
    // longer offered.
    let mut s = server_with_workers(dir.path(), workers);
    assert_eq!(s.sealed_blocks(), vec![3]);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(length / 2)
        .unwrap();
    assert_eq!(call(&mut s, read_sealed), Some(Message::NotFound));
    assert!(s.sealed_blocks().is_empty());
    assert!(path.with_extension("corrupt").exists());
    assert!(!path.exists());
    assert!(!frozen_complete(&mut s, 3));
}

#[test]
fn startup_tidies_the_directory() {
    let dir = TempDir::new("startup_tidy");
    {
        let mut s = server(dir.path());
        new_block(&mut s, 1);
        new_block(&mut s, 2);
        assert_eq!(write(&mut s, id(1, 0, 0), b"one"), written(false));
    }
    let sealed = |n: u64| dir.path().join(format!("{n:016x}.sealed"));
    // Block 1 has a sealed file beside its open one; block 2 a damaged sealed file.
    super::sealed::SealedBlock::build(
        &sealed(1),
        &dir.path().join("tmp"),
        1,
        &[(0, b"one".to_vec())],
        128,
        false,
    )
    .unwrap();
    std::fs::write(sealed(2), b"not a sealed file").unwrap();
    std::fs::rename(
        dir.path().join("0000000000000002.open"),
        dir.path().join("x"),
    )
    .unwrap();
    for leftover in [
        "0000000000000003.build",
        "0000000000000004.fetch",
        "0000000000000003.0000000000000011.build",
        "0000000000000004.0000000000000012.fetch",
    ] {
        std::fs::write(dir.path().join(leftover), b"partial").unwrap();
    }

    let mut s = server(dir.path());
    assert_eq!(s.sealed_blocks(), vec![1]);
    assert!(s.open_blocks().is_empty());
    assert!(!dir.path().join("0000000000000001.open").exists());
    assert!(dir.path().join("0000000000000002.corrupt").exists());
    assert!(!dir.path().join("0000000000000003.build").exists());
    assert!(!dir.path().join("0000000000000004.fetch").exists());
    assert!(
        !dir.path()
            .join("0000000000000003.0000000000000011.build")
            .exists()
    );
    assert!(
        !dir.path()
            .join("0000000000000004.0000000000000012.fetch")
            .exists()
    );
    assert_eq!(read(&mut s, id(1, 0, 0)), Some(b"one".to_vec()));
    assert_eq!(
        write(&mut s, id(1, 0, 1), b"x"),
        rejected(RejectReason::NotOpen)
    );
    let replies = from_lookup_all(&mut s, Message::Freeze { block_id: 1 });
    assert!(matches!(
        replies[..],
        [Message::AlreadySealed { block_id: 1, .. }]
    ));
}

/// Reads of every kind, from more sealed blocks than may be open: each is answered,
/// and the server never holds more than `max_open_files` sealed files open. Clients'
/// reads are done on the server's thread, which keeps the files it reads open: read
/// workers hold none between jobs.
#[test]
fn a_server_keeps_at_most_max_open_files_sealed_files_open() {
    let dir = TempDir::new("open_files");
    let allocations: Vec<(u64, Vec<u8>)> = (0..20).map(|n| (n, vec![n as u8; 30])).collect();
    let path = |block_id: u64| dir.path().join(format!("{block_id:016x}.sealed"));
    for block_id in 1..=5 {
        write_sealed_file(&path(block_id), block_id, &allocations, 128);
    }
    let checksum = |block_id: u64| {
        let bytes = std::fs::read(path(block_id)).unwrap();
        crate::wire::crc32c(&bytes[..bytes.len() - 8])
    };
    let mut s = BlockServer::open_inline(
        dir.path(),
        BlockServerConfig {
            max_open_files: 2,
            read_workers: 0,
            ..tiny()
        },
        LOOKUP,
    )
    .unwrap();
    assert_eq!(s.open_sealed_files(), 0);

    for round in 0..3u64 {
        for block_id in 1..=5 {
            let n = (block_id + round) as u32 % 20;
            assert_eq!(read(&mut s, id(block_id, 0, n)), Some(vec![n as u8; 30]));
            assert!(s.open_sealed_files() <= 2);
            match call(
                &mut s,
                Message::FetchAllocations {
                    block_id,
                    ids: vec![u64::from(n)],
                },
            ) {
                Some(Message::Allocations { found, missing, .. }) => {
                    let found: Vec<(u64, Vec<u8>)> = found
                        .into_iter()
                        .map(|(id, _, bytes)| (id, bytes))
                        .collect();
                    assert_eq!(found, vec![(u64::from(n), vec![n as u8; 30])]);
                    assert!(missing.is_empty());
                }
                other => panic!("unexpected reply {other:?}"),
            }
            assert!(s.open_sealed_files() <= 2);
            let piece = Message::ReadSealed {
                block_id,
                checksum: checksum(block_id),
                offset: 0,
                length: 16,
            };
            assert!(matches!(
                call(&mut s, piece),
                Some(Message::SealedPiece { .. })
            ));
            assert!(s.open_sealed_files() <= 2);
        }
    }
    assert_eq!(s.open_sealed_files(), 2);
    // Dropping a block with an open file deletes it, which Windows refuses while the
    // file is open.
    assert!(from_lookup_all(&mut s, Message::Drop { block_id: 5 }).is_empty());
    assert!(!path(5).exists());
    assert_eq!(s.open_sealed_files(), 1);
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

#[test]
fn drop_deletes_a_block() {
    let dir = TempDir::new("drop");
    let mut s = server(dir.path());
    new_block(&mut s, 1);
    assert_eq!(write(&mut s, id(1, 0, 0), b"x"), written(false));
    // Only the lookup service may drop.
    assert_eq!(call(&mut s, Message::Drop { block_id: 1 }), None);
    assert_eq!(read(&mut s, id(1, 0, 0)), Some(b"x".to_vec()));
    assert!(from_lookup_all(&mut s, Message::Drop { block_id: 1 }).is_empty());
    assert_eq!(read(&mut s, id(1, 0, 0)), None);
    assert!(!s.open_path(1).exists());
}

/// A host that starts no thread, and records the workers it was asked to start and
/// stop, so that a test can play the disk worker.
#[derive(Clone, Default)]
struct PlayedHost(std::sync::Arc<std::sync::Mutex<PlayedWorkers>>);

#[derive(Default)]
struct PlayedWorkers {
    started: Vec<NodeId>,
    stopped: Vec<NodeId>,
}

impl crate::host::WorkerHost for PlayedHost {
    type Endpoint = crate::transport::LocalEndpoint;

    fn start(&self, _body: Box<dyn FnOnce(Self::Endpoint, Self::Endpoint) + Send>) -> NodeId {
        let mut w = self.0.lock().unwrap();
        let id = NodeId(7000 + 2 * w.started.len() as u64);
        w.started.push(id);
        id
    }

    fn stop(&self, worker: NodeId) {
        self.0.lock().unwrap().stopped.push(worker);
    }
}

impl PlayedHost {
    fn started(&self) -> Vec<NodeId> {
        self.0.lock().unwrap().started.clone()
    }

    fn stopped(&self) -> Vec<NodeId> {
        self.0.lock().unwrap().stopped.clone()
    }
}

type Played = BlockServer<PlayedHost>;

/// Reads of sealed blocks on the server's thread, for tests that play only the disk
/// worker.
fn inline_reads() -> BlockServerConfig {
    BlockServerConfig {
        read_workers: 0,
        ..tiny()
    }
}

/// Hands `message` to the server from `from`, then the sync point, and returns what
/// it sends.
fn exchange(
    s: &mut Played,
    from: NodeId,
    request_id: u64,
    message: Message,
    now: u64,
) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from,
        request_id,
        message,
    };
    s.handle(envelope, Time(now), &mut out);
    s.sync().unwrap();
    out.take()
}

fn tick_played(s: &mut Played, now: u64) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    s.tick(Time(now), &mut out);
    s.sync().unwrap();
    out.take()
}

fn sent_to(out: &[Outgoing], node: NodeId) -> Vec<Message> {
    out.iter()
        .filter(|m| m.to == node)
        .map(|m| m.message.clone())
        .collect()
}

/// A server with block `block_id` open, holding three allocations, frozen, and handed
/// the build of all three with no sources. Returns what the last `Build` piece made it
/// send.
fn build_three(s: &mut Played, block_id: u64, stamp: u64, now: u64) -> Vec<Outgoing> {
    exchange(s, CLIENT, 1, Message::NewBlock { block_id }, now);
    for seq in 0..3 {
        let id = id(block_id, 0, seq);
        exchange(s, CLIENT, 1, write_message(id, &[seq as u8 + 1; 40]), now);
    }
    let frozen = exchange(s, LOOKUP, stamp, Message::Freeze { block_id }, now);
    let mut out = Vec::new();
    for m in frozen {
        let Message::Frozen { piece, .. } = m.message else {
            panic!("{m:?}");
        };
        let build = Message::Build {
            block_id,
            attempt: 1,
            sources: Vec::new(),
            piece,
        };
        out = exchange(s, LOOKUP, stamp, build, now);
    }
    out
}

/// Plays the disk worker for the jobs in `out`, and returns its answers as frames from
/// `worker`.
fn play_worker(dir: &Path, worker: NodeId, out: &[Outgoing]) -> Vec<(u64, Message)> {
    let mut disk = super::disk::DiskWorker::new(dir.to_path_buf());
    out.iter()
        .filter(|m| m.to == worker)
        .filter_map(|m| disk.handle(m.message.clone()).map(|a| (m.request_id, a)))
        .flat_map(|(job, answers)| answers.into_iter().map(move |a| (job, a)))
        .collect()
}

fn files_with(dir: &Path, extension: &str) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == extension))
        .collect()
}

/// The server hands the build to its worker and keeps answering reads from the open
/// file. A repeated `Build` changes nothing. Once the worker answers, the server
/// renames the file into place, replaces the open block and answers `Built`.
#[test]
fn a_build_waits_for_the_worker_and_the_server_puts_the_file_in_place() {
    let dir = TempDir::new("disk_build");
    let host = PlayedHost::default();
    let mut s = BlockServer::open(dir.path(), inline_reads(), LOOKUP, host.clone()).unwrap();
    let out = build_three(&mut s, 1, 5, 10);
    let worker = host.started()[0];
    assert!(sent_to(&out, LOOKUP).is_empty(), "{out:?}");
    let jobs = sent_to(&out, worker);
    assert!(!jobs.is_empty());
    assert!(
        jobs.iter()
            .all(|m| matches!(m, Message::BuildSealed { .. }))
    );

    let read = Message::Read {
        alloc_id: id(1, 0, 1).as_u128(),
        neighbours: false,
    };
    let answer = exchange(&mut s, CLIENT, 9, read.clone(), 11);
    assert!(matches!(answer[0].message, Message::Allocation { .. }));
    assert_eq!(s.open_blocks(), vec![1]);

    let answers = play_worker(dir.path(), worker, &out);
    assert_eq!(files_with(dir.path(), "build").len(), 1);
    let mut replies = Vec::new();
    for (job, answer) in &answers {
        replies.extend(exchange(&mut s, worker, *job, answer.clone(), 12));
    }
    assert!(matches!(
        sent_to(&replies, LOOKUP)[..],
        [Message::Built {
            block_id: 1,
            attempt: 1,
            ..
        }]
    ));
    assert_eq!(s.sealed_blocks(), vec![1]);
    assert!(files_with(dir.path(), "build").is_empty());
    assert!(!s.open_path(1).exists());
    let answer = exchange(&mut s, CLIENT, 9, read, 13);
    assert!(matches!(answer[0].message, Message::Allocation { .. }));
    // The same answer again is for no job.
    for (job, answer) in &answers {
        assert!(exchange(&mut s, worker, *job, answer.clone(), 14).is_empty());
    }
}

/// The worker has one job at a time. A job it has not answered is sent again every
/// `retry_interval`. Past `disk_timeout` from when it was handed over, the worker is
/// replaced, the build fails, and the next job goes to the new worker. A late answer
/// from the old worker is ignored.
#[test]
fn one_job_at_a_time_and_a_silent_worker_is_replaced() {
    let dir = TempDir::new("disk_one_at_a_time");
    let host = PlayedHost::default();
    let mut s = BlockServer::open(dir.path(), tiny(), LOOKUP, host.clone()).unwrap();
    let first = build_three(&mut s, 1, 5, 0);
    let second = build_three(&mut s, 2, 6, 0);
    let worker = host.started()[0];
    assert!(!sent_to(&first, worker).is_empty());
    assert!(sent_to(&second, worker).is_empty(), "the second job waits");

    // Sent again after `retry_interval`.
    let again = tick_played(&mut s, 150);
    assert_eq!(sent_to(&again, worker), sent_to(&first, worker));
    // Past `disk_timeout`: replaced, the build fails, and the next job is handed over.
    let out = tick_played(&mut s, 1100);
    assert_eq!(host.stopped(), vec![worker]);
    assert!(sent_to(&out, LOOKUP).contains(&Message::BuildFailed {
        block_id: 1,
        attempt: 1
    }));
    let replacement = host.started()[1];
    let jobs = sent_to(&out, replacement);
    assert!(!jobs.is_empty());
    assert!(
        jobs.iter()
            .all(|m| matches!(m, Message::BuildSealed { block_id: 2, .. }))
    );

    // The old worker's late answer is ignored.
    for (job, answer) in play_worker(dir.path(), worker, &first) {
        assert!(exchange(&mut s, worker, job, answer, 1101).is_empty());
    }
    let mut replies = Vec::new();
    for (job, answer) in play_worker(dir.path(), replacement, &out) {
        replies.extend(exchange(&mut s, replacement, job, answer, 1102));
    }
    assert!(matches!(
        sent_to(&replies, LOOKUP)[..],
        [Message::Built { block_id: 2, .. }]
    ));
    assert_eq!(s.sealed_blocks(), vec![2]);
}

/// A `Freeze` cancels a build the worker has, and deletes its temporary file. The job
/// still counts as the worker's: a new build waits until it answers, and its answer
/// only cleans up. A `Drop` cancels the next build in the same way and deletes the
/// open file.
#[test]
fn a_cancelled_job_only_cleans_up_after_itself() {
    let dir = TempDir::new("disk_cancel");
    let host = PlayedHost::default();
    let mut s = BlockServer::open(dir.path(), tiny(), LOOKUP, host.clone()).unwrap();
    let out = build_three(&mut s, 1, 5, 0);
    let worker = host.started()[0];
    let answers = play_worker(dir.path(), worker, &out);
    assert_eq!(files_with(dir.path(), "build").len(), 1);

    let frozen = exchange(&mut s, LOOKUP, 6, Message::Freeze { block_id: 1 }, 1);
    assert!(files_with(dir.path(), "build").is_empty());
    // A new build waits for the cancelled one to answer.
    let mut waiting = Vec::new();
    for m in &frozen {
        let Message::Frozen { piece, .. } = &m.message else {
            panic!("{m:?}");
        };
        let build = Message::Build {
            block_id: 1,
            attempt: 2,
            sources: Vec::new(),
            piece: piece.clone(),
        };
        waiting.extend(exchange(&mut s, LOOKUP, 6, build, 2));
    }
    assert!(sent_to(&waiting, worker).is_empty(), "{waiting:?}");
    let mut out = Vec::new();
    for (job, answer) in answers {
        out.extend(exchange(&mut s, worker, job, answer, 3));
    }
    assert!(sent_to(&out, LOOKUP).is_empty(), "{out:?}");
    assert!(s.sealed_blocks().is_empty());
    assert!(files_with(dir.path(), "build").is_empty());
    // The new build is handed over once the cancelled one has answered.
    let jobs = sent_to(&out, worker);
    assert!(!jobs.is_empty());
    assert!(
        jobs.iter()
            .all(|m| matches!(m, Message::BuildSealed { block_id: 1, .. }))
    );

    let answers = play_worker(dir.path(), worker, &out);
    assert!(exchange(&mut s, LOOKUP, 7, Message::Drop { block_id: 1 }, 4).is_empty());
    assert!(!s.open_path(1).exists());
    assert!(files_with(dir.path(), "build").is_empty());
    for (job, answer) in answers {
        assert!(exchange(&mut s, worker, job, answer, 5).is_empty());
    }
    assert!(s.sealed_blocks().is_empty() && s.open_blocks().is_empty());
    assert!(files_with(dir.path(), "build").is_empty());
}

/// A copy is written in its own temporary file. Once whole, it goes to the worker to
/// be checked, and pieces that arrive meanwhile are ignored. A repeated `Fetch` of the
/// same version changes only the stamp that `Fetched` echoes. Once the worker answers,
/// the server renames the copy into place.
#[test]
fn a_copy_is_checked_by_the_worker_before_it_is_put_in_place() {
    let dir = TempDir::new("disk_copy");
    let host = PlayedHost::default();
    let path = dir.path().join("server");
    let mut s = BlockServer::open(path, inline_reads(), LOOKUP, host.clone()).unwrap();
    let source = dir.path().join(format!("{:016x}.sealed", 9));
    let allocations: Vec<(u64, Vec<u8>)> = (0..12).map(|n| (n, vec![n as u8; 30])).collect();
    write_sealed_file(&source, 9, &allocations, 128);
    let file = std::fs::read(&source).unwrap();
    let (length, checksum) = (
        file.len() as u64,
        crate::wire::crc32c(&file[..file.len() - 8]),
    );
    let fetch = Message::Fetch {
        block_id: 9,
        from: NodeId(1),
        length,
        checksum,
    };
    let mut out = exchange(&mut s, LOOKUP, 20, fetch.clone(), 0);
    let worker;
    loop {
        let read = out.iter().find(|m| m.to == NodeId(1)).cloned();
        let Some(read) = read else {
            worker = host.started()[0];
            break;
        };
        let Message::ReadSealed { offset, length, .. } = read.message else {
            panic!("{read:?}");
        };
        let bytes = file[offset as usize..(offset + u64::from(length)) as usize].to_vec();
        let piece = Message::SealedPiece {
            block_id: 9,
            offset,
            bytes,
        };
        out = exchange(&mut s, NodeId(1), read.request_id, piece, 1);
    }
    assert!(matches!(
        sent_to(&out, worker)[..],
        [Message::CheckSealed { block_id: 9, .. }]
    ));
    assert_eq!(files_with(&dir.path().join("server"), "fetch").len(), 1);

    let late = Message::SealedPiece {
        block_id: 9,
        offset: 0,
        bytes: file[..10].to_vec(),
    };
    assert!(exchange(&mut s, NodeId(1), 99, late, 2).is_empty());
    assert!(exchange(&mut s, LOOKUP, 21, fetch, 3).is_empty());

    let mut replies = Vec::new();
    for (job, answer) in play_worker(&dir.path().join("server"), worker, &out) {
        replies.extend(exchange(&mut s, worker, job, answer, 4));
    }
    let fetched: Vec<&Outgoing> = replies.iter().filter(|m| m.to == LOOKUP).collect();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].request_id, 21);
    assert!(matches!(
        fetched[0].message,
        Message::Fetched { block_id: 9, .. }
    ));
    assert_eq!(s.sealed_blocks(), vec![9]);
    assert!(files_with(&dir.path().join("server"), "fetch").is_empty());
    for (id, bytes) in &allocations {
        assert_eq!(
            read(&mut s, AllocId::from_local(9, *id)).as_ref(),
            Some(bytes)
        );
    }
}

/// The pieces of the id list of block `block_id`'s three allocations, as a builder is
/// given them, without freezing the block.
fn three_ids_of(block_id: u64) -> Vec<crate::wire::runs::Piece> {
    let ids = (0..3).map(|seq| AllocId::from_u128(id(block_id, 0, seq).as_u128()).local());
    crate::wire::runs::pieces(&crate::wire::runs::runs_from_ids(ids))
}

fn build_pieces(
    s: &mut Played,
    block_id: u64,
    attempt: u64,
    pieces: &[crate::wire::runs::Piece],
    now: u64,
) -> Vec<Outgoing> {
    let mut out = Vec::new();
    for piece in pieces {
        let build = Message::Build {
            block_id,
            attempt,
            sources: Vec::new(),
            piece: piece.clone(),
        };
        out.extend(exchange(s, LOOKUP, 5, build, now));
    }
    out
}

/// Copies the sealed file `file` of `block_id` from server 1 until the copy is whole,
/// and returns what the last piece made the server send.
fn copy_whole(s: &mut Played, block_id: u64, file: &[u8], stamp: u64, now: u64) -> Vec<Outgoing> {
    let fetch = Message::Fetch {
        block_id,
        from: NodeId(1),
        length: file.len() as u64,
        checksum: crate::wire::crc32c(&file[..file.len() - 8]),
    };
    let mut out = exchange(s, LOOKUP, stamp, fetch, now);
    loop {
        let Some(read) = out.iter().find(|m| m.to == NodeId(1)).cloned() else {
            return out;
        };
        let Message::ReadSealed { offset, length, .. } = read.message else {
            panic!("{read:?}");
        };
        let bytes = file[offset as usize..(offset + u64::from(length)) as usize].to_vec();
        let piece = Message::SealedPiece {
            block_id,
            offset,
            bytes,
        };
        out = exchange(s, NodeId(1), read.request_id, piece, now);
    }
}

/// A sealed file of `block_id` written elsewhere, as another server would hold it.
fn sealed_bytes(dir: &Path, block_id: u64, fill: u8) -> Vec<u8> {
    let path = dir.join(format!("elsewhere-{block_id:016x}.sealed"));
    let allocations: Vec<(u64, Vec<u8>)> = (0..12).map(|n| (n, vec![fill; 30])).collect();
    write_sealed_file(&path, block_id, &allocations, 128);
    std::fs::read(&path).unwrap()
}

/// While the worker has a build: a `Build` with a later attempt cancels it, and waits
/// for it to answer before its own job is handed over, and `Allocations` change
/// nothing. While the worker checks a copy: a `Fetch` of another version cancels the
/// check, deletes the copy and starts the new one at once, and the check's answer only
/// cleans up.
#[test]
fn a_later_attempt_or_another_version_cancels_the_workers_job() {
    let dir = TempDir::new("disk_cancel_more");
    let host = PlayedHost::default();
    let mut s = BlockServer::open(dir.path().join("server"), tiny(), LOOKUP, host.clone()).unwrap();
    let first = build_three(&mut s, 1, 5, 0);
    let worker = host.started()[0];
    let answers = play_worker(&dir.path().join("server"), worker, &first);
    let again = build_pieces(&mut s, 1, 2, &three_ids_of(1), 1);
    assert!(sent_to(&again, worker).is_empty(), "{again:?}");
    assert!(files_with(&dir.path().join("server"), "build").is_empty());
    let allocations = Message::Allocations {
        block_id: 1,
        found: Vec::new(),
        missing: vec![0],
    };
    assert!(exchange(&mut s, NodeId(2), 3, allocations, 1).is_empty());
    let mut out = Vec::new();
    for (job, answer) in answers {
        out.extend(exchange(&mut s, worker, job, answer, 2));
    }
    assert!(sent_to(&out, LOOKUP).is_empty(), "{out:?}");
    let jobs = sent_to(&out, worker);
    assert!(!jobs.is_empty());
    assert!(
        jobs.iter()
            .all(|m| matches!(m, Message::BuildSealed { block_id: 1, .. }))
    );
    let mut replies = Vec::new();
    for (job, answer) in play_worker(&dir.path().join("server"), worker, &out) {
        replies.extend(exchange(&mut s, worker, job, answer, 3));
    }
    assert!(matches!(
        sent_to(&replies, LOOKUP)[..],
        [Message::Built { attempt: 2, .. }]
    ));

    // A copy of block 9, checked by the worker, then a `Fetch` of another version.
    let old = sealed_bytes(dir.path(), 9, 1);
    let new = sealed_bytes(dir.path(), 9, 2);
    let out = copy_whole(&mut s, 9, &old, 10, 4);
    assert!(matches!(
        sent_to(&out, worker)[..],
        [Message::CheckSealed { .. }]
    ));
    let check = play_worker(&dir.path().join("server"), worker, &out);
    let fetch = Message::Fetch {
        block_id: 9,
        from: NodeId(1),
        length: new.len() as u64,
        checksum: crate::wire::crc32c(&new[..new.len() - 8]),
    };
    let started = exchange(&mut s, LOOKUP, 11, fetch, 5);
    assert!(matches!(
        sent_to(&started, NodeId(1))[..],
        [Message::ReadSealed { offset: 0, .. }]
    ));
    // Only the new copy's file is left.
    assert_eq!(files_with(&dir.path().join("server"), "fetch").len(), 1);
    for (job, answer) in check {
        assert!(sent_to(&exchange(&mut s, worker, job, answer, 6), LOOKUP).is_empty());
    }
    assert_eq!(files_with(&dir.path().join("server"), "fetch").len(), 1);
    assert_eq!(s.sealed_blocks(), vec![1]);
}

/// A copy whose check the worker has, and a build of the same block waiting behind
/// it: once the copy is in place, the build is given up, and its job never goes to the
/// worker.
#[test]
fn a_copy_that_lands_first_gives_up_a_waiting_build() {
    let dir = TempDir::new("disk_copy_first");
    let host = PlayedHost::default();
    let server = dir.path().join("server");
    let mut s = BlockServer::open(&server, tiny(), LOOKUP, host.clone()).unwrap();
    exchange(&mut s, CLIENT, 1, Message::NewBlock { block_id: 1 }, 0);
    for seq in 0..3 {
        let id = id(1, 0, seq);
        exchange(
            &mut s,
            CLIENT,
            1,
            write_message(id, &[seq as u8 + 1; 40]),
            0,
        );
    }
    let file = sealed_bytes(dir.path(), 1, 7);
    let out = copy_whole(&mut s, 1, &file, 10, 1);
    let worker = host.started()[0];
    let check = play_worker(&server, worker, &out);
    // A build without a freeze, as after a restart: its job waits behind the check.
    let waiting = build_pieces(&mut s, 1, 1, &three_ids_of(1), 2);
    assert!(sent_to(&waiting, worker).is_empty(), "{waiting:?}");
    let mut out = Vec::new();
    for (job, answer) in check {
        out.extend(exchange(&mut s, worker, job, answer, 3));
    }
    assert!(matches!(
        sent_to(&out, LOOKUP)[..],
        [Message::Fetched { block_id: 1, .. }]
    ));
    assert!(sent_to(&out, worker).is_empty(), "{out:?}");
    assert_eq!(s.sealed_blocks(), vec![1]);
    assert!(sent_to(&tick_played(&mut s, 2000), worker).is_empty());
}

/// Writes a sealed file of block `block_id` with 20 allocations of 30 bytes, in chunks
/// of 128 bytes, and returns its bytes.
fn plant_sealed(dir: &Path, block_id: u64) -> Vec<u8> {
    let path = block_path(dir, block_id, SEALED_EXTENSION);
    let allocations: Vec<(u64, Vec<u8>)> = (0..20).map(|n| (n, vec![n as u8 + 1; 30])).collect();
    write_sealed_file(&path, block_id, &allocations, 128);
    std::fs::read(&path).unwrap()
}

/// Reads allocation `seq` of `block_id` without its neighbours, and returns the reply.
fn read_alone<H: crate::host::WorkerHost>(
    s: &mut BlockServer<H>,
    block_id: u64,
    seq: u32,
) -> Message {
    let message = Message::Read {
        alloc_id: id(block_id, 0, seq).as_u128(),
        neighbours: false,
    };
    call(s, message).expect("answered")
}

/// A version 2 file whose chunk bytes are damaged: startup reads only the metadata,
/// so the server starts with the block, serves its other chunks, and passes on the
/// damaged one as it is stored, for the client to find the damage. The scrub, at the
/// first tick, then sets the file aside.
#[test]
fn a_damaged_chunk_is_served_as_it_is_until_the_scrub_sets_the_file_aside() {
    let dir = TempDir::new("scrub_chunk");
    let whole = plant_sealed(dir.path(), 3);
    let path = block_path(dir.path(), 3, SEALED_EXTENSION);
    let (chunks, _) = super::sealed::chunks_and_checksum(&whole);
    let mut bytes = whole.clone();
    // A byte inside the first chunk.
    bytes[chunks.start + 20] ^= 0x10;
    std::fs::write(&path, &bytes).unwrap();

    let mut s = server(dir.path());
    assert_eq!(s.sealed_blocks(), vec![3]);
    assert_eq!(s.scrubs_left(), 1);
    // The last allocation is in another chunk, and reads well.
    assert_eq!(read(&mut s, id(3, 0, 19)), Some(vec![20; 30]));
    match read_alone(&mut s, 3, 0) {
        Message::Chunk {
            checksum, bytes, ..
        } => assert_ne!(crate::wire::crc32c(&bytes), checksum),
        other => panic!("{other:?}"),
    }
    let sent = tick(&mut s, 0);
    // The registration went out before the scrub ran, with the block in it.
    assert!(
        matches!(&sent[..], [Message::RegisterServer { blocks }] if blocks.len() == 1),
        "{sent:?}"
    );
    assert!(s.sealed_blocks().is_empty());
    assert_eq!(s.scrubs_left(), 0);
    assert!(path.with_extension(CORRUPT_EXTENSION).exists());
    assert!(!path.exists());
    assert_eq!(read_alone(&mut s, 3, 19), Message::NotFound);
    drop(s);

    // A server already registered when its scrub sets a file aside registers again at
    // its next tick, without the block, so that the lookup service has the copy
    // repaired.
    std::fs::rename(path.with_extension(CORRUPT_EXTENSION), &path).unwrap();
    let mut s = server(dir.path());
    registered(&mut s, 0);
    assert!(tick(&mut s, 50).is_empty(), "the scrub sets the file aside");
    assert!(s.sealed_blocks().is_empty());
    let again = tick(&mut s, 60);
    assert!(
        matches!(&again[..], [Message::RegisterServer { blocks }] if blocks.is_empty()),
        "{again:?}"
    );
}

/// A file damaged in any byte of its header, chunk table or footer is set aside at
/// startup, except in the four bytes of the file checksum, which the
/// metadata checksum cannot cover: those are found by the scrub.
#[test]
fn damage_outside_the_chunks_is_set_aside_at_startup_and_the_file_checksum_by_the_scrub() {
    let dir = TempDir::new("scrub_metadata");
    let whole = plant_sealed(dir.path(), 3);
    let path = block_path(dir.path(), 3, SEALED_EXTENSION);
    let corrupt = path.with_extension(CORRUPT_EXTENSION);
    let (chunks, file_checksum) = super::sealed::chunks_and_checksum(&whole);
    for at in (0..whole.len()).filter(|at| !chunks.contains(at)) {
        let _ = std::fs::remove_file(&corrupt);
        let mut bytes = whole.clone();
        bytes[at] ^= 0x10;
        std::fs::write(&path, &bytes).unwrap();
        let mut s = server(dir.path());
        if file_checksum.contains(&at) {
            assert_eq!(s.sealed_blocks(), vec![3], "byte {at}");
            tick(&mut s, 0);
        }
        assert!(s.sealed_blocks().is_empty(), "byte {at}");
        assert!(corrupt.exists() && !path.exists(), "byte {at}");
    }
}

/// The scrub hands the worker one file at a time, only while it has no other job,
/// and waits `length / scrub_rate` after each. A file the worker could not read is
/// kept, and a block dropped while its file was scrubbed has its file deleted again
/// when the answer comes.
#[test]
fn the_scrub_takes_one_file_at_a_time_at_its_rate() {
    let dir = TempDir::new("scrub_paced");
    let server_dir = dir.path().join("server");
    std::fs::create_dir_all(&server_dir).unwrap();
    let length = plant_sealed(&server_dir, 1).len() as u64;
    for block_id in [2, 3] {
        plant_sealed(&server_dir, block_id);
    }
    let host = PlayedHost::default();
    // One file a second.
    let config = BlockServerConfig {
        scrub_rate: length,
        ..tiny()
    };
    let mut s = BlockServer::open(&server_dir, config, LOOKUP, host.clone()).unwrap();
    let scrubs = |out: &[Outgoing], worker: NodeId| -> Vec<u64> {
        sent_to(out, worker)
            .into_iter()
            .map(|m| match m {
                Message::ScrubSealed { block_id, .. } => block_id,
                other => panic!("{other:?}"),
            })
            .collect()
    };

    let first = tick_played(&mut s, 0);
    let worker = host.started()[0];
    assert_eq!(scrubs(&first, worker), vec![1]);
    assert!(scrubs(&tick_played(&mut s, 50), worker).is_empty());
    // The worker could not read it: kept.
    let job = first.iter().find(|m| m.to == worker).unwrap().request_id;
    let failed = Message::SealedBuilt {
        job,
        outcome: crate::wire::disk::DiskOutcome::Failed,
    };
    assert!(exchange(&mut s, worker, job, failed, 60).is_empty());
    assert_eq!(s.sealed_blocks(), vec![1, 2, 3]);
    // Not before a second has passed since it started.
    assert!(scrubs(&tick_played(&mut s, 900), worker).is_empty());
    let second = tick_played(&mut s, 1000);
    assert_eq!(scrubs(&second, worker), vec![2]);

    // Block 2 is dropped while the worker reads it, and its file is deleted again
    // when the answer comes.
    exchange(&mut s, LOOKUP, 50, Message::Drop { block_id: 2 }, 1010);
    let sealed_2 = block_path(&server_dir, 2, SEALED_EXTENSION);
    std::fs::write(&sealed_2, b"left behind").unwrap();
    for (job, answer) in play_worker(&server_dir, worker, &second) {
        assert!(exchange(&mut s, worker, job, answer, 1020).is_empty());
    }
    assert!(!sealed_2.exists());
    assert_eq!(s.sealed_blocks(), vec![1, 3]);

    // A build goes first: no scrub while the worker has it.
    let build = build_three(&mut s, 9, 60, 2000);
    assert!(scrubs(&tick_played(&mut s, 2000), worker).is_empty());
    for (job, answer) in play_worker(&server_dir, worker, &build) {
        exchange(&mut s, worker, job, answer, 2010);
    }
    let third = tick_played(&mut s, 2020);
    assert_eq!(scrubs(&third, worker), vec![3]);
    for (job, answer) in play_worker(&server_dir, worker, &third) {
        exchange(&mut s, worker, job, answer, 2030);
    }
    assert_eq!(s.sealed_blocks(), vec![1, 3, 9]);
    assert_eq!(s.scrubs_left(), 0);
    assert!(sent_to(&tick_played(&mut s, 9000), worker).is_empty());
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
    let (chunks, _) = super::sealed::chunks_and_checksum(&whole);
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

mod reads;
