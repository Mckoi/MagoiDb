//! Writes to open blocks: repeats, damage, the soft and hard limits, and bad configs.

use super::support::{
    LOOKUP, call, file_len, id, new_block, read, rejected, server, write, written,
};
use crate::block_server::open::{ENTRY_HEADER_LEN, HEADER_LEN};
use crate::block_server::*;
use crate::test_support::{Rng, TempDir, tiny_server_config as tiny};
use crate::wire::NO_GROUP;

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
        group: NO_GROUP,
    };
    assert_eq!(call(&mut s, corrupt), Some(rejected(RejectReason::Corrupt)));

    // A checksum made for another block does not match.
    let wrong_block = Message::WriteTo {
        alloc_id: id(1, 0, 0).as_u128(),
        checksum: allocation_checksum(id(2, 0, 0), b"abc"),
        bytes: b"abc".to_vec(),
        group: NO_GROUP,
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
