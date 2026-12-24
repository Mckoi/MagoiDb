//! Sealed files on disk: kept, set aside, tidied at startup, held open and dropped.

use super::support::{
    LOOKUP, call, from_lookup_all, frozen_complete, frozen_complete_without_freezing, frozen_ids,
    id, new_block, read, registered, rejected, server, write, written,
};
use crate::block_server::open::{ENTRY_HEADER_LEN, HEADER_LEN};
use crate::block_server::*;
use crate::test_support::{NoHost, TempDir, tiny_server_config as tiny};

/// A server whose reads of sealed blocks go through `workers` read workers, each job
/// done at once in the handler, or with none on the server's thread.
fn server_with_workers(dir: &Path, workers: usize) -> BlockServer<NoHost> {
    let config = BlockServerConfig {
        read_workers: workers,
        ..tiny()
    };
    BlockServer::open_inline(dir, config, LOOKUP).unwrap()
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
    crate::block_server::sealed::SealedBlock::build(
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
    let dropped = Message::Dropped { block_id: 5 };
    assert_eq!(
        from_lookup_all(&mut s, Message::Drop { block_id: 5 }),
        [dropped]
    );
    assert!(!path(5).exists());
    assert_eq!(s.open_sealed_files(), 1);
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
    let dropped = Message::Dropped { block_id: 1 };
    assert_eq!(
        from_lookup_all(&mut s, Message::Drop { block_id: 1 }),
        [dropped]
    );
    assert_eq!(read(&mut s, id(1, 0, 0)), None);
    assert!(!s.open_path(1).exists());
}
