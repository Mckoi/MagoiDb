//! Shared helpers: servers opened inline, and the calls and messages the tests send them.

use crate::block_server::*;
use crate::service::Outgoing;
use crate::test_support::{NoHost, tiny_server_config as tiny};
use crate::wire::NO_GROUP;

pub(super) const CLIENT: NodeId = NodeId(100);

pub(super) const LOOKUP: NodeId = NodeId::LOOKUP;

pub(super) fn server(dir: &Path) -> BlockServer<NoHost> {
    BlockServer::open_inline(dir, tiny(), LOOKUP).unwrap()
}

/// The lookup service accepts the server's registration. Blocks with ids below
/// `existing_below` already existed.
pub(super) fn registered(server: &mut BlockServer<NoHost>, existing_below: u64) {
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

pub(super) fn id(block_id: u64, client_id: u32, seq: u32) -> AllocId {
    AllocId {
        block_id,
        client_id,
        seq,
    }
}

/// Sends `message` from a client and returns the reply, if any.
pub(super) fn call<H: crate::host::WorkerHost>(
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

pub(super) fn new_block(server: &mut BlockServer<NoHost>, block_id: u64) {
    assert_eq!(
        call(
            server,
            Message::NewBlock {
                block_id,
                group: NO_GROUP
            }
        ),
        Some(Message::Ok)
    );
}

pub(super) fn write(server: &mut BlockServer<NoHost>, id: AllocId, bytes: &[u8]) -> Message {
    let message = Message::WriteTo {
        alloc_id: id.as_u128(),
        checksum: allocation_checksum(id, bytes),
        bytes: bytes.to_vec(),
        group: NO_GROUP,
    };
    call(server, message).expect("a write is always answered")
}

pub(super) fn read<H: crate::host::WorkerHost>(
    server: &mut BlockServer<H>,
    id: AllocId,
) -> Option<Vec<u8>> {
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

pub(super) fn written(full: bool) -> Message {
    Message::Written { full }
}

pub(super) fn write_message(id: AllocId, bytes: &[u8]) -> Message {
    Message::WriteTo {
        alloc_id: id.as_u128(),
        checksum: allocation_checksum(id, bytes),
        bytes: bytes.to_vec(),
        group: NO_GROUP,
    }
}

pub(super) fn rejected(reason: RejectReason) -> Message {
    Message::Rejected { reason }
}

pub(super) fn file_len(server: &BlockServer<NoHost>, block_id: u64) -> u64 {
    std::fs::metadata(server.open_path(block_id)).unwrap().len()
}

/// Runs a tick at `now` and returns what it sent.
pub(super) fn tick(server: &mut BlockServer<NoHost>, now: u64) -> Vec<Message> {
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

/// Sends `message` from the lookup service and returns every reply.
pub(super) fn from_lookup_all(server: &mut BlockServer<NoHost>, message: Message) -> Vec<Message> {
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
pub(super) fn frozen_complete_without_freezing(
    server: &BlockServer<NoHost>,
    block_id: u64,
) -> bool {
    match server.blocks.get(&block_id) {
        Some(Block::Open(block)) => !block.is_incomplete(),
        other => panic!("not an open block: {other:?}"),
    }
}

/// Whether a server says, when frozen, that its list of the block is complete.
pub(super) fn frozen_complete(server: &mut BlockServer<NoHost>, block_id: u64) -> bool {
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
pub(super) fn frozen_ids(server: &mut BlockServer<NoHost>, block_id: u64) -> Vec<u64> {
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

/// A host that starts no thread, and records the workers it was asked to start and
/// stop, so that a test can play the disk worker.
#[derive(Clone, Default)]
pub(super) struct PlayedHost(std::sync::Arc<std::sync::Mutex<PlayedWorkers>>);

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
    pub(super) fn started(&self) -> Vec<NodeId> {
        self.0.lock().unwrap().started.clone()
    }

    pub(super) fn stopped(&self) -> Vec<NodeId> {
        self.0.lock().unwrap().stopped.clone()
    }
}

pub(super) type Played = BlockServer<PlayedHost>;

/// Hands `message` to the server from `from`, then the sync point, and returns what
/// it sends.
pub(super) fn exchange(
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

pub(super) fn tick_played(s: &mut Played, now: u64) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    s.tick(Time(now), &mut out);
    s.sync().unwrap();
    out.take()
}

pub(super) fn sent_to(out: &[Outgoing], node: NodeId) -> Vec<Message> {
    out.iter()
        .filter(|m| m.to == node)
        .map(|m| m.message.clone())
        .collect()
}

/// A server with block `block_id` open, holding three allocations, frozen, and handed
/// the build of all three with no sources. Returns what the last `Build` piece made it
/// send.
pub(super) fn build_three(s: &mut Played, block_id: u64, stamp: u64, now: u64) -> Vec<Outgoing> {
    exchange(
        s,
        CLIENT,
        1,
        Message::NewBlock {
            block_id,
            group: NO_GROUP,
        },
        now,
    );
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
pub(super) fn play_worker(dir: &Path, worker: NodeId, out: &[Outgoing]) -> Vec<(u64, Message)> {
    let mut disk = crate::block_server::disk::DiskWorker::new(dir.to_path_buf());
    out.iter()
        .filter(|m| m.to == worker)
        .filter_map(|m| disk.handle(m.message.clone()).map(|a| (m.request_id, a)))
        .flat_map(|(job, answers)| answers.into_iter().map(move |a| (job, a)))
        .collect()
}

/// Writes a sealed file of block `block_id` with 20 allocations of 30 bytes, in chunks
/// of 128 bytes, and returns its bytes.
pub(super) fn plant_sealed(dir: &Path, block_id: u64) -> Vec<u8> {
    let path = block_path(dir, block_id, SEALED_EXTENSION);
    let allocations: Vec<(u64, Vec<u8>)> = (0..20).map(|n| (n, vec![n as u8 + 1; 30])).collect();
    write_sealed_file(&path, block_id, &allocations, 128);
    std::fs::read(&path).unwrap()
}
