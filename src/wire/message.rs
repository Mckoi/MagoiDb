//! Every message the services send, with a hand-written encoding for each.

use super::runs::{MAX_LIST_IDS, Piece, RUN_LEN, Run};
use super::{NodeId, Reader, WireError, Writer};

/// The state of a block, as the lookup service records it or a block server reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockState {
    /// Still accepting allocations.
    Open,
    /// Being sealed: no longer handed out, contents not yet final.
    Sealing,
    /// Rewritten into its final form, identified by its length and checksum.
    Sealed { length: u64, checksum: u32 },
}

impl BlockState {
    fn encode(&self, w: &mut Writer) {
        match *self {
            BlockState::Open => w.u8(0),
            BlockState::Sealing => w.u8(1),
            BlockState::Sealed { length, checksum } => {
                w.u8(2);
                w.u64(length);
                w.u32(checksum);
            }
        }
    }

    fn decode(r: &mut Reader) -> Result<Self, WireError> {
        match r.u8()? {
            0 => Ok(BlockState::Open),
            1 => Ok(BlockState::Sealing),
            2 => Ok(BlockState::Sealed {
                length: r.u64()?,
                checksum: r.u32()?,
            }),
            _ => Err(WireError::Invalid("unknown block state")),
        }
    }
}

/// Why a block server refused a [`Message::WriteTo`] or a [`Message::NewBlock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// The bytes do not match their checksum.
    Corrupt,
    /// The allocation is larger than the server's `max_allocation`.
    TooLarge,
    /// The server holds this id with other bytes. Only a faulty client causes this.
    Conflict,
    /// The server has no such block.
    UnknownBlock,
    /// The block no longer accepts allocations.
    NotOpen,
    /// The allocation would take the block past its hard limit.
    Full,
    /// The server could not write its file.
    Io,
}

impl RejectReason {
    const ALL: [RejectReason; 7] = [
        RejectReason::Corrupt,
        RejectReason::TooLarge,
        RejectReason::Conflict,
        RejectReason::UnknownBlock,
        RejectReason::NotOpen,
        RejectReason::Full,
        RejectReason::Io,
    ];
}

