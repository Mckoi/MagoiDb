//! Tests of the read workers: reads of sealed blocks done off the service thread.

use std::fs::File;
use std::io::Read;

use super::super::reads::ClientReply;
use super::support::{
    CLIENT, LOOKUP, Played, PlayedHost, exchange, id, plant_sealed, sent_to, tick_played,
    write_message,
};
use crate::block_server::*;
use crate::service::Outgoing;
use crate::test_support::{TempDir, tiny_server_config as tiny};
use crate::wire::NO_GROUP;
use crate::wire::disk::{ReadOutcome, ReadTask};

/// A read worker opens a sealed file for each job, and the server renames, replaces
/// and deletes sealed files without waiting for the reads under way. So every one of
/// those must work while another handle holds the file open, and a held handle must
/// go on reading the file it opened. On Windows this rests on the standard library
/// opening files with `FILE_SHARE_DELETE`.
#[test]
fn a_sealed_file_can_be_set_aside_replaced_and_deleted_while_a_reader_holds_it() {
    let dir = TempDir::new("held_sealed_file");
    let path = dir.path().join("0000000000000001.sealed");
    let put = |name: &str, bytes: &[u8]| {
        let tmp = dir.path().join(name);
        std::fs::write(&tmp, bytes).unwrap();
        tmp
    };
    let read_all = |mut file: &File| {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    };

    // Set aside while held, as a scrub or a failed read does.
    std::fs::rename(put("a.build", b"first"), &path).unwrap();
    let first = File::open(&path).unwrap();
    std::fs::rename(&path, path.with_extension("corrupt")).unwrap();

    // A copy put in place, then replaced by another while held, as a fetch does.
    std::fs::rename(put("b.fetch", b"second"), &path).unwrap();
    let second = File::open(&path).unwrap();
    std::fs::rename(put("c.fetch", b"third"), &path).unwrap();

    // Deleted while held, as a drop does, and the name made again at once.
    let third = File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(put("d.fetch", b"fourth"), &path).unwrap();

    assert_eq!(read_all(&first), b"first");
    assert_eq!(read_all(&second), b"second");
    assert_eq!(read_all(&third), b"third");
    assert_eq!(std::fs::read(&path).unwrap(), b"fourth");
    assert_eq!(
        std::fs::read(path.with_extension("corrupt")).unwrap(),
        b"first"
    );
}

/// A server on `dir` with `workers` read workers, whose workers the test plays.
fn played(dir: &Path, workers: usize) -> (Played, PlayedHost) {
    let host = PlayedHost::default();
    let config = BlockServerConfig {
        read_workers: workers,
        ..tiny()
    };
    let s = BlockServer::open(dir, config, LOOKUP, host.clone()).unwrap();
    (s, host)
}

fn read_message(block_id: u64, seq: u32, neighbours: bool) -> Message {
    Message::Read {
        alloc_id: id(block_id, 0, seq).as_u128(),
        neighbours,
    }
}

/// The read jobs in `out`, each with its job id and the worker it went to.
fn jobs_in(out: &[Outgoing]) -> Vec<(NodeId, u64, Message)> {
    out.iter()
        .filter(|m| matches!(m.message, Message::ReadJob { .. }))
        .map(|m| (m.to, m.request_id, m.message.clone()))
        .collect()
}

/// What a worker does for `job`, reading `dir` as a worker does: the reply it sends a
/// client, if any, and its answer to the server.
fn work(dir: &Path, job: &Message) -> (Option<ClientReply>, Message) {
    let Message::ReadJob {
        job,
        block_id,
        offset,
        length,
        task,
    } = job.clone()
    else {
        panic!("not a read job: {job:?}");
    };
    let (outcome, reply) = super::super::reads::read_job(dir, block_id, offset, length, task);
    (reply, Message::ReadDone { job, outcome })
}

/// A worker's answer to the server for `job`.
fn worker_answer(dir: &Path, job: &Message) -> Message {
    work(dir, job).1
}

/// The reply a worker sends the client for `job`, which must be to `CLIENT` under
/// `request_id`, and its answer to the server.
fn client_reply(dir: &Path, job: &Message, request_id: u64) -> (Message, Message) {
    let (reply, done) = work(dir, job);
    let Some((to, id, reply)) = reply else {
        panic!("no reply to the client for {job:?}");
    };
    assert_eq!((to, id), (CLIENT, request_id));
    (reply, done)
}

