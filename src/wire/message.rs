//! Every message the services send, with a hand-written encoding for each.

use super::disk::{DiskOutcome, ReadOutcome, ReadTask, RowPiece, SealRow};
use super::partition::{
    CommitRejection, ENTRY_LEN, HELD_LEN, HeldPartition, LogEntry, Outcome, PartitionMeta, TreeCaps,
};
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
    /// Asks how many servers of each kind are alive.
    CountServers,
    /// The block servers and partition servers heard from within the heartbeat
    /// timeout.
    ServerCount {
        block_servers: u32,
        partition_servers: u32,
    },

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

    // A block server to its disk worker, and back.
    /// Asks the disk worker to build the sealed file of `block_id` from its open
    /// file: read each allocation as `rows` says, check it, and write the sealed file
    /// under the job's temporary name, synced if `sync`. The rows go in pieces.
    BuildSealed {
        job: u64,
        block_id: u64,
        chunk_size: u32,
        sync: bool,
        rows: RowPiece<SealRow>,
    },
    /// Asks the disk worker to check a copied sealed file, the job's temporary file:
    /// sync it if `sync`, read it whole and parse it.
    CheckSealed {
        job: u64,
        block_id: u64,
        sync: bool,
    },
    /// The disk worker's answer to a job.
    SealedBuilt {
        job: u64,
        outcome: DiskOutcome,
    },
    /// Asks the disk worker to scrub a sealed file, `<block>.sealed`: read it whole
    /// and check that it holds together, matches its file checksum and is the version
    /// `length` and `checksum` name. Answered with `SealedBuilt` and `Scrubbed`.
    ScrubSealed {
        job: u64,
        block_id: u64,
        length: u64,
        checksum: u32,
    },

    // A block server to one of its read workers, and back.
    /// Asks a read worker to read `length` bytes of the sealed file of `block_id`,
    /// `<block>.sealed`, from `offset`, and to make of them what `task` says, which
    /// for a client's read means answering the client itself. Answered with
    /// `ReadDone`.
    ReadJob {
        job: u64,
        block_id: u64,
        offset: u64,
        length: u32,
        task: ReadTask,
    },
    /// A read worker's answer to a job.
    ReadDone {
        job: u64,
        outcome: ReadOutcome,
    },

    // A client to the lookup service, about partitions.
    /// Creates a partition. Repeatable: one that exists with the same type and caps
    /// is answered `PartitionCreated` again.
    CreatePartition {
        name: String,
        kind: String,
        caps: TreeCaps,
    },
    PartitionCreated {
        partition_id: u64,
    },
    /// A partition of that name exists with another type or other caps.
    PartitionExists,
    /// Asks where a partition is. Answered `PartitionLocated` or `NotFound`.
    LocatePartition {
        name: String,
    },
    /// `primary` is `None` while an epoch is being decided.
    PartitionLocated {
        partition_id: u64,
        kind: String,
        caps: TreeCaps,
        epoch: u64,
        primary: Option<NodeId>,
        members: Vec<NodeId>,
    },

    // A partition server and the lookup service.
    /// Announces a partition server and the partitions it holds.
    RegisterPartitionServer {
        partitions: Vec<HeldPartition>,
    },
    PartitionServerRegistered,
    /// Starts an epoch at a member: from now on it refuses an `Append` from an earlier
    /// one. It creates the partition if it does not hold it.
    Promise {
        partition_id: u64,
        epoch: u64,
        meta: PartitionMeta,
    },
    /// A member's answer: its own promise, whether this request got its vote in
    /// `epoch`'s election (false if it had voted in `epoch` or a later one, or promised a
    /// later one), and its log's last epoch and length.
    Promised {
        partition_id: u64,
        epoch: u64,
        promise: u64,
        fresh: bool,
        last_epoch: u64,
        length: u64,
    },
    /// Names the epoch's primary.
    Appoint {
        partition_id: u64,
        epoch: u64,
        primary: NodeId,
        members: Vec<NodeId>,
        meta: PartitionMeta,
    },
    Appointed {
        partition_id: u64,
        epoch: u64,
    },

    // The primary and a replica.
    /// Entries from index `from`. `previous_epoch` is the epoch of the entry before
    /// them, 0 when `from` is 1. Empty, it is a heartbeat and a probe.
    Append {
        partition_id: u64,
        epoch: u64,
        from: u64,
        previous_epoch: u64,
        entries: Vec<LogEntry>,
    },
    /// The replica's log matches the primary's for its first `length` entries.
    Appended {
        partition_id: u64,
        epoch: u64,
        length: u64,
    },
    /// The replica lacks the entry before `from`, or holds another one there.
    /// `length` is its log's length.
    Mismatch {
        partition_id: u64,
        epoch: u64,
        length: u64,
    },
    /// The replica has promised a later epoch than the `Append`'s.
    Stale {
        partition_id: u64,
        promise: u64,
    },

    // A client and a partition's primary.
    GetHead {
        partition_id: u64,
    },
    /// The head: the last committed entry.
    Head {
        epoch: u64,
        index: u64,
        root: Option<u128>,
    },
    GetEntry {
        partition_id: u64,
        index: u64,
    },
    /// A committed entry. Answered `NotFound` past the head.
    Entry {
        index: u64,
        root: Option<u128>,
    },
    /// Asks for `root`, built on the entry `base_index` whose root is `base_root`, to
    /// be added.
    Commit {
        partition_id: u64,
        epoch: u64,
        commit_id: u64,
        base_index: u64,
        base_root: Option<u128>,
        root: Option<u128>,
    },
    /// The commit is the entry `index`, whose root may be a merged one.
    Committed {
        index: u64,
        root: Option<u128>,
    },
    CommitRejected {
        reason: CommitRejection,
        head_index: u64,
        head_root: Option<u128>,
    },
    /// This server is not the partition's primary in that epoch.
    NotPrimary,
    /// The primary has not finished taking over.
    NotReady,

    // A partition's primary and its merge worker.
    Evaluate {
        job: u64,
        base_index: u64,
        base_root: Option<u128>,
        head_index: u64,
        head_root: Option<u128>,
        proposal: Option<u128>,
    },
    Verdict {
        job: u64,
        outcome: Outcome,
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
const COUNT_SERVERS: u8 = 18;
const SERVER_COUNT: u8 = 19;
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
const READ_JOB: u8 = 38;
const READ_DONE: u8 = 39;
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
const BUILD_SEALED: u8 = 55;
const CHECK_SEALED: u8 = 56;
const SEALED_BUILT: u8 = 57;
const SCRUB_SEALED: u8 = 58;
const CREATE_PARTITION: u8 = 60;
const PARTITION_CREATED: u8 = 61;
const PARTITION_EXISTS: u8 = 62;
const LOCATE_PARTITION: u8 = 63;
const PARTITION_LOCATED: u8 = 64;
const REGISTER_PARTITION_SERVER: u8 = 65;
const PARTITION_SERVER_REGISTERED: u8 = 66;
const PROMISE: u8 = 67;
const PROMISED: u8 = 68;
const APPOINT: u8 = 69;
const APPOINTED: u8 = 70;
const APPEND: u8 = 71;
const APPENDED: u8 = 72;
const MISMATCH: u8 = 73;
const STALE: u8 = 74;
const GET_HEAD: u8 = 75;
const HEAD: u8 = 76;
const GET_ENTRY: u8 = 77;
const ENTRY: u8 = 78;
const COMMIT: u8 = 79;
const COMMITTED: u8 = 80;
const COMMIT_REJECTED: u8 = 81;
const NOT_PRIMARY: u8 = 82;
const NOT_READY: u8 = 83;
const EVALUATE: u8 = 84;
const VERDICT: u8 = 85;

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
            Message::CountServers => COUNT_SERVERS,
            Message::ServerCount { .. } => SERVER_COUNT,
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
            Message::BuildSealed { .. } => BUILD_SEALED,
            Message::CheckSealed { .. } => CHECK_SEALED,
            Message::SealedBuilt { .. } => SEALED_BUILT,
            Message::ScrubSealed { .. } => SCRUB_SEALED,
            Message::ReadJob { .. } => READ_JOB,
            Message::ReadDone { .. } => READ_DONE,
            Message::CreatePartition { .. } => CREATE_PARTITION,
            Message::PartitionCreated { .. } => PARTITION_CREATED,
            Message::PartitionExists => PARTITION_EXISTS,
            Message::LocatePartition { .. } => LOCATE_PARTITION,
            Message::PartitionLocated { .. } => PARTITION_LOCATED,
            Message::RegisterPartitionServer { .. } => REGISTER_PARTITION_SERVER,
            Message::PartitionServerRegistered => PARTITION_SERVER_REGISTERED,
            Message::Promise { .. } => PROMISE,
            Message::Promised { .. } => PROMISED,
            Message::Appoint { .. } => APPOINT,
            Message::Appointed { .. } => APPOINTED,
            Message::Append { .. } => APPEND,
            Message::Appended { .. } => APPENDED,
            Message::Mismatch { .. } => MISMATCH,
            Message::Stale { .. } => STALE,
            Message::GetHead { .. } => GET_HEAD,
            Message::Head { .. } => HEAD,
            Message::GetEntry { .. } => GET_ENTRY,
            Message::Entry { .. } => ENTRY,
            Message::Commit { .. } => COMMIT,
            Message::Committed { .. } => COMMITTED,
            Message::CommitRejected { .. } => COMMIT_REJECTED,
            Message::NotPrimary => NOT_PRIMARY,
            Message::NotReady => NOT_READY,
            Message::Evaluate { .. } => EVALUATE,
            Message::Verdict { .. } => VERDICT,
        }
    }

    /// The name of the message kind `kind`, as in [`kind`](Self::kind), or `"unknown"`.
    pub fn kind_name(kind: u8) -> &'static str {
        match kind {
            PING => "Ping",
            PONG => "Pong",
            REGISTER_CLIENT => "RegisterClient",
            CLIENT_REGISTERED => "ClientRegistered",
            NEXT_BLOCK => "NextBlock",
            BLOCK_ASSIGNED => "BlockAssigned",
            NO_SERVERS => "NoServers",
            LOCATE => "Locate",
            LOCATED => "Located",
            NOT_FOUND => "NotFound",
            COUNT_SERVERS => "CountServers",
            SERVER_COUNT => "ServerCount",
            REGISTER_SERVER => "RegisterServer",
            SERVER_REGISTERED => "ServerRegistered",
            HEARTBEAT => "Heartbeat",
            REREGISTER => "Reregister",
            NEW_BLOCK => "NewBlock",
            OK => "Ok",
            WRITE_TO => "WriteTo",
            WRITTEN => "Written",
            REJECTED => "Rejected",
            READ => "Read",
            ALLOCATION => "Allocation",
            CHUNK => "Chunk",
            REQUEST_SEAL => "RequestSeal",
            FREEZE => "Freeze",
            FROZEN => "Frozen",
            ALREADY_SEALED => "AlreadySealed",
            BUILD => "Build",
            BUILT => "Built",
            BUILD_FAILED => "BuildFailed",
            FETCH_ALLOCATIONS => "FetchAllocations",
            ALLOCATIONS => "Allocations",
            FETCH => "Fetch",
            FETCHED => "Fetched",
            READ_SEALED => "ReadSealed",
            SEALED_PIECE => "SealedPiece",
            DROP => "Drop",
            FETCH_FAILED => "FetchFailed",
            BUILD_SEALED => "BuildSealed",
            CHECK_SEALED => "CheckSealed",
            SEALED_BUILT => "SealedBuilt",
            SCRUB_SEALED => "ScrubSealed",
            READ_JOB => "ReadJob",
            READ_DONE => "ReadDone",
            CREATE_PARTITION => "CreatePartition",
            PARTITION_CREATED => "PartitionCreated",
            PARTITION_EXISTS => "PartitionExists",
            LOCATE_PARTITION => "LocatePartition",
            PARTITION_LOCATED => "PartitionLocated",
            REGISTER_PARTITION_SERVER => "RegisterPartitionServer",
            PARTITION_SERVER_REGISTERED => "PartitionServerRegistered",
            PROMISE => "Promise",
            PROMISED => "Promised",
            APPOINT => "Appoint",
            APPOINTED => "Appointed",
            APPEND => "Append",
            APPENDED => "Appended",
            MISMATCH => "Mismatch",
            STALE => "Stale",
            GET_HEAD => "GetHead",
            HEAD => "Head",
            GET_ENTRY => "GetEntry",
            ENTRY => "Entry",
            COMMIT => "Commit",
            COMMITTED => "Committed",
            COMMIT_REJECTED => "CommitRejected",
            NOT_PRIMARY => "NotPrimary",
            NOT_READY => "NotReady",
            EVALUATE => "Evaluate",
            VERDICT => "Verdict",
            _ => "unknown",
        }
    }

    pub(super) fn encode_body(&self, w: &mut Writer) {
        match self {
            Message::Ping { token } | Message::Pong { token } => w.u64(*token),
            Message::RegisterClient
            | Message::NoServers
            | Message::NotFound
            | Message::CountServers
            | Message::Heartbeat
            | Message::Reregister
            | Message::Ok => {}
            Message::ClientRegistered { client_id } => w.u32(*client_id),
            Message::ServerCount {
                block_servers,
                partition_servers,
            } => {
                w.u32(*block_servers);
                w.u32(*partition_servers);
            }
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
            Message::PartitionExists
            | Message::PartitionServerRegistered
            | Message::NotPrimary
            | Message::NotReady => {}
            Message::BuildSealed {
                job,
                block_id,
                chunk_size,
                sync,
                rows,
            } => {
                w.u64(*job);
                w.u64(*block_id);
                w.u32(*chunk_size);
                w.bool(*sync);
                rows.encode(w);
            }
            Message::CheckSealed {
                job,
                block_id,
                sync,
            } => {
                w.u64(*job);
                w.u64(*block_id);
                w.bool(*sync);
            }
            Message::SealedBuilt { job, outcome } => {
                w.u64(*job);
                outcome.encode(w);
            }
            Message::ScrubSealed {
                job,
                block_id,
                length,
                checksum,
            } => {
                w.u64(*job);
                w.u64(*block_id);
                w.u64(*length);
                w.u32(*checksum);
            }
            Message::ReadJob {
                job,
                block_id,
                offset,
                length,
                task,
            } => {
                w.u64(*job);
                w.u64(*block_id);
                w.u64(*offset);
                w.u32(*length);
                task.encode(w);
            }
            Message::ReadDone { job, outcome } => {
                w.u64(*job);
                outcome.encode(w);
            }
            Message::CreatePartition { name, kind, caps } => {
                w.name(name);
                w.name(kind);
                caps.encode(w);
            }
            Message::PartitionCreated { partition_id } | Message::GetHead { partition_id } => {
                w.u64(*partition_id)
            }
            Message::LocatePartition { name } => w.name(name),
            Message::PartitionLocated {
                partition_id,
                kind,
                caps,
                epoch,
                primary,
                members,
            } => {
                w.u64(*partition_id);
                w.name(kind);
                caps.encode(w);
                w.u64(*epoch);
                w.option_u64(primary.map(|p| p.0));
                w.nodes(members);
            }
            Message::RegisterPartitionServer { partitions } => {
                w.u32(partitions.len() as u32);
                for held in partitions {
                    held.encode(w);
                }
            }
            Message::Promise {
                partition_id,
                epoch,
                meta,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
                meta.encode(w);
            }
            Message::Promised {
                partition_id,
                epoch,
                promise,
                fresh,
                last_epoch,
                length,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
                w.u64(*promise);
                w.bool(*fresh);
                w.u64(*last_epoch);
                w.u64(*length);
            }
            Message::Appoint {
                partition_id,
                epoch,
                primary,
                members,
                meta,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
                w.u64(primary.0);
                w.nodes(members);
                meta.encode(w);
            }
            Message::Appointed {
                partition_id,
                epoch,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
            }
            Message::Append {
                partition_id,
                epoch,
                from,
                previous_epoch,
                entries,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
                w.u64(*from);
                w.u64(*previous_epoch);
                w.u32(entries.len() as u32);
                for entry in entries {
                    entry.encode(w);
                }
            }
            Message::Appended {
                partition_id,
                epoch,
                length,
            }
            | Message::Mismatch {
                partition_id,
                epoch,
                length,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
                w.u64(*length);
            }
            Message::Stale {
                partition_id,
                promise,
            } => {
                w.u64(*partition_id);
                w.u64(*promise);
            }
            Message::Head { epoch, index, root } => {
                w.u64(*epoch);
                w.u64(*index);
                w.option_u128(*root);
            }
            Message::GetEntry {
                partition_id,
                index,
            } => {
                w.u64(*partition_id);
                w.u64(*index);
            }
            Message::Entry { index, root } | Message::Committed { index, root } => {
                w.u64(*index);
                w.option_u128(*root);
            }
            Message::Commit {
                partition_id,
                epoch,
                commit_id,
                base_index,
                base_root,
                root,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
                w.u64(*commit_id);
                w.u64(*base_index);
                w.option_u128(*base_root);
                w.option_u128(*root);
            }
            Message::CommitRejected {
                reason,
                head_index,
                head_root,
            } => {
                reason.encode(w);
                w.u64(*head_index);
                w.option_u128(*head_root);
            }
            Message::Evaluate {
                job,
                base_index,
                base_root,
                head_index,
                head_root,
                proposal,
            } => {
                w.u64(*job);
                w.u64(*base_index);
                w.option_u128(*base_root);
                w.u64(*head_index);
                w.option_u128(*head_root);
                w.option_u128(*proposal);
            }
            Message::Verdict { job, outcome } => {
                w.u64(*job);
                outcome.encode(w);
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
            COUNT_SERVERS => Message::CountServers,
            SERVER_COUNT => Message::ServerCount {
                block_servers: r.u32()?,
                partition_servers: r.u32()?,
            },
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
            BUILD_SEALED => Message::BuildSealed {
                job: r.u64()?,
                block_id: r.u64()?,
                chunk_size: r.u32()?,
                sync: r.bool()?,
                rows: RowPiece::decode(r)?,
            },
            CHECK_SEALED => Message::CheckSealed {
                job: r.u64()?,
                block_id: r.u64()?,
                sync: r.bool()?,
            },
            SEALED_BUILT => Message::SealedBuilt {
                job: r.u64()?,
                outcome: DiskOutcome::decode(r)?,
            },
            SCRUB_SEALED => Message::ScrubSealed {
                job: r.u64()?,
                block_id: r.u64()?,
                length: r.u64()?,
                checksum: r.u32()?,
            },
            READ_JOB => Message::ReadJob {
                job: r.u64()?,
                block_id: r.u64()?,
                offset: r.u64()?,
                length: r.u32()?,
                task: ReadTask::decode(r)?,
            },
            READ_DONE => Message::ReadDone {
                job: r.u64()?,
                outcome: ReadOutcome::decode(r)?,
            },
            CREATE_PARTITION => Message::CreatePartition {
                name: r.name()?,
                kind: r.name()?,
                caps: TreeCaps::decode(r)?,
            },
            PARTITION_CREATED => Message::PartitionCreated {
                partition_id: r.u64()?,
            },
            PARTITION_EXISTS => Message::PartitionExists,
            LOCATE_PARTITION => Message::LocatePartition { name: r.name()? },
            PARTITION_LOCATED => Message::PartitionLocated {
                partition_id: r.u64()?,
                kind: r.name()?,
                caps: TreeCaps::decode(r)?,
                epoch: r.u64()?,
                primary: r.option_u64()?.map(NodeId),
                members: r.nodes()?,
            },
            REGISTER_PARTITION_SERVER => {
                let n = r.count(HELD_LEN)?;
                let partitions = (0..n)
                    .map(|_| HeldPartition::decode(r))
                    .collect::<Result<_, _>>()?;
                Message::RegisterPartitionServer { partitions }
            }
            PARTITION_SERVER_REGISTERED => Message::PartitionServerRegistered,
            PROMISE => Message::Promise {
                partition_id: r.u64()?,
                epoch: r.u64()?,
                meta: PartitionMeta::decode(r)?,
            },
            PROMISED => Message::Promised {
                partition_id: r.u64()?,
                epoch: r.u64()?,
                promise: r.u64()?,
                fresh: r.bool()?,
                last_epoch: r.u64()?,
                length: r.u64()?,
            },
            APPOINT => Message::Appoint {
                partition_id: r.u64()?,
                epoch: r.u64()?,
                primary: NodeId(r.u64()?),
                members: r.nodes()?,
                meta: PartitionMeta::decode(r)?,
            },
            APPOINTED => Message::Appointed {
                partition_id: r.u64()?,
                epoch: r.u64()?,
            },
            APPEND => {
                let partition_id = r.u64()?;
                let epoch = r.u64()?;
                let from = r.u64()?;
                let previous_epoch = r.u64()?;
                let n = r.count(ENTRY_LEN)?;
                let entries: Vec<LogEntry> = (0..n)
                    .map(|_| LogEntry::decode(r))
                    .collect::<Result<_, _>>()?;
                let in_order = entries
                    .iter()
                    .enumerate()
                    .all(|(i, e)| Some(e.index) == from.checked_add(i as u64));
                if from == 0 || !in_order {
                    return Err(WireError::Invalid("an append's entries are out of place"));
                }
                Message::Append {
                    partition_id,
                    epoch,
                    from,
                    previous_epoch,
                    entries,
                }
            }
            APPENDED => Message::Appended {
                partition_id: r.u64()?,
                epoch: r.u64()?,
                length: r.u64()?,
            },
            MISMATCH => Message::Mismatch {
                partition_id: r.u64()?,
                epoch: r.u64()?,
                length: r.u64()?,
            },
            STALE => Message::Stale {
                partition_id: r.u64()?,
                promise: r.u64()?,
            },
            GET_HEAD => Message::GetHead {
                partition_id: r.u64()?,
            },
            HEAD => Message::Head {
                epoch: r.u64()?,
                index: r.u64()?,
                root: r.option_u128()?,
            },
            GET_ENTRY => Message::GetEntry {
                partition_id: r.u64()?,
                index: r.u64()?,
            },
            ENTRY => Message::Entry {
                index: r.u64()?,
                root: r.option_u128()?,
            },
            COMMIT => Message::Commit {
                partition_id: r.u64()?,
                epoch: r.u64()?,
                commit_id: r.u64()?,
                base_index: r.u64()?,
                base_root: r.option_u128()?,
                root: r.option_u128()?,
            },
            COMMITTED => Message::Committed {
                index: r.u64()?,
                root: r.option_u128()?,
            },
            COMMIT_REJECTED => Message::CommitRejected {
                reason: CommitRejection::decode(r)?,
                head_index: r.u64()?,
                head_root: r.option_u128()?,
            },
            NOT_PRIMARY => Message::NotPrimary,
            NOT_READY => Message::NotReady,
            EVALUATE => Message::Evaluate {
                job: r.u64()?,
                base_index: r.u64()?,
                base_root: r.option_u128()?,
                head_index: r.u64()?,
                head_root: r.option_u128()?,
                proposal: r.option_u128()?,
            },
            VERDICT => Message::Verdict {
                job: r.u64()?,
                outcome: Outcome::decode(r)?,
            },
            other => return Err(WireError::UnknownKind(other)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::partition::MAX_DETAIL;
    use crate::wire::{HEADER_LEN, MAX_FRAME, decode_frame, encode_frame};

    /// One of every message, with fields that are not all zero.
    fn disk_messages() -> Vec<Message> {
        use crate::wire::disk::{TableRow, row_pieces};
        let rows: Vec<SealRow> = (0..5)
            .map(|i| SealRow {
                id: i * 3,
                offset: 16 + i * 30,
                length: 14,
                checksum: 7 * i as u32,
            })
            .collect();
        let table: Vec<TableRow> = (0..4)
            .map(|i| TableRow {
                first: i * 9,
                offset: 16 + i * 100,
                stored: 100,
                raw: 100,
                checksum: i as u32,
            })
            .collect();
        let mut out = Vec::new();
        for (i, rows) in row_pieces(&rows).into_iter().enumerate() {
            out.push(Message::BuildSealed {
                job: 40 + i as u64,
                block_id: 7,
                chunk_size: 128,
                sync: i % 2 == 0,
                rows,
            });
        }
        out.push(Message::BuildSealed {
            job: 1,
            block_id: 2,
            chunk_size: 1,
            sync: false,
            rows: row_pieces::<SealRow>(&[]).remove(0),
        });
        out.push(Message::CheckSealed {
            job: 9,
            block_id: 3,
            sync: true,
        });
        for table in row_pieces(&table) {
            out.push(Message::SealedBuilt {
                job: 9,
                outcome: DiskOutcome::Sealed {
                    length: 1 << 25,
                    checksum: 77,
                    codec: 0,
                    table,
                },
            });
        }
        out.push(Message::SealedBuilt {
            job: 10,
            outcome: DiskOutcome::Damaged { ids: vec![1, 5, 9] },
        });
        out.push(Message::SealedBuilt {
            job: 11,
            outcome: DiskOutcome::Failed,
        });
        out.push(Message::ScrubSealed {
            job: 12,
            block_id: 4,
            length: 1 << 25,
            checksum: 78,
        });
        for whole in [true, false] {
            out.push(Message::SealedBuilt {
                job: 12,
                outcome: DiskOutcome::Scrubbed { whole },
            });
        }
        for task in [
            ReadTask::Stored,
            ReadTask::Answer {
                client: NodeId(7),
                request_id: 1 << 40,
                neighbours: true,
                codec: 0,
                raw: 300,
                checksum: 79,
                local: (3 << 32) | 4,
            },
        ] {
            out.push(Message::ReadJob {
                job: 13,
                block_id: 5,
                offset: 1 << 20,
                length: 290,
                task,
            });
        }
        for outcome in [
            ReadOutcome::Stored {
                bytes: vec![1, 2, 3],
            },
            ReadOutcome::Stored { bytes: Vec::new() },
            ReadOutcome::Answered,
            ReadOutcome::Failed,
        ] {
            out.push(Message::ReadDone { job: 13, outcome });
        }
        out
    }

    fn every_message() -> Vec<Message> {
        let servers = vec![NodeId(3), NodeId(u64::MAX), NodeId(0)];
        let mut out = vec![
            Message::Ping { token: 42 },
            Message::Pong { token: u64::MAX },
            Message::RegisterClient,
            Message::ClientRegistered { client_id: 7 },
            Message::CountServers,
            Message::ServerCount {
                block_servers: 3,
                partition_servers: u32::MAX,
            },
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
        out.extend(disk_messages());
        out.extend(partition_messages());
        out
    }

    fn caps() -> TreeCaps {
        TreeCaps {
            max_leaf_size: 4096,
            max_branch_entries: 102,
            max_root_entries: 136,
        }
    }

    fn meta() -> PartitionMeta {
        PartitionMeta {
            name: "users-db".to_string(),
            kind: "records".to_string(),
            caps: caps(),
        }
    }

    /// One of every partition message, with fields that are not all zero.
    fn partition_messages() -> Vec<Message> {
        let members = vec![NodeId(500), NodeId(501), NodeId(502)];
        let entries = vec![
            LogEntry {
                index: 7,
                epoch: 2,
                commit_id: (5 << 32) | 9,
                root: Some(u128::MAX - 3),
            },
            LogEntry {
                index: 8,
                epoch: 3,
                commit_id: 0,
                root: None,
            },
        ];
        let mut out = vec![
            Message::CreatePartition {
                name: "ü".repeat(127),
                kind: "records".to_string(),
                caps: caps(),
            },
            Message::PartitionCreated { partition_id: 3 },
            Message::PartitionExists,
            Message::LocatePartition {
                name: "x".to_string(),
            },
            Message::PartitionLocated {
                partition_id: 4,
                kind: "head-only".to_string(),
                caps: caps(),
                epoch: 9,
                primary: Some(NodeId(501)),
                members: members.clone(),
            },
            Message::PartitionLocated {
                partition_id: 4,
                kind: "k".to_string(),
                caps: caps(),
                epoch: 10,
                primary: None,
                members: members.clone(),
            },
            Message::RegisterPartitionServer {
                partitions: Vec::new(),
            },
            Message::RegisterPartitionServer {
                partitions: vec![
                    HeldPartition {
                        partition_id: 1,
                        promise: 4,
                        last_epoch: 3,
                        length: 100,
                        primary: true,
                    },
                    HeldPartition {
                        partition_id: 2,
                        promise: 1,
                        last_epoch: 0,
                        length: 0,
                        primary: false,
                    },
                ],
            },
            Message::PartitionServerRegistered,
            Message::Promise {
                partition_id: 5,
                epoch: 6,
                meta: meta(),
            },
            Message::Promised {
                partition_id: 5,
                epoch: 6,
                promise: 7,
                fresh: true,
                last_epoch: 4,
                length: 1 << 40,
            },
            Message::Appoint {
                partition_id: 5,
                epoch: 6,
                primary: NodeId(502),
                members,
                meta: meta(),
            },
            Message::Appointed {
                partition_id: 5,
                epoch: 6,
            },
            Message::Append {
                partition_id: 5,
                epoch: 3,
                from: 7,
                previous_epoch: 2,
                entries,
            },
            Message::Append {
                partition_id: 5,
                epoch: 3,
                from: 1,
                previous_epoch: 0,
                entries: Vec::new(),
            },
            Message::Appended {
                partition_id: 5,
                epoch: 3,
                length: 8,
            },
            Message::Mismatch {
                partition_id: 5,
                epoch: 3,
                length: 2,
            },
            Message::Stale {
                partition_id: 5,
                promise: 11,
            },
            Message::GetHead { partition_id: 6 },
            Message::Head {
                epoch: 2,
                index: 0,
                root: None,
            },
            Message::Head {
                epoch: 2,
                index: 5,
                root: Some(1),
            },
            Message::GetEntry {
                partition_id: 6,
                index: 3,
            },
            Message::Entry {
                index: 3,
                root: Some(u128::MAX),
            },
            Message::Commit {
                partition_id: 6,
                epoch: 2,
                commit_id: u64::MAX,
                base_index: 4,
                base_root: Some(17),
                root: None,
            },
            Message::Committed {
                index: 9,
                root: Some(18),
            },
            Message::NotPrimary,
            Message::NotReady,
            Message::Evaluate {
                job: 12,
                base_index: 4,
                base_root: None,
                head_index: 6,
                head_root: Some(20),
                proposal: Some(21),
            },
        ];
        let reasons = [
            CommitRejection::Stale,
            CommitRejection::Conflict(vec![7; MAX_DETAIL]),
            CommitRejection::Conflict(Vec::new()),
            CommitRejection::UnknownBase,
            CommitRejection::BaseTooOld,
            CommitRejection::Busy,
            CommitRejection::Unavailable,
            CommitRejection::Superseded,
        ];
        for reason in reasons.clone() {
            out.push(Message::CommitRejected {
                reason,
                head_index: 3,
                head_root: Some(4),
            });
        }
        let outcomes = [Outcome::Accept, Outcome::Merged(Some(5)), Outcome::Failed]
            .into_iter()
            .chain([Outcome::Merged(None)])
            .chain(reasons.into_iter().map(Outcome::Reject));
        for (job, outcome) in outcomes.enumerate() {
            out.push(Message::Verdict {
                job: job as u64,
                outcome,
            });
        }
        out
    }

    /// A frame of `kind` whose body is `body`, as it would arrive.
    fn raw_frame(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(crate::wire::VERSION);
        w.u8(kind);
        w.u16(0);
        w.u64(1);
        w.u64(2);
        w.u32(body.len() as u32);
        w.raw(body);
        w.into_bytes()
    }

    #[test]
    fn partition_fields_are_checked_on_decode() {
        let invalid = |kind: u8, body: Vec<u8>| {
            assert!(
                matches!(
                    decode_frame(&raw_frame(kind, &body)),
                    Err(WireError::Invalid(_))
                ),
                "kind {kind}"
            );
        };
        // An empty name, and one that is not UTF-8.
        invalid(LOCATE_PARTITION, vec![0]);
        invalid(LOCATE_PARTITION, vec![2, 0xc3, 0x28]);
        // A detail over 1 KiB.
        let mut w = Writer::new();
        CommitRejection::Conflict(vec![1; MAX_DETAIL + 1]).encode(&mut w);
        w.u64(0);
        w.option_u128(None);
        invalid(COMMIT_REJECTED, w.into_bytes());
        // An entry out of place, and one with root bits but no root.
        let append = |from: u64, entry: LogEntry, has_root: u8| {
            let mut w = Writer::new();
            for v in [1, 2, from, 0] {
                w.u64(v);
            }
            w.u32(1);
            w.u64(entry.index);
            w.u64(entry.epoch);
            w.u64(entry.commit_id);
            w.u8(has_root);
            w.u128(entry.root.unwrap_or(0));
            w.into_bytes()
        };
        let entry = LogEntry {
            index: 4,
            epoch: 1,
            commit_id: 1,
            root: Some(3),
        };
        invalid(APPEND, append(5, entry, 1));
        invalid(APPEND, append(0, LogEntry { index: 0, ..entry }, 1));
        invalid(APPEND, append(4, entry, 0));
        invalid(APPEND, append(4, entry, 2));
        assert!(decode_frame(&raw_frame(APPEND, &append(4, entry, 1))).is_ok());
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
        // Every one of the 71 variants appears, some more than once.
        assert_eq!(kinds.len(), 71);
    }

    #[test]
    fn every_kind_is_named_as_its_variant() {
        for message in every_message() {
            let debug = format!("{message:?}");
            let variant = debug.split([' ', '{', '(']).next().unwrap();
            assert_eq!(Message::kind_name(message.kind()), variant);
        }
        assert_eq!(Message::kind_name(0), "unknown");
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