/// One message between services. Requests and replies are both messages; a reply is
/// matched to its request by the frame's request id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    // Any service.
    /// Asks for a [`Message::Pong`] with the same token.
    Ping {
        token: u64,
    },
    Pong {
        token: u64,
    },

    // A client to the lookup service.
    /// Asks for a new `client_id`.
    RegisterClient,
    ClientRegistered {
        client_id: u32,
    },
    /// Asks for an open block to write to. `full` names a block the client found full,
    /// which leaves the pool and is sealed. `failed` names a block a write just failed
    /// on, which the client would rather not be given again.
    NextBlock {
        full: Option<u64>,
        failed: Option<u64>,
    },
    BlockAssigned {
        block_id: u64,
        servers: Vec<NodeId>,
    },
    /// Fewer block servers are alive than a block needs.
    NoServers,
    /// Asks for a block's server set.
    Locate {
        block_id: u64,
    },
    Located {
        block_id: u64,
        servers: Vec<NodeId>,
        state: BlockState,
    },
    /// No such block, or no such allocation.
    NotFound,

    // A block server to the lookup service.
    /// Announces a server and the blocks it holds.
    RegisterServer {
        blocks: Vec<(u64, BlockState)>,
    },
    /// Every block with an id below `existing_below` was created before this
    /// registration, so the server may have held it before and lost it.
    ServerRegistered {
        existing_below: u64,
    },
    Heartbeat,
    /// The lookup service does not know the sender, which should register again.
    Reregister,

    // A client to a block server.
    /// Creates an empty open block. Repeatable.
    NewBlock {
        block_id: u64,
    },
    /// The block exists.
    Ok,
    /// Stores an allocation.
    WriteTo {
        alloc_id: u128,
        checksum: u32,
        bytes: Vec<u8>,
    },
    /// The allocation is stored. `full` asks the client to move to another block.
    Written {
        full: bool,
    },
    Rejected {
        reason: RejectReason,
    },
    /// Asks for an allocation. With `neighbours`, a server may send the others stored
    /// beside it.
    Read {
        alloc_id: u128,
        neighbours: bool,
    },
    Allocation {
        alloc_id: u128,
        checksum: u32,
        bytes: Vec<u8>,
    },
    /// The whole chunk of a sealed block that holds the allocation read, as stored.
    /// `checksum` is CRC-32C over `bytes`.
    Chunk {
        block_id: u64,
        codec: u8,
        raw_length: u32,
        checksum: u32,
        bytes: Vec<u8>,
    },

    // Sealing and repair.
    /// A block server asks for a block that has been open too long to be sealed.
    RequestSeal {
        block_id: u64,
    },
    /// The lookup service tells a server to stop accepting allocations for a block and
    /// to list the ids it holds.
    Freeze {
        block_id: u64,
    },
    /// One piece of a frozen block's ids. `complete` is false if the server's open
    /// file may lack allocations it acknowledged.
    Frozen {
        block_id: u64,
        complete: bool,
        piece: Piece,
    },
    /// The answer to a `Freeze` from a server that already holds the sealed file.
    AlreadySealed {
        block_id: u64,
        length: u64,
        checksum: u32,
    },
    /// One piece of a seal's final contents, sent to the server that builds the sealed
    /// file. `sources` are the servers that listed their ids.
    Build {
        block_id: u64,
        attempt: u64,
        sources: Vec<NodeId>,
        piece: Piece,
    },
    Built {
        block_id: u64,
        attempt: u64,
        length: u64,
        checksum: u32,
    },
    /// The builder could not gather every allocation in the final contents.
    BuildFailed {
        block_id: u64,
        attempt: u64,
    },
    /// The builder asks a source for allocations it lacks, by id within the block.
    FetchAllocations {
        block_id: u64,
        ids: Vec<u64>,
    },
    /// The allocations a source has, each with its checksum, and the ids it does not
    /// have. Requested ids in neither list did not fit and must be asked for again.
    Allocations {
        block_id: u64,
        found: Vec<(u64, u32, Vec<u8>)>,
        missing: Vec<u64>,
    },
    /// The lookup service tells a server to copy a block's sealed file from `from`.
    Fetch {
        block_id: u64,
        from: NodeId,
        length: u64,
        checksum: u32,
    },
    /// The server holds the sealed file.
    Fetched {
        block_id: u64,
        length: u64,
        checksum: u32,
    },
    /// Asks for a piece of a sealed file, which must have this checksum.
    ReadSealed {
        block_id: u64,
        checksum: u32,
        offset: u64,
        length: u32,
    },
    SealedPiece {
        block_id: u64,
        offset: u64,
        bytes: Vec<u8>,
    },
    /// The lookup service tells a server to delete a block it is not in the set for.
    Drop {
        block_id: u64,
    },
    /// A server copying a sealed file tells the lookup service that `source` does not
    /// have that version.
    FetchFailed {
        block_id: u64,
        source: NodeId,
        length: u64,
        checksum: u32,
    },
}

const PING: u8 = 1;
const PONG: u8 = 2;
const REGISTER_CLIENT: u8 = 10;
const CLIENT_REGISTERED: u8 = 11;
const NEXT_BLOCK: u8 = 12;
const BLOCK_ASSIGNED: u8 = 13;
const NO_SERVERS: u8 = 14;
const LOCATE: u8 = 15;
const LOCATED: u8 = 16;
const NOT_FOUND: u8 = 17;
const REGISTER_SERVER: u8 = 20;
const SERVER_REGISTERED: u8 = 21;
const HEARTBEAT: u8 = 22;
const REREGISTER: u8 = 23;
const NEW_BLOCK: u8 = 30;
const OK: u8 = 31;
const WRITE_TO: u8 = 32;
const WRITTEN: u8 = 33;
const REJECTED: u8 = 34;
const READ: u8 = 35;
const ALLOCATION: u8 = 36;
const CHUNK: u8 = 37;
const REQUEST_SEAL: u8 = 40;
const FREEZE: u8 = 41;
const FROZEN: u8 = 42;
const ALREADY_SEALED: u8 = 43;
const BUILD: u8 = 44;
const BUILT: u8 = 45;
const BUILD_FAILED: u8 = 46;
const FETCH_ALLOCATIONS: u8 = 47;
const ALLOCATIONS: u8 = 48;
const FETCH: u8 = 49;
const FETCHED: u8 = 50;
const READ_SEALED: u8 = 51;
const SEALED_PIECE: u8 = 52;
const DROP: u8 = 53;
const FETCH_FAILED: u8 = 54;