/// Hands the worker's answer to the server, and returns what the server sends.
fn answer(s: &mut Played, worker: NodeId, job: u64, message: Message) -> Vec<Outgoing> {
    exchange(s, worker, job, message, 0)
}

/// Hands the worker's answer to the server, and returns what it sends at once, which
/// is nothing for the client.
fn done_now(s: &mut Played, worker: NodeId, job: u64, done: Message) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: worker,
        request_id: job,
        message: done,
    };
    s.handle(envelope, Time(0), &mut out);
    let now = out.take_immediate();
    assert!(sent_to(&now, CLIENT).is_empty(), "{now:?}");
    now
}

/// Reads of sealed blocks go to the read workers, one job to a worker, started as
/// they are needed and no more than `read_workers`; the jobs beyond wait, and go out
/// in order as workers finish. Each worker answers its client itself, and the server
/// then sends the client nothing.
#[test]
fn sealed_reads_go_to_the_workers_one_job_each_and_the_rest_wait() {
    let dir = TempDir::new("reads_wait");
    plant_sealed(dir.path(), 1);
    plant_sealed(dir.path(), 2);
    let (mut s, host) = played(dir.path(), 2);
    let mut out = Outbox::new();
    let reads = [(1, 3, false), (2, 4, true), (1, 5, false), (2, 6, false)];
    for (n, &(block_id, seq, neighbours)) in reads.iter().enumerate() {
        let envelope = Envelope {
            from: CLIENT,
            request_id: n as u64,
            message: read_message(block_id, seq, neighbours),
        };
        s.handle(envelope, Time(0), &mut out);
    }
    let sent = out.take_immediate();
    assert!(out.is_empty(), "jobs leave at once");
    let workers = host.started();
    assert_eq!(workers.len(), 2);
    let jobs = jobs_in(&sent);
    assert_eq!(jobs.len(), 2, "{sent:?}");
    assert_eq!(sent.len(), 2, "nothing for the client yet: {sent:?}");
    assert_eq!((jobs[0].0, jobs[1].0), (workers[0], workers[1]));
    assert_eq!(s.reads.waiting(), 2);

    // The second worker finishes first, and is handed the third read.
    let (reply, done) = client_reply(dir.path(), &jobs[1].2, 1);
    assert!(
        matches!(reply, Message::Chunk { block_id: 2, .. }),
        "a read with its neighbours is answered with the chunk"
    );
    let next = jobs_in(&done_now(&mut s, workers[1], jobs[1].1, done));
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].0, workers[1]);
    assert_eq!(s.reads.waiting(), 1);

    // Then the first, handed the fourth.
    let (reply, done) = client_reply(dir.path(), &jobs[0].2, 0);
    assert_eq!(
        reply,
        Message::Allocation {
            alloc_id: id(1, 0, 3).as_u128(),
            checksum: allocation_checksum(id(1, 0, 3), &[4; 30]),
            bytes: vec![4; 30],
        }
    );
    let last = jobs_in(&done_now(&mut s, workers[0], jobs[0].1, done));
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].0, workers[0]);
    assert_eq!(s.reads.waiting(), 0);

    for (request, (worker, job, message)) in [(2, next[0].clone()), (3, last[0].clone())] {
        let (reply, done) = client_reply(dir.path(), &message, request);
        assert!(matches!(reply, Message::Allocation { .. }));
        assert!(done_now(&mut s, worker, job, done).is_empty());
    }
    assert_eq!(host.started().len(), 2, "no more workers than read_workers");
    assert!(host.stopped().is_empty());
}

/// Reads of open blocks, and of allocations before a sealed block's first chunk, are
/// answered on the server's thread, as are all reads with `read_workers` at 0.
#[test]
fn other_reads_are_answered_at_once_and_start_no_worker() {
    let dir = TempDir::new("reads_at_once");
    plant_sealed(dir.path(), 1);
    let allocations: Vec<(u64, Vec<u8>)> = (10..20).map(|n| (n, vec![n as u8; 30])).collect();
    write_sealed_file(
        &block_path(dir.path(), 3, SEALED_EXTENSION),
        3,
        &allocations,
        128,
    );
    let (mut s, host) = played(dir.path(), 2);
    exchange(
        &mut s,
        CLIENT,
        1,
        Message::NewBlock {
            block_id: 2,
            group: NO_GROUP,
        },
        0,
    );
    exchange(&mut s, CLIENT, 1, write_message(id(2, 0, 0), b"open"), 0);
    let out = exchange(&mut s, CLIENT, 2, read_message(2, 0, false), 0);
    assert!(matches!(
        sent_to(&out, CLIENT)[..],
        [Message::Allocation { .. }]
    ));
    // Block 3's first chunk starts at id 10, so no chunk can hold id 4.
    let out = exchange(&mut s, CLIENT, 3, read_message(3, 4, false), 0);
    assert_eq!(sent_to(&out, CLIENT), vec![Message::NotFound]);
    assert!(host.started().is_empty());

    let (mut s, host) = played(dir.path(), 0);
    let out = exchange(&mut s, CLIENT, 4, read_message(1, 7, false), 0);
    assert!(matches!(
        sent_to(&out, CLIENT)[..],
        [Message::Allocation { .. }]
    ));
    assert!(host.started().is_empty());
}

