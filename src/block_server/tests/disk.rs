//! The disk worker, played by the test: builds, checked copies and cancelled jobs.

use super::support::{
    CLIENT, LOOKUP, Played, PlayedHost, build_three, exchange, id, play_worker, read, sent_to,
    tick_played, write_message,
};
use crate::block_server::*;
use crate::service::Outgoing;
use crate::test_support::{TempDir, tiny_server_config as tiny};
use crate::wire::NO_GROUP;

/// Reads of sealed blocks on the server's thread, for tests that play only the disk
/// worker.
fn inline_reads() -> BlockServerConfig {
    BlockServerConfig {
        read_workers: 0,
        ..tiny()
    }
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
    let out = exchange(&mut s, LOOKUP, 7, Message::Drop { block_id: 1 }, 4);
    assert_eq!(sent_to(&out, LOOKUP), [Message::Dropped { block_id: 1 }]);
    assert_eq!(out.len(), 1);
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
    exchange(
        &mut s,
        CLIENT,
        1,
        Message::NewBlock {
            block_id: 1,
            group: NO_GROUP,
        },
        0,
    );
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