fn encode_piece(piece: &Piece, w: &mut Writer) {
    w.u32(piece.fingerprint);
    w.u32(piece.offset);
    w.u32(piece.total);
    w.u32(piece.runs.len() as u32);
    for run in &piece.runs {
        run.encode(w);
    }
}

fn decode_piece(r: &mut Reader) -> Result<Piece, WireError> {
    let fingerprint = r.u32()?;
    let offset = r.u32()?;
    let total = r.u32()?;
    let n = r.count(RUN_LEN)?;
    let runs = (0..n)
        .map(|_| Run::decode(r))
        .collect::<Result<Vec<_>, _>>()?;
    if u64::from(offset) + runs.len() as u64 > u64::from(total) {
        return Err(WireError::Invalid("a piece passes the end of its list"));
    }
    // A list never has more runs than ids.
    if u64::from(total) > MAX_LIST_IDS {
        return Err(WireError::Invalid("a list is too long"));
    }
    Ok(Piece {
        fingerprint,
        offset,
        total,
        runs,
    })
}

fn encode_ids(ids: &[u64], w: &mut Writer) {
    w.u32(ids.len() as u32);
    for id in ids {
        w.u64(*id);
    }
}

fn decode_ids(r: &mut Reader) -> Result<Vec<u64>, WireError> {
    let n = r.count(8)?;
    (0..n).map(|_| r.u64()).collect()
}

impl Message {
    /// The kind byte that goes in the frame header.
    pub fn kind(&self) -> u8 {
        match self {
            Message::Ping { .. } => PING,
            Message::Pong { .. } => PONG,
            Message::RegisterClient => REGISTER_CLIENT,
            Message::ClientRegistered { .. } => CLIENT_REGISTERED,
            Message::NextBlock { .. } => NEXT_BLOCK,
            Message::BlockAssigned { .. } => BLOCK_ASSIGNED,
            Message::NoServers => NO_SERVERS,
            Message::Locate { .. } => LOCATE,
            Message::Located { .. } => LOCATED,
            Message::NotFound => NOT_FOUND,
            Message::RegisterServer { .. } => REGISTER_SERVER,
            Message::ServerRegistered { .. } => SERVER_REGISTERED,
            Message::Heartbeat => HEARTBEAT,
            Message::Reregister => REREGISTER,
            Message::NewBlock { .. } => NEW_BLOCK,
            Message::Ok => OK,
            Message::WriteTo { .. } => WRITE_TO,
            Message::Written { .. } => WRITTEN,
            Message::Rejected { .. } => REJECTED,
            Message::Read { .. } => READ,
            Message::Allocation { .. } => ALLOCATION,
            Message::Chunk { .. } => CHUNK,
            Message::RequestSeal { .. } => REQUEST_SEAL,
            Message::Freeze { .. } => FREEZE,
            Message::Frozen { .. } => FROZEN,
            Message::AlreadySealed { .. } => ALREADY_SEALED,
            Message::Build { .. } => BUILD,
            Message::Built { .. } => BUILT,
            Message::BuildFailed { .. } => BUILD_FAILED,
            Message::FetchAllocations { .. } => FETCH_ALLOCATIONS,
            Message::Allocations { .. } => ALLOCATIONS,
            Message::Fetch { .. } => FETCH,
            Message::Fetched { .. } => FETCHED,
            Message::ReadSealed { .. } => READ_SEALED,
            Message::SealedPiece { .. } => SEALED_PIECE,
            Message::Drop { .. } => DROP,
            Message::FetchFailed { .. } => FETCH_FAILED,
        }
    }

