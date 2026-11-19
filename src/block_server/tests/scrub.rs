//! Damage in sealed files, and the scrub that finds it.

use super::support::{
    LOOKUP, PlayedHost, build_three, call, exchange, id, plant_sealed, play_worker, read,
    registered, sent_to, server, tick, tick_played,
};
use crate::block_server::*;
use crate::service::Outgoing;
use crate::test_support::{TempDir, tiny_server_config as tiny};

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
    let (chunks, _) = crate::block_server::sealed::chunks_and_checksum(&whole);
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
    let (chunks, file_checksum) = crate::block_server::sealed::chunks_and_checksum(&whole);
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
