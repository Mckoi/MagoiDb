//! Recovery of an open block's file when the server opens: cut files, damaged
//! entries and another block's header.

use super::support::{
    LOOKUP, file_len, frozen_complete, frozen_complete_without_freezing, id, new_block, read,
    registered, server, write, written,
};
use crate::block_server::open::{ENTRY_HEADER_LEN, HEADER_LEN};
use crate::block_server::*;
use crate::test_support::{Rng, TempDir, tiny_server_config as tiny};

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