    pub(super) fn encode_body(&self, w: &mut Writer) {
        match self {
            Message::Ping { token } | Message::Pong { token } => w.u64(*token),
            Message::RegisterClient
            | Message::NoServers
            | Message::NotFound
            | Message::Heartbeat
            | Message::Reregister
            | Message::Ok => {}
            Message::ClientRegistered { client_id } => w.u32(*client_id),
            Message::ServerRegistered { existing_below } => w.u64(*existing_below),
            Message::NextBlock { full, failed } => {
                w.option_u64(*full);
                w.option_u64(*failed);
            }
            Message::BlockAssigned { block_id, servers } => {
                w.u64(*block_id);
                w.nodes(servers);
            }
            Message::Locate { block_id }
            | Message::NewBlock { block_id }
            | Message::RequestSeal { block_id }
            | Message::Freeze { block_id }
            | Message::Drop { block_id } => w.u64(*block_id),
            Message::Located {
                block_id,
                servers,
                state,
            } => {
                w.u64(*block_id);
                w.nodes(servers);
                state.encode(w);
            }
            Message::RegisterServer { blocks } => {
                w.u32(blocks.len() as u32);
                for (block_id, state) in blocks {
                    w.u64(*block_id);
                    state.encode(w);
                }
            }
            Message::WriteTo {
                alloc_id,
                checksum,
                bytes,
            }
            | Message::Allocation {
                alloc_id,
                checksum,
                bytes,
            } => {
                w.u128(*alloc_id);
                w.u32(*checksum);
                w.bytes(bytes);
            }
            Message::Written { full } => w.bool(*full),
            Message::Rejected { reason } => w.u8(*reason as u8),
            Message::Read {
                alloc_id,
                neighbours,
            } => {
                w.u128(*alloc_id);
                w.bool(*neighbours);
            }
            Message::Chunk {
                block_id,
                codec,
                raw_length,
                checksum,
                bytes,
            } => {
                w.u64(*block_id);
                w.u8(*codec);
                w.u32(*raw_length);
                w.u32(*checksum);
                w.bytes(bytes);
            }
            Message::Frozen {
                block_id,
                complete,
                piece,
            } => {
                w.u64(*block_id);
                w.bool(*complete);
                encode_piece(piece, w);
            }
            Message::AlreadySealed {
                block_id,
                length,
                checksum,
            }
            | Message::Fetched {
                block_id,
                length,
                checksum,
            } => {
                w.u64(*block_id);
                w.u64(*length);
                w.u32(*checksum);
            }
            Message::Build {
                block_id,
                attempt,
                sources,
                piece,
            } => {
                w.u64(*block_id);
                w.u64(*attempt);
                w.nodes(sources);
                encode_piece(piece, w);
            }
            Message::Built {
                block_id,
                attempt,
                length,
                checksum,
            } => {
                w.u64(*block_id);
                w.u64(*attempt);
                w.u64(*length);
                w.u32(*checksum);
            }
            Message::BuildFailed { block_id, attempt } => {
                w.u64(*block_id);
                w.u64(*attempt);
            }
            Message::FetchAllocations { block_id, ids } => {
                w.u64(*block_id);
                encode_ids(ids, w);
            }
            Message::Allocations {
                block_id,
                found,
                missing,
            } => {
                w.u64(*block_id);
                w.u32(found.len() as u32);
                for (id, checksum, bytes) in found {
                    w.u64(*id);
                    w.u32(*checksum);
                    w.bytes(bytes);
                }
                encode_ids(missing, w);
            }
            Message::Fetch {
                block_id,
                from,
                length,
                checksum,
            }
            | Message::FetchFailed {
                block_id,
                source: from,
                length,
                checksum,
            } => {
                w.u64(*block_id);
                w.u64(from.0);
                w.u64(*length);
                w.u32(*checksum);
            }
            Message::ReadSealed {
                block_id,
                checksum,
                offset,
                length,
            } => {
                w.u64(*block_id);
                w.u32(*checksum);
                w.u64(*offset);
                w.u32(*length);
            }
            Message::SealedPiece {
                block_id,
                offset,
                bytes,
            } => {
                w.u64(*block_id);
                w.u64(*offset);
                w.bytes(bytes);
            }
        }
    }