/// Every kind of read gives the same answer from a worker as from the server's
/// thread: an allocation, a chunk with its neighbours, an id missing from inside a
/// chunk's range, and a damaged chunk, which goes to the client as it is stored.
#[test]
fn a_worker_answers_every_read_as_the_server_thread_does() {
    let dir = TempDir::new("reads_same");
    let path = block_path(dir.path(), 1, SEALED_EXTENSION);
    // Ids 0, 2, 4, ...: an odd id lies inside a chunk's range and is missing.
    let allocations: Vec<(u64, Vec<u8>)> = (0..20).map(|n| (2 * n, vec![n as u8; 30])).collect();
    write_sealed_file(&path, 1, &allocations, 128);
    let reads: Vec<Message> = (0..12)
        .flat_map(|seq| [read_message(1, seq, false), read_message(1, seq, true)])
        .collect();
    let answers = |workers: usize| {
        let (mut s, _) = played(dir.path(), workers);
        reads
            .iter()
            .map(|read| {
                let out = exchange(&mut s, CLIENT, 1, read.clone(), 0);
                match jobs_in(&out)[..] {
                    [] => sent_to(&out, CLIENT),
                    [(worker, job, ref message)] => {
                        let (reply, done) = client_reply(dir.path(), message, 1);
                        assert!(sent_to(&answer(&mut s, worker, job, done), CLIENT).is_empty());
                        vec![reply]
                    }
                    _ => panic!("{out:?}"),
                }
            })
            .collect::<Vec<_>>()
    };
    let on_thread = answers(0);
    assert_eq!(answers(1), on_thread);
    assert!(on_thread.iter().any(|a| a == &vec![Message::NotFound]));

    // Damage the first chunk: both ways send it as it is stored.
    let mut file = std::fs::read(&path).unwrap();
    file[30] ^= 0xff;
    std::fs::write(&path, &file).unwrap();
    let damaged = answers(0);
    assert_eq!(answers(1), damaged);
    assert!(matches!(damaged[0][..], [Message::Chunk { .. }]));
}

/// A job its worker has not answered is sent again after `retry_interval`. Past
/// `disk_timeout` the worker is stopped, the read gets no answer, as a failed read on
/// the server's thread, and the next job goes to a new worker. A late answer from the
/// stopped worker, an answer from an address that is no worker, and one for a job the
/// worker does not have are all ignored.
#[test]
fn a_silent_worker_gets_its_job_again_and_is_replaced() {
    let dir = TempDir::new("reads_silent");
    plant_sealed(dir.path(), 1);
    let (mut s, host) = played(dir.path(), 1);
    let first = jobs_in(&exchange(&mut s, CLIENT, 1, read_message(1, 1, false), 0));
    let second = exchange(&mut s, CLIENT, 2, read_message(1, 2, false), 0);
    assert!(jobs_in(&second).is_empty(), "the second job waits");
    // The host also starts the disk worker, for the scrub.
    let [worker] = s.reads.workers()[..] else {
        panic!("one read worker");
    };

    let again = tick_played(&mut s, 150);
    assert_eq!(jobs_in(&again), first);
    let quiet = tick_played(&mut s, 200);
    assert!(
        jobs_in(&quiet).is_empty(),
        "not again before retry_interval"
    );

    // An answer from elsewhere, or for another job, changes nothing.
    let done = worker_answer(dir.path(), &first[0].2);
    assert!(answer(&mut s, NodeId(9999), first[0].1, done.clone()).is_empty());
    let Message::ReadDone { outcome, .. } = done.clone() else {
        unreachable!()
    };
    let other = Message::ReadDone { job: 77, outcome };
    assert!(answer(&mut s, worker, 77, other).is_empty());

    let out = tick_played(&mut s, 1100);
    assert!(host.stopped().contains(&worker));
    assert!(sent_to(&out, CLIENT).is_empty(), "{out:?}");
    let [replacement] = s.reads.workers()[..] else {
        panic!("one read worker");
    };
    assert_ne!(replacement, worker);
    let jobs = jobs_in(&out);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].0, replacement);
    assert!(answer(&mut s, worker, first[0].1, done).is_empty());

    let (reply, done) = client_reply(dir.path(), &jobs[0].2, 2);
    assert!(matches!(reply, Message::Allocation { .. }));
    let out = answer(&mut s, replacement, jobs[0].1, done);
    assert!(sent_to(&out, CLIENT).is_empty(), "{out:?}");
    // The same answer again is for no job.
    let done = worker_answer(dir.path(), &jobs[0].2);
    assert!(answer(&mut s, replacement, jobs[0].1, done).is_empty());
}

