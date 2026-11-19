//! Freezing a block, and the flags that say a block may lack allocations.

use super::support::{
    frozen_complete, frozen_complete_without_freezing, frozen_ids, id, new_block, read, registered,
    rejected, server, write, written,
};
use crate::block_server::open::HEADER_LEN;
use crate::block_server::*;
use crate::test_support::TempDir;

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
