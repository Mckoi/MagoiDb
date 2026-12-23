//! The group of an open block: which clients may write to it, and what a crash leaves of it.

use super::support::{LOOKUP, call, file_len, frozen_complete, id, read, registered, server};
use crate::block_server::open::HEADER_LEN;
use crate::block_server::*;
use crate::test_support::{NoHost, TempDir};
use crate::wire::NO_GROUP;

fn new_block(s: &mut BlockServer<NoHost>, block_id: u64, group: u32) -> Option<Message> {
    call(s, Message::NewBlock { block_id, group })
}

fn write(s: &mut BlockServer<NoHost>, id: AllocId, group: u32, bytes: &[u8]) -> Option<Message> {
    let message = Message::WriteTo {
        alloc_id: id.as_u128(),
        group,
        checksum: allocation_checksum(id, bytes),
        bytes: bytes.to_vec(),
    };
    call(s, message)
}

const WRONG: Option<Message> = Some(Message::Rejected {
    reason: RejectReason::WrongGroup,
});

const STORED: Option<Message> = Some(Message::Written { full: false });

/// A block refuses a write for another group, or for no group, and stores nothing of it.
/// The same holds after a restart.
#[test]
fn a_block_takes_writes_for_its_own_group_alone() {
    let dir = TempDir::new("group_guard");
    let mut s = server(dir.path());
    assert_eq!(new_block(&mut s, 1, 7), Some(Message::Ok));
    for restarted in [false, true] {
        if restarted {
            drop(s);
            s = server(dir.path());
        }
        let len = file_len(&s, 1);
        for group in [NO_GROUP, 6, 8] {
            assert_eq!(new_block(&mut s, 1, group), WRONG);
            assert_eq!(write(&mut s, id(1, 0, 9), group, b"other"), WRONG);
        }
        assert_eq!(file_len(&s, 1), len);
        assert_eq!(read(&mut s, id(1, 0, 9)), None);
        assert_eq!(new_block(&mut s, 1, 7), Some(Message::Ok));
        let own = id(1, 0, u32::from(restarted));
        assert_eq!(write(&mut s, own, 7, b"own"), STORED);
        assert_eq!(read(&mut s, own), Some(b"own".to_vec()));
    }
}

/// A file torn while it was created has lost its group. The first client that names one sets
/// it for good, and the block takes writes again. This holds wherever the file was cut.
#[test]
fn a_block_torn_as_it_was_created_takes_the_group_named_first() {
    let dir = TempDir::new("group_torn");
    let whole = {
        let mut s = server(dir.path());
        new_block(&mut s, 1, 7);
        std::fs::read(s.open_path(1)).unwrap()
    };
    assert_eq!(whole.len() as u64, HEADER_LEN);
    for cut in 0..whole.len() {
        let target = dir.sub(&format!("cut-{cut}"));
        let mut s = server(&target);
        let path = s.open_path(1);
        drop(s);
        std::fs::write(&path, &whole[..cut]).unwrap();
        s = server(&target);
        registered(&mut s, 0);
        let first = if cut % 2 == 0 {
            new_block(&mut s, 1, 3)
        } else {
            write(&mut s, id(1, 0, 0), 3, b"first")
        };
        assert!(matches!(first, Some(Message::Ok | Message::Written { .. })));
        assert_eq!(write(&mut s, id(1, 0, 1), 7, b"late"), WRONG, "cut {cut}");
        drop(s);
        s = server(&target);
        assert_eq!(new_block(&mut s, 1, 7), WRONG, "cut {cut}");
        assert_eq!(write(&mut s, id(1, 0, 2), 3, b"again"), STORED, "cut {cut}");
        assert!(!frozen_complete(&mut s, 1));
    }
}

/// A block that a freeze creates takes no writes of any group.
#[test]
fn a_block_created_by_a_freeze_is_of_no_known_group() {
    let dir = TempDir::new("group_freeze");
    let mut s = server(dir.path());
    let mut out = Outbox::new();
    let freeze = Envelope {
        from: LOOKUP,
        request_id: 1,
        message: Message::Freeze { block_id: 1 },
    };
    s.handle(freeze, Time(0), &mut out);
    s.sync().unwrap();
    assert_eq!(new_block(&mut s, 1, 7), Some(Message::Ok));
    let refused = write(&mut s, id(1, 0, 0), 7, b"late");
    let reason = RejectReason::NotOpen;
    assert_eq!(refused, Some(Message::Rejected { reason }));
}