/// A read whose block changes while its job is under way: a worker that read it has
/// answered the client from what it read, which is sound since an allocation's bytes
/// never change, and the server sends nothing more; a failed read is done again as a
/// new one, `NotFound` once the block is gone. A failed read of a block unchanged
/// gets no answer, as on the server's thread.
#[test]
fn a_read_whose_block_changes_meanwhile_is_answered_from_what_holds_now() {
    let dir = TempDir::new("reads_changed");
    plant_sealed(dir.path(), 1);
    let (mut s, host) = played(dir.path(), 3);
    let jobs: Vec<_> = (0..3)
        .flat_map(|seq| {
            jobs_in(&exchange(
                &mut s,
                CLIENT,
                seq,
                read_message(1, seq as u32, false),
                0,
            ))
        })
        .collect();
    assert_eq!(jobs.len(), 3);
    let (reply, done) = client_reply(dir.path(), &jobs[1].2, 1);
    assert!(matches!(reply, Message::Allocation { .. }));

    // Unchanged: a failed read gets no answer.
    let failed = |job| Message::ReadDone {
        job,
        outcome: ReadOutcome::Failed,
    };
    let out = answer(&mut s, jobs[0].0, jobs[0].1, failed(jobs[0].1));
    assert!(sent_to(&out, CLIENT).is_empty(), "{out:?}");

    exchange(&mut s, LOOKUP, 1, Message::Drop { block_id: 1 }, 0);
    assert!(!s.sealed_path(1).exists());
    let out = answer(&mut s, jobs[1].0, jobs[1].1, done);
    assert!(sent_to(&out, CLIENT).is_empty(), "{out:?}");
    let out = answer(&mut s, jobs[2].0, jobs[2].1, failed(jobs[2].1));
    assert_eq!(sent_to(&out, CLIENT), vec![Message::NotFound]);
    assert!(jobs_in(&out).is_empty());
    assert_eq!(host.started().len(), 3);
}

/// A worker run on its own thread answers the jobs it is sent: a client's read to the
/// client itself, from the worker's own address under the client's request id, and
/// then the server; a read that fails to the server only. It returns once its
/// endpoint is closed.
#[test]
fn a_worker_answers_its_jobs_and_ends_when_closed() {
    use crate::transport::{Endpoint, LocalNetwork};
    let dir = TempDir::new("reads_thread");
    plant_sealed(dir.path(), 1);
    // The job for a client's read, as a server makes it.
    let (mut played, _) = played(dir.path(), 1);
    let jobs = jobs_in(&exchange(
        &mut played,
        CLIENT,
        21,
        read_message(1, 5, false),
        0,
    ));
    let [(_, _, ref client_job)] = jobs[..] else {
        panic!("{jobs:?}");
    };
    drop(played);
    let network = LocalNetwork::new();
    let server = network.endpoint(NodeId(1));
    let worker = network.endpoint(NodeId(2));
    let client = network.endpoint(CLIENT);
    let worker_dir = dir.path().to_path_buf();
    let thread = std::thread::spawn(move || super::super::reads::run(worker, worker_dir));
    let job = Message::ReadJob {
        job: 4,
        block_id: 1,
        offset: 0,
        length: 1 << 20,
        task: ReadTask::Stored,
    };
    server.send(NodeId(2), crate::wire::encode_frame(9, NodeId(1), &job));
    let (from, frame) = server.recv(Duration::from_secs(10)).expect("an answer");
    let frame = crate::wire::decode_frame(&frame).unwrap();
    assert_eq!((from, frame.request_id), (NodeId(2), 9));
    assert_eq!(
        frame.message,
        Message::ReadDone {
            job: 4,
            outcome: ReadOutcome::Failed,
        },
        "the file is shorter than the read"
    );
    server.send(
        NodeId(2),
        crate::wire::encode_frame(10, NodeId(1), client_job),
    );
    let (from, frame) = client.recv(Duration::from_secs(10)).expect("a reply");
    let frame = crate::wire::decode_frame(&frame).unwrap();
    assert_eq!(
        (from, frame.from, frame.request_id),
        (NodeId(2), NodeId(2), 21)
    );
    assert_eq!(
        frame.message,
        Message::Allocation {
            alloc_id: id(1, 0, 5).as_u128(),
            checksum: allocation_checksum(id(1, 0, 5), &[6; 30]),
            bytes: vec![6; 30],
        }
    );
    let (_, frame) = server.recv(Duration::from_secs(10)).expect("an answer");
    let frame = crate::wire::decode_frame(&frame).unwrap();
    assert!(matches!(
        frame.message,
        Message::ReadDone {
            outcome: ReadOutcome::Answered,
            ..
        }
    ));
    network.close(NodeId(2));
    thread.join().unwrap();
}