    pub(super) fn decode_body(kind: u8, r: &mut Reader) -> Result<Self, WireError> {
        Ok(match kind {
            PING => Message::Ping { token: r.u64()? },
            PONG => Message::Pong { token: r.u64()? },
            REGISTER_CLIENT => Message::RegisterClient,
            CLIENT_REGISTERED => Message::ClientRegistered {
                client_id: r.u32()?,
            },
            NEXT_BLOCK => Message::NextBlock {
                full: r.option_u64()?,
                failed: r.option_u64()?,
            },
            BLOCK_ASSIGNED => Message::BlockAssigned {
                block_id: r.u64()?,
                servers: r.nodes()?,
            },
            NO_SERVERS => Message::NoServers,
            LOCATE => Message::Locate { block_id: r.u64()? },
            LOCATED => Message::Located {
                block_id: r.u64()?,
                servers: r.nodes()?,
                state: BlockState::decode(r)?,
            },
            NOT_FOUND => Message::NotFound,
            REGISTER_SERVER => {
                let n = r.count(9)?;
                let blocks = (0..n)
                    .map(|_| Ok((r.u64()?, BlockState::decode(r)?)))
                    .collect::<Result<_, WireError>>()?;
                Message::RegisterServer { blocks }
            }
            SERVER_REGISTERED => Message::ServerRegistered {
                existing_below: r.u64()?,
            },
            HEARTBEAT => Message::Heartbeat,
            REREGISTER => Message::Reregister,
            NEW_BLOCK => Message::NewBlock { block_id: r.u64()? },
            OK => Message::Ok,
            WRITE_TO => Message::WriteTo {
                alloc_id: r.u128()?,
                checksum: r.u32()?,
                bytes: r.bytes()?,
            },
            WRITTEN => Message::Written { full: r.bool()? },
            REJECTED => {
                let n = r.u8()?;
                let reason = *RejectReason::ALL
                    .get(usize::from(n))
                    .ok_or(WireError::Invalid("unknown reject reason"))?;
                Message::Rejected { reason }
            }
            READ => Message::Read {
                alloc_id: r.u128()?,
                neighbours: r.bool()?,
            },
            ALLOCATION => Message::Allocation {
                alloc_id: r.u128()?,
                checksum: r.u32()?,
                bytes: r.bytes()?,
            },
            CHUNK => Message::Chunk {
                block_id: r.u64()?,
                codec: r.u8()?,
                raw_length: r.u32()?,
                checksum: r.u32()?,
                bytes: r.bytes()?,
            },
            REQUEST_SEAL => Message::RequestSeal { block_id: r.u64()? },
            FREEZE => Message::Freeze { block_id: r.u64()? },
            FROZEN => Message::Frozen {
                block_id: r.u64()?,
                complete: r.bool()?,
                piece: decode_piece(r)?,
            },
            ALREADY_SEALED => Message::AlreadySealed {
                block_id: r.u64()?,
                length: r.u64()?,
                checksum: r.u32()?,
            },
            BUILD => Message::Build {
                block_id: r.u64()?,
                attempt: r.u64()?,
                sources: r.nodes()?,
                piece: decode_piece(r)?,
            },
            BUILT => Message::Built {
                block_id: r.u64()?,
                attempt: r.u64()?,
                length: r.u64()?,
                checksum: r.u32()?,
            },
            BUILD_FAILED => Message::BuildFailed {
                block_id: r.u64()?,
                attempt: r.u64()?,
            },
            FETCH_ALLOCATIONS => Message::FetchAllocations {
                block_id: r.u64()?,
                ids: decode_ids(r)?,
            },
            ALLOCATIONS => {
                let block_id = r.u64()?;
                let n = r.count(16)?;
                let found = (0..n)
                    .map(|_| Ok((r.u64()?, r.u32()?, r.bytes()?)))
                    .collect::<Result<_, WireError>>()?;
                Message::Allocations {
                    block_id,
                    found,
                    missing: decode_ids(r)?,
                }
            }
            FETCH => Message::Fetch {
                block_id: r.u64()?,
                from: NodeId(r.u64()?),
                length: r.u64()?,
                checksum: r.u32()?,
            },
            FETCHED => Message::Fetched {
                block_id: r.u64()?,
                length: r.u64()?,
                checksum: r.u32()?,
            },
            READ_SEALED => Message::ReadSealed {
                block_id: r.u64()?,
                checksum: r.u32()?,
                offset: r.u64()?,
                length: r.u32()?,
            },
            SEALED_PIECE => Message::SealedPiece {
                block_id: r.u64()?,
                offset: r.u64()?,
                bytes: r.bytes()?,
            },
            DROP => Message::Drop { block_id: r.u64()? },
            FETCH_FAILED => Message::FetchFailed {
                block_id: r.u64()?,
                source: NodeId(r.u64()?),
                length: r.u64()?,
                checksum: r.u32()?,
            },
            other => return Err(WireError::UnknownKind(other)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{HEADER_LEN, MAX_FRAME, decode_frame, encode_frame};

    /// One of every message, with fields that are not all zero.
    fn every_message() -> Vec<Message> {
        let servers = vec![NodeId(3), NodeId(u64::MAX), NodeId(0)];
        let mut out = vec![
            Message::Ping { token: 42 },
            Message::Pong { token: u64::MAX },
            Message::RegisterClient,
            Message::ClientRegistered { client_id: 7 },
            Message::NextBlock {
                full: None,
                failed: None,
            },
            Message::NextBlock {
                full: Some(9),
                failed: Some(u64::MAX),
            },
            Message::BlockAssigned {
                block_id: 5,
                servers: servers.clone(),
            },
            Message::BlockAssigned {
                block_id: 6,
                servers: Vec::new(),
            },
            Message::NoServers,
            Message::Locate { block_id: 11 },
            Message::NotFound,
            Message::RegisterServer { blocks: Vec::new() },
            Message::RegisterServer {
                blocks: vec![
                    (1, BlockState::Open),
                    (
                        2,
                        BlockState::Sealed {
                            length: 1 << 40,
                            checksum: 0xdead_beef,
                        },
                    ),
                ],
            },
            Message::ServerRegistered { existing_below: 12 },
            Message::Heartbeat,
            Message::Reregister,
            Message::NewBlock { block_id: 12 },
            Message::Ok,
            Message::WriteTo {
                alloc_id: u128::MAX - 1,
                checksum: 0x1234_5678,
                bytes: b"some bytes".to_vec(),
            },
            Message::WriteTo {
                alloc_id: 0,
                checksum: 0,
                bytes: Vec::new(),
            },
            Message::Written { full: false },
            Message::Written { full: true },
            Message::Read {
                alloc_id: 1 << 100,
                neighbours: true,
            },
            Message::Allocation {
                alloc_id: 77,
                checksum: 1,
                bytes: vec![0, 1, 2, 255],
            },
        ];
        for state in [
            BlockState::Open,
            BlockState::Sealing,
            BlockState::Sealed {
                length: 3,
                checksum: 4,
            },
        ] {
            out.push(Message::Located {
                block_id: 8,
                servers: servers.clone(),
                state,
            });
        }
        for reason in RejectReason::ALL {
            out.push(Message::Rejected { reason });
        }
        let runs = vec![
            Run {
                client_id: 1,
                first_seq: 0,
                count: 9,
            },
            Run {
                client_id: u32::MAX,
                first_seq: u32::MAX,
                count: 1,
            },
        ];
        let piece = Piece {
            fingerprint: 0xabcd,
            offset: 1,
            total: 3,
            runs,
        };
        let empty = Piece {
            fingerprint: 0,
            offset: 0,
            total: 0,
            runs: Vec::new(),
        };
        out.extend([
            Message::Chunk {
                block_id: 3,
                codec: 0,
                raw_length: 4,
                checksum: 5,
                bytes: vec![1, 2, 3],
            },
            Message::RequestSeal { block_id: 4 },
            Message::Freeze { block_id: 5 },
            Message::Frozen {
                block_id: 6,
                complete: true,
                piece: piece.clone(),
            },
            Message::Frozen {
                block_id: 6,
                complete: false,
                piece: empty.clone(),
            },
            Message::AlreadySealed {
                block_id: 7,
                length: 8,
                checksum: 9,
            },
            Message::Build {
                block_id: 10,
                attempt: 2,
                sources: servers.clone(),
                piece,
            },
            Message::Build {
                block_id: 10,
                attempt: 3,
                sources: Vec::new(),
                piece: empty,
            },
            Message::Built {
                block_id: 11,
                attempt: 1,
                length: 100,
                checksum: 7,
            },
            Message::BuildFailed {
                block_id: 12,
                attempt: 4,
            },
            Message::FetchAllocations {
                block_id: 13,
                ids: vec![1, u64::MAX],
            },
            Message::Allocations {
                block_id: 14,
                found: vec![(1, 2, b"three".to_vec()), (4, 5, Vec::new())],
                missing: vec![6],
            },
            Message::Fetch {
                block_id: 15,
                from: NodeId(2),
                length: 300,
                checksum: 4,
            },
            Message::Fetched {
                block_id: 16,
                length: 1,
                checksum: 2,
            },
            Message::ReadSealed {
                block_id: 17,
                checksum: 3,
                offset: 1 << 33,
                length: 4096,
            },
            Message::SealedPiece {
                block_id: 18,
                offset: 5,
                bytes: vec![9; 10],
            },
            Message::Drop { block_id: 19 },
            Message::FetchFailed {
                block_id: 20,
                source: NodeId(3),
                length: 1 << 40,
                checksum: 9,
            },
        ]);
        out
    }

    #[test]
    fn every_message_round_trips() {
        for (n, message) in every_message().into_iter().enumerate() {
            let bytes = encode_frame(n as u64 * 1000 + 1, NodeId(n as u64), &message);
            let frame = decode_frame(&bytes).unwrap_or_else(|e| panic!("{message:?}: {e}"));
            assert_eq!(frame.message, message);
            assert_eq!(frame.request_id, n as u64 * 1000 + 1);
            assert_eq!(frame.from, NodeId(n as u64));
        }
    }

    #[test]
    fn every_kind_is_distinct() {
        let mut kinds: Vec<u8> = every_message().iter().map(Message::kind).collect();
        kinds.sort_unstable();
        kinds.dedup();
        // Every one of the 37 variants appears, some more than once.
        assert_eq!(kinds.len(), 37);
    }

    #[test]
    fn every_cut_frame_is_rejected() {
        for message in every_message() {
            let bytes = encode_frame(1, NodeId(2), &message);
            for cut in 0..bytes.len() {
                assert!(
                    decode_frame(&bytes[..cut]).is_err(),
                    "{message:?} cut at {cut}"
                );
            }
        }
    }

    #[test]
    fn a_frame_with_extra_bytes_is_rejected() {
        for message in every_message() {
            let mut bytes = encode_frame(1, NodeId(2), &message);
            bytes.push(0);
            assert_eq!(decode_frame(&bytes), Err(WireError::TooLong), "{message:?}");

            // The same extra byte counted in the body length: the body does not decode
            // exactly.
            let body = (bytes.len() - HEADER_LEN) as u32;
            bytes[20..24].copy_from_slice(&body.to_le_bytes());
            assert!(decode_frame(&bytes).is_err(), "{message:?}");
        }
    }

    #[test]
    fn oversized_frames_are_rejected() {
        let big = Message::WriteTo {
            alloc_id: 1,
            checksum: 2,
            bytes: vec![7; MAX_FRAME],
        };
        let bytes = encode_frame_unchecked(&big);
        assert_eq!(decode_frame(&bytes), Err(WireError::TooLong));
    }

    /// Encodes without the size assertion, to build a frame that is too large.
    fn encode_frame_unchecked(message: &Message) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(crate::wire::VERSION);
        w.u8(message.kind());
        w.u16(0);
        w.u64(0);
        w.u64(0);
        let mut body = Writer::new();
        message.encode_body(&mut body);
        let body = body.into_bytes();
        w.u32(body.len() as u32);
        w.raw(&body);
        w.into_bytes()
    }

    #[test]
    fn unknown_kinds_versions_and_values_are_rejected() {
        let good = encode_frame(1, NodeId(2), &Message::Written { full: true });

        let mut bytes = good.clone();
        bytes[1] = 200;
        assert_eq!(decode_frame(&bytes), Err(WireError::UnknownKind(200)));

        let mut bytes = good.clone();
        bytes[0] = 9;
        assert_eq!(decode_frame(&bytes), Err(WireError::Version(9)));

        let mut bytes = good.clone();
        bytes[2] = 1;
        assert!(matches!(decode_frame(&bytes), Err(WireError::Invalid(_))));

        let mut bytes = good.clone();
        *bytes.last_mut().unwrap() = 2;
        assert!(matches!(decode_frame(&bytes), Err(WireError::Invalid(_))));

        let mut bytes = encode_frame(
            1,
            NodeId(2),
            &Message::Rejected {
                reason: RejectReason::Io,
            },
        );
        *bytes.last_mut().unwrap() = 99;
        assert!(matches!(decode_frame(&bytes), Err(WireError::Invalid(_))));
    }

    #[test]
    fn a_huge_count_is_rejected_without_allocating() {
        let mut bytes = encode_frame(
            1,
            NodeId(2),
            &Message::BlockAssigned {
                block_id: 1,
                servers: Vec::new(),
            },
        );
        let at = bytes.len() - 4;
        bytes[at..].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decode_frame(&bytes), Err(WireError::Truncated));
    }
}
