//! Tests of one block server, driven by calling its handler directly.

use super::open::{ENTRY_HEADER_LEN, HEADER_LEN};
use super::*;
use crate::test_support::{Rng, TempDir, tiny_server_config as tiny};

const CLIENT: NodeId = NodeId(100);
const LOOKUP: NodeId = NodeId::LOOKUP;

fn server(dir: &Path) -> BlockServer {
    BlockServer::open(dir, tiny(), LOOKUP).unwrap()
}

/// The lookup service accepts the server's registration. Blocks with ids below
/// `existing_below` already existed.
fn registered(server: &mut BlockServer, existing_below: u64) {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: LOOKUP,
        request_id: 1,
        message: Message::ServerRegistered { existing_below },
    };
    server.handle(envelope, Time(0), &mut out);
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
fn call(server: &mut BlockServer, message: Message) -> Option<Message> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: CLIENT,
        request_id: 7,
        message,
    };
    server.handle(envelope, Time(0), &mut out);
    let mut replies = out.take();
    assert!(replies.len() <= 1, "{replies:?}");
    replies.pop().map(|m| {
        assert_eq!((m.to, m.request_id), (CLIENT, 7));
        m.message
    })
}

fn new_block(server: &mut BlockServer, block_id: u64) {
    assert_eq!(
        call(server, Message::NewBlock { block_id }),
        Some(Message::Ok)
    );
}

fn write(server: &mut BlockServer, id: AllocId, bytes: &[u8]) -> Message {
    let message = Message::WriteTo {
        alloc_id: id.as_u128(),
        checksum: allocation_checksum(id, bytes),
        bytes: bytes.to_vec(),
    };
    call(server, message).expect("a write is always answered")
}

fn read(server: &mut BlockServer, id: AllocId) -> Option<Vec<u8>> {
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

fn rejected(reason: RejectReason) -> Message {
    Message::Rejected { reason }
}

fn file_len(server: &BlockServer, block_id: u64) -> u64 {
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
    let err = BlockServer::open(dir.path(), tiny(), LOOKUP).unwrap_err();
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
    ];
    for config in bad {
        assert!(config.validate().is_err(), "{config:?}");
        let dir = TempDir::new("bad_config");
        let err = BlockServer::open(dir.path(), config, LOOKUP).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

/// Runs a tick at `now` and returns what it sent.
fn tick(server: &mut BlockServer, now: u64) -> Vec<Message> {
    let mut out = Outbox::new();
    server.tick(Time(now), &mut out);
    out.take()
        .into_iter()
        .map(|m| {
            assert_eq!(m.to, LOOKUP);
            m.message
        })
        .collect()
}

fn from_lookup(server: &mut BlockServer, message: Message, now: u64) -> Vec<Message> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: LOOKUP,
        request_id: 1,
        message,
    };
    server.handle(envelope, Time(now), &mut out);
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
        let mut s = BlockServer::open(dir.path(), config.clone(), LOOKUP).unwrap();
        new_block(&mut s, 1);
        assert_eq!(write(&mut s, id(1, 0, 0), b"synced"), written(false));
        assert_eq!(write(&mut s, id(1, 0, 1), b"twice"), written(false));
    }
    let mut s = BlockServer::open(dir.path(), config, LOOKUP).unwrap();
    assert_eq!(read(&mut s, id(1, 0, 0)), Some(b"synced".to_vec()));
    assert_eq!(read(&mut s, id(1, 0, 1)), Some(b"twice".to_vec()));
}

/// Sends `message` from the lookup service and returns every reply.
fn from_lookup_all(server: &mut BlockServer, message: Message) -> Vec<Message> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: LOOKUP,
        request_id: 1,
        message,
    };
    server.handle(envelope, Time(0), &mut out);
    out.take().into_iter().map(|m| m.message).collect()
}

/// Whether an open block is complete, without freezing it.
fn frozen_complete_without_freezing(server: &BlockServer, block_id: u64) -> bool {
    match server.blocks.get(&block_id) {
        Some(Block::Open(block)) => !block.is_incomplete(),
        other => panic!("not an open block: {other:?}"),
    }
}

/// Whether a server says, when frozen, that its list of the block is complete.
fn frozen_complete(server: &mut BlockServer, block_id: u64) -> bool {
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
fn frozen_ids(server: &mut BlockServer, block_id: u64) -> Vec<u64> {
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
    let register = out.take().pop().expect("a registration");
    let stale = Envelope {
        from: LOOKUP,
        request_id: (1000 << 20) + 1,
        message: Message::ServerRegistered { existing_below: 1 },
    };
    let mut out = Outbox::new();
    s.handle(stale, Time(2001), &mut out);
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
    let mut s = server(dir.path());
    // Another program holds the file with no sharing: the read fails, and so does
    // the check, but not because of what the file holds. The file is kept, and the
    // read is not answered, so the copier asks again rather than reporting it lacks
    // the file.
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
        call(&mut s, read_sealed),
        Some(Message::SealedPiece { .. })
    ));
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
    let mut s = server(dir.path());
    assert!(matches!(
        call(&mut s, read_sealed.clone()),
        Some(Message::SealedPiece { .. })
    ));
    drop(s);

    // Cut short on disk while the server runs, it is checked, set aside, and no
    // longer offered.
    let mut s = server(dir.path());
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
    for leftover in ["0000000000000003.build", "0000000000000004.fetch"] {
        std::fs::write(dir.path().join(leftover), b"partial").unwrap();
    }

    let mut s = server(dir.path());
    assert_eq!(s.sealed_blocks(), vec![1]);
    assert!(s.open_blocks().is_empty());
    assert!(!dir.path().join("0000000000000001.open").exists());
    assert!(dir.path().join("0000000000000002.corrupt").exists());
    assert!(!dir.path().join("0000000000000003.build").exists());
    assert!(!dir.path().join("0000000000000004.fetch").exists());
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