/// The version checksum of the sealed file of `block_id` in `dir`.
fn version(dir: &Path, block_id: u64) -> (u64, u32) {
    let file = std::fs::read(block_path(dir, block_id, SEALED_EXTENSION)).unwrap();
    let checksum = crate::wire::crc32c(&file[..file.len() - 8]);
    (file.len() as u64, checksum)
}

/// Another server's read of a piece goes to a worker, cut at the file's end, and the
/// piece is sent, held for the sync point as on the server's thread, only if the
/// version it was asked from is still held when the worker answers. A read of a
/// version this server does not hold is answered `NotFound` at once.
#[test]
fn a_piece_is_read_by_a_worker_and_sent_while_its_version_is_held() {
    let dir = TempDir::new("reads_pieces");
    let file = plant_sealed(dir.path(), 1);
    let (length, checksum) = version(dir.path(), 1);
    let (mut s, _) = played(dir.path(), 2);
    let piece = |offset: u64| Message::ReadSealed {
        block_id: 1,
        checksum,
        offset,
        length: 150,
    };
    let wrong = Message::ReadSealed {
        block_id: 1,
        checksum: checksum ^ 1,
        offset: 0,
        length: 150,
    };
    assert_eq!(
        sent_to(&exchange(&mut s, CLIENT, 1, wrong, 0), CLIENT),
        vec![Message::NotFound]
    );

    let mut out = Outbox::new();
    let request = Envelope {
        from: CLIENT,
        request_id: 2,
        message: piece(length - 40),
    };
    s.handle(request, Time(0), &mut out);
    let jobs = jobs_in(&out.take());
    let [(worker, job, ref message)] = jobs[..] else {
        panic!("{jobs:?}");
    };
    assert!(matches!(message, Message::ReadJob { length: 40, .. }));
    let mut out = Outbox::new();
    let done = Envelope {
        from: worker,
        request_id: job,
        message: worker_answer(dir.path(), message),
    };
    s.handle(done, Time(0), &mut out);
    assert!(out.take_immediate().is_empty(), "held for the sync point");
    s.sync().unwrap();
    assert_eq!(
        sent_to(&out.take(), CLIENT),
        vec![Message::SealedPiece {
            block_id: 1,
            offset: length - 40,
            bytes: file[file.len() - 40..].to_vec(),
        }]
    );

    // Dropped before the worker answers: the version is gone.
    let jobs = jobs_in(&exchange(&mut s, CLIENT, 3, piece(0), 0));
    let [(worker, job, ref message)] = jobs[..] else {
        panic!("{jobs:?}");
    };
    let done = worker_answer(dir.path(), message);
    exchange(&mut s, LOOKUP, 1, Message::Drop { block_id: 1 }, 0);
    let out = answer(&mut s, worker, job, done);
    assert_eq!(sent_to(&out, CLIENT), vec![Message::NotFound]);
}

/// A piece whose worker times out gets no answer while its version is held, so that
/// the copier asks again, and the file is not checked, though here it is damaged: a
/// slow disk is not damage, and the scrub finds the damage.
#[test]
fn a_piece_whose_worker_times_out_gets_no_answer() {
    let dir = TempDir::new("reads_piece_timeout");
    plant_sealed(dir.path(), 1);
    let (_, checksum) = version(dir.path(), 1);
    let path = block_path(dir.path(), 1, SEALED_EXTENSION);
    let mut file = std::fs::read(&path).unwrap();
    file[30] ^= 0xff;
    std::fs::write(&path, &file).unwrap();
    let (mut s, host) = played(dir.path(), 1);
    let piece = Message::ReadSealed {
        block_id: 1,
        checksum,
        offset: 0,
        length: 100,
    };
    let jobs = jobs_in(&exchange(&mut s, CLIENT, 1, piece, 0));
    assert_eq!(jobs.len(), 1);
    let out = tick_played(&mut s, 1100);
    assert!(host.stopped().contains(&jobs[0].0));
    assert!(sent_to(&out, CLIENT).is_empty(), "{out:?}");
    assert_eq!(s.sealed_blocks(), vec![1]);
}

/// Clients' reads go ahead of pieces. Once a piece has waited `retry_interval`, it
/// goes ahead of a client's read that follows one, so that a copy is not starved.
#[test]
fn clients_reads_go_ahead_of_pieces_until_a_piece_has_waited() {
    let dir = TempDir::new("reads_clients_first");
    plant_sealed(dir.path(), 1);
    let (_, checksum) = version(dir.path(), 1);
    let (mut s, _) = played(dir.path(), 1);
    let piece = |offset: u64| Message::ReadSealed {
        block_id: 1,
        checksum,
        offset,
        length: 50,
    };
    let copier = NodeId(101);
    let first = jobs_in(&exchange(&mut s, copier, 1, piece(0), 0));
    assert!(jobs_in(&exchange(&mut s, copier, 2, piece(50), 0)).is_empty());
    assert!(jobs_in(&exchange(&mut s, CLIENT, 3, read_message(1, 3, false), 0)).is_empty());
    assert_eq!(s.reads.waiting(), 2);

    // The worker answers the first piece: the client's read goes next.
    let (worker, job, message) = first[0].clone();
    let done = worker_answer(dir.path(), &message);
    let out = exchange(&mut s, worker, job, done, 10);
    let next = jobs_in(&out);
    assert!(
        matches!(
            next[..],
            [(
                _,
                _,
                Message::ReadJob {
                    task: ReadTask::Answer { .. },
                    ..
                }
            )]
        ),
        "{next:?}"
    );
    assert!(jobs_in(&exchange(&mut s, CLIENT, 4, read_message(1, 4, false), 10)).is_empty());

    // Past `retry_interval` since the second piece was queued, it goes first.
    let (worker, job, message) = next[0].clone();
    let done = worker_answer(dir.path(), &message);
    let out = exchange(&mut s, worker, job, done, 150);
    let next = jobs_in(&out);
    assert!(
        matches!(
            next[..],
            [(
                _,
                _,
                Message::ReadJob {
                    offset: 50,
                    task: ReadTask::Stored,
                    ..
                }
            )]
        ),
        "{next:?}"
    );
    assert_eq!(s.reads.waiting(), 1, "the client's second read waits");
}

/// A server that asks again for a piece a job already reads for it, waiting or with
/// a worker, gets no second job: the job answers once, under the newest request's
/// id, which a late repeat of an older request does not change. Another server's
/// request for the same piece is a job of its own.
#[test]
fn a_piece_asked_for_again_is_read_once_and_answered_under_the_latest_id() {
    let dir = TempDir::new("reads_piece_again");
    plant_sealed(dir.path(), 1);
    let (_, checksum) = version(dir.path(), 1);
    let (mut s, _) = played(dir.path(), 1);
    let piece = Message::ReadSealed {
        block_id: 1,
        checksum,
        offset: 0,
        length: 50,
    };
    let copier = NodeId(101);
    let busy = jobs_in(&exchange(&mut s, CLIENT, 1, read_message(1, 1, false), 0));
    assert!(jobs_in(&exchange(&mut s, copier, 5, piece.clone(), 0)).is_empty());
    assert!(exchange(&mut s, copier, 6, piece.clone(), 0).is_empty());
    assert_eq!(s.reads.waiting(), 1);
    assert!(jobs_in(&exchange(&mut s, NodeId(102), 1, piece.clone(), 0)).is_empty());
    assert_eq!(
        s.reads.waiting(),
        2,
        "another server's request is a job of its own"
    );

    let (worker, job, message) = busy[0].clone();
    let done = worker_answer(dir.path(), &message);
    let handed = jobs_in(&exchange(&mut s, worker, job, done, 0));
    assert_eq!(handed.len(), 1);
    // Asked again while the worker has it.
    assert!(exchange(&mut s, copier, 7, piece.clone(), 0).is_empty());
    // A late repeat of an older request leaves the newest id.
    assert!(exchange(&mut s, copier, 4, piece, 0).is_empty());
    assert_eq!(s.reads.waiting(), 1);

    let (worker, job, message) = handed[0].clone();
    let done = worker_answer(dir.path(), &message);
    let out = exchange(&mut s, worker, job, done, 0);
    let to_copier: Vec<(u64, &Message)> = out
        .iter()
        .filter(|m| m.to == copier)
        .map(|m| (m.request_id, &m.message))
        .collect();
    assert!(
        matches!(to_copier[..], [(7, Message::SealedPiece { offset: 0, .. })]),
        "{to_copier:?}"
    );
}

/// A backlog of pieces that have waited takes turns with clients' reads, one each, so
/// that it never holds a client's read up by more than one piece; once no client's
/// read waits, the pieces go on.
#[test]
fn a_backlog_of_pieces_takes_turns_with_clients_reads() {
    let dir = TempDir::new("reads_turns");
    plant_sealed(dir.path(), 1);
    let (_, checksum) = version(dir.path(), 1);
    let (mut s, _) = played(dir.path(), 1);
    let piece = |offset: u64| Message::ReadSealed {
        block_id: 1,
        checksum,
        offset,
        length: 50,
    };
    let mut handed = jobs_in(&exchange(&mut s, CLIENT, 1, read_message(1, 0, false), 0));
    for offset in [0, 50, 100] {
        exchange(&mut s, NodeId(101), offset + 10, piece(offset), 0);
    }
    for seq in [1, 2] {
        exchange(
            &mut s,
            CLIENT,
            u64::from(seq) + 1,
            read_message(1, seq, false),
            0,
        );
    }
    assert_eq!(s.reads.waiting(), 5);

    // Each job as it is handed out: a client's read by its allocation, a piece by its
    // offset.
    let mut order = Vec::new();
    for now in [10, 150, 160, 170, 180, 190] {
        let (worker, job, message) = handed.remove(0);
        let done = worker_answer(dir.path(), &message);
        handed = jobs_in(&exchange(&mut s, worker, job, done, now));
        let Some((_, _, next)) = handed.first() else {
            break;
        };
        order.push(match next {
            Message::ReadJob {
                task: ReadTask::Answer { local, .. },
                ..
            } => format!("read {local}"),
            Message::ReadJob { offset, .. } => format!("piece {offset}"),
            other => panic!("{other:?}"),
        });
    }
    // The first client's read goes before the pieces have waited `retry_interval`.
    assert_eq!(
        order,
        ["read 1", "piece 0", "read 2", "piece 50", "piece 100"]
    );
}

/// Replaces the sealed file of `block_id` in `dir`, and the server's record of it,
/// with another version, as a copy put in place does. Returns the new version's file
/// and checksum.
fn replace_version(s: &mut Played, dir: &Path, block_id: u64) -> (Vec<u8>, u32) {
    let path = block_path(dir, block_id, SEALED_EXTENSION);
    let allocations: Vec<(u64, Vec<u8>)> = (0..20).map(|n| (n, vec![n as u8 + 100; 30])).collect();
    let tmp = dir.join("replacement.sealed");
    write_sealed_file(&tmp, block_id, &allocations, 128);
    std::fs::rename(&tmp, &path).unwrap();
    let block = super::super::sealed::SealedBlock::open(&path, block_id).unwrap();
    s.blocks.insert(block_id, Block::Sealed(block));
    let file = std::fs::read(&path).unwrap();
    let checksum = crate::wire::crc32c(&file[..file.len() - 8]);
    (file, checksum)
}

/// A client's read that fails after its block was replaced by another version is done
/// again as a job on the new version, and answered from it.
#[test]
fn a_failed_read_of_a_replaced_version_is_done_again_on_the_new_one() {
    let dir = TempDir::new("reads_replaced");
    plant_sealed(dir.path(), 1);
    let (mut s, _) = played(dir.path(), 1);
    let jobs = jobs_in(&exchange(&mut s, CLIENT, 3, read_message(1, 3, false), 0));
    let [(worker, job, _)] = jobs[..] else {
        panic!("{jobs:?}");
    };
    replace_version(&mut s, dir.path(), 1);
    let failed = Message::ReadDone {
        job,
        outcome: ReadOutcome::Failed,
    };
    let out = answer(&mut s, worker, job, failed);
    assert!(sent_to(&out, CLIENT).is_empty(), "{out:?}");
    let again = jobs_in(&out);
    let [(_, _, ref message)] = again[..] else {
        panic!("the read is done again: {out:?}");
    };
    let (reply, _) = client_reply(dir.path(), message, 3);
    assert_eq!(
        reply,
        Message::Allocation {
            alloc_id: id(1, 0, 3).as_u128(),
            checksum: allocation_checksum(id(1, 0, 3), &[103; 30]),
            bytes: vec![103; 30],
        }
    );
}

/// A piece read for one version is not sent once the server holds another: it is
/// answered `NotFound`. And a request for the new version's piece at the same offset
/// is a job of its own, not shared with the old version's.
#[test]
fn a_piece_of_a_replaced_version_is_not_sent() {
    let dir = TempDir::new("reads_piece_replaced");
    plant_sealed(dir.path(), 1);
    let (_, old) = version(dir.path(), 1);
    let (mut s, _) = played(dir.path(), 1);
    let copier = NodeId(101);
    let piece = |checksum: u32| Message::ReadSealed {
        block_id: 1,
        checksum,
        offset: 0,
        length: 50,
    };
    let jobs = jobs_in(&exchange(&mut s, copier, 5, piece(old), 0));
    let [(worker, job, ref message)] = jobs[..] else {
        panic!("{jobs:?}");
    };
    let done = worker_answer(dir.path(), message);
    let (file, new) = replace_version(&mut s, dir.path(), 1);
    assert_ne!(new, old);
    assert!(jobs_in(&exchange(&mut s, copier, 6, piece(new), 0)).is_empty());
    assert_eq!(
        s.reads.waiting(),
        1,
        "the new version's piece is a job of its own"
    );

    let out = answer(&mut s, worker, job, done);
    assert_eq!(
        out.iter()
            .filter(|m| m.to == copier)
            .map(|m| (m.request_id, m.message.clone()))
            .collect::<Vec<_>>(),
        vec![(5, Message::NotFound)]
    );
    let next = jobs_in(&out);
    let [(worker, job, ref message)] = next[..] else {
        panic!("{out:?}");
    };
    let done = worker_answer(dir.path(), message);
    let out = answer(&mut s, worker, job, done);
    assert_eq!(
        sent_to(&out, copier),
        vec![Message::SealedPiece {
            block_id: 1,
            offset: 0,
            bytes: file[..50].to_vec(),
        }]
    );
}

/// A worker sent a job again, as the server does every `retry_interval` until it hears
/// the job is done, answers it again from what it remembers, without reading the
/// disk; a new job is read.
#[test]
fn a_worker_answers_a_repeated_job_without_reading_again() {
    let dir = TempDir::new("reads_repeat");
    plant_sealed(dir.path(), 1);
    let (mut s, _) = played(dir.path(), 1);
    let jobs = jobs_in(&exchange(&mut s, CLIENT, 8, read_message(1, 2, false), 0));
    let [(_, job, ref message)] = jobs[..] else {
        panic!("{jobs:?}");
    };
    let server = NodeId(1);
    let mut worker = super::super::reads::ReadWorker::new(dir.path().to_path_buf());
    let first = worker.handle(server, job, message.clone()).unwrap();
    assert_eq!(
        first.len(),
        2,
        "the client's reply, then the server's answer"
    );
    assert!(matches!(first[0], (CLIENT, 8, Message::Allocation { .. })));
    assert!(matches!(
        first[1],
        (
            _,
            _,
            Message::ReadDone {
                outcome: ReadOutcome::Answered,
                ..
            }
        )
    ));
    // With the file gone, a repeat can only be answered from memory.
    std::fs::remove_file(block_path(dir.path(), 1, SEALED_EXTENSION)).unwrap();
    assert_eq!(worker.handle(server, job, message.clone()), Some(first));
    let Message::ReadJob {
        block_id,
        offset,
        length,
        task,
        ..
    } = message.clone()
    else {
        unreachable!()
    };
    let other = Message::ReadJob {
        job: job + 1,
        block_id,
        offset,
        length,
        task,
    };
    let sends = worker.handle(server, job + 1, other).unwrap();
    assert!(
        matches!(
            sends[..],
            [(
                _,
                _,
                Message::ReadDone {
                    outcome: ReadOutcome::Failed,
                    ..
                }
            )]
        ),
        "{sends:?}"
    );
}
