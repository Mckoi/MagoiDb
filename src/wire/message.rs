//! Every message the services send, with a hand-written encoding for each.

use super::disk::{DiskOutcome, ReadOutcome, ReadTask, RowPiece, SealRow};
use super::partition::{
    CommitRejection, ENTRY_LEN, HELD_LEN, HeldPartition, LogEntry, Outcome, PartitionMeta, TreeCaps,
};
use super::retention::{KeptSnapshot, Retention};
use super::runs::{MAX_LIST_IDS, Piece, RUN_LEN, Run};
use super::sweep::{ListedBlock, ListedPartition, SnapshotSpan, Sweep};
use super::{NodeId, Reader, Time, WireError, Writer};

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

/// How a [`Message::Rewrite`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewriteEnd {
    /// The block's sealed file now holds only what was to be kept. It is the one of this
    /// length and checksum.
    Sealed { length: u64, checksum: u32 },
    /// The block was deleted.
    Freed,
    /// The file does not hold this allocation, which was to be kept. The number is the
    /// allocation's id within the block. The one who asked is at fault, so nothing was done.
    Missing { id: u64 },
    /// The lookup service does not allow it now, because of the state the block is in. The
    /// block may also have another sealed file than the one named by now.
    Refused,
    /// No server could do it.
    Failed,
}

impl RewriteEnd {
    fn encode(&self, w: &mut Writer) {
        match *self {
            RewriteEnd::Sealed { length, checksum } => {
                w.u8(0);
                w.u64(length);
                w.u32(checksum);
            }
            RewriteEnd::Freed => w.u8(1),
            RewriteEnd::Missing { id } => {
                w.u8(2);
                w.u64(id);
            }
            RewriteEnd::Refused => w.u8(3),
            RewriteEnd::Failed => w.u8(4),
        }
    }

    fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(match r.u8()? {
            0 => RewriteEnd::Sealed {
                length: r.u64()?,
                checksum: r.u32()?,
            },
            1 => RewriteEnd::Freed,
            2 => RewriteEnd::Missing { id: r.u64()? },
            3 => RewriteEnd::Refused,
            4 => RewriteEnd::Failed,
            _ => return Err(WireError::Invalid("unknown end of a rewrite")),
        })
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
    /// The server could not write its file, or, answering a partition's `GetEntry`,
    /// read the entry from its old file.
    Io,
    /// The block belongs to another group than the one the client writes for. Only a fault
    /// in a client causes this.
    WrongGroup,
}

impl RejectReason {
    const ALL: [RejectReason; 8] = [
        RejectReason::Corrupt,
        RejectReason::TooLarge,
        RejectReason::Conflict,
        RejectReason::UnknownBlock,
        RejectReason::NotOpen,
        RejectReason::Full,
        RejectReason::Io,
        RejectReason::WrongGroup,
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
    /// Asks for an open block of `group` to write to. `full` names a block that the client
    /// found full. It may be of any group. It leaves its pool and is sealed. `failed` names
    /// a block on which a write just failed, and which the client would rather not be given
    /// again. The answer is `BlockAssigned`, `NoServers`, or `NotFound` if there is no such
    /// group.
    NextBlock {
        group: u32,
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
    /// Asks for the partitions with an id above `after`. Answered with a `PartitionList`,
    /// in order of id.
    ListPartitions {
        after: u64,
    },
    /// `done` says that no partition comes after these.
    PartitionList {
        partitions: Vec<ListedPartition>,
        done: bool,
    },
    /// Asks for the retention of the partition `name` to be set, or that of partitions made
    /// later if there is no name. Answered `RetentionIs`, `NotFound`, `RetentionTooShort` or
    /// `SnapshotsTooClose`.
    /// With `only_check` nothing is set, and the answer says whether it could be.
    SetRetention {
        name: Option<String>,
        retention: Retention,
        only_check: bool,
    },
    /// Asks for the retention of the partition `name`, or that of partitions made later.
    GetRetention {
        name: Option<String>,
    },
    RetentionIs {
        retention: Retention,
    },
    /// A window must be at least `least` milliseconds long.
    RetentionTooShort {
        least: u64,
    },
    /// Snapshots must be at least `least` milliseconds apart.
    SnapshotsTooClose {
        least: u64,
    },
    /// Asks for the partition's cut to be moved to `cut`, which was worked out from
    /// `retention`. It is refused if that is not the partition's retention any more. `added`
    /// are versions before the cut to keep as snapshots, in order. The snapshots with an index
    /// below `drop_before` are not kept any more.
    MoveCut {
        partition_id: u64,
        cut: u64,
        retention: Retention,
        added: Vec<KeptSnapshot>,
        drop_before: u64,
    },
    /// Asks which snapshots the partition `name` keeps. Answered `SnapshotsAre` or `NotFound`.
    GetSnapshots {
        name: String,
    },
    /// The partition's snapshots, in order. They are complete up to the version `cut`, the last
    /// cut that was taken. The partition's log may not hold it yet.
    SnapshotsAre {
        cut: u64,
        snapshots: Vec<KeptSnapshot>,
    },
    /// Whether the cut will be moved. It has moved once a committed entry holds it.
    CutTaken {
        taken: bool,
    },
    /// Asks for the blocks of `group` with the id `from` or above. Answered with a
    /// `BlockList`, in order of id.
    ListBlocks {
        group: u32,
        from: u64,
    },
    /// The group's line now, and its blocks. `done` says that no block comes after these.
    BlockList {
        line: u64,
        blocks: Vec<ListedBlock>,
        done: bool,
    },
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
    /// Creates an empty open block of `group`. Repeatable, for the same group.
    NewBlock {
        block_id: u64,
        group: u32,
    },
    /// The block exists.
    Ok,
    /// Stores an allocation in a block of `group`.
    WriteTo {
        alloc_id: u128,
        group: u32,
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
    /// Asks a block server how much a block it holds has stored in it.
    MeasureBlock {
        block_id: u64,
    },
    /// The bytes of the block's allocations, each counted with the 12 bytes that a sealed
    /// file adds to it.
    BlockMeasured {
        block_id: u64,
        bytes: u64,
    },
    /// Asks the lookup service to seal an open block now. Tests and tools send it.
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
    /// The lookup service tells a server to delete a block. Either the server is not in the
    /// block's set, or the block was freed.
    Drop {
        block_id: u64,
    },
    /// The server has deleted the block's files, or had none.
    Dropped {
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

    // Giving space back.
    /// Asks for the sealed file of `length` and `checksum` to be replaced by one that holds
    /// only the allocations in `keep`. If `keep` is empty, the block is deleted. The sweeper
    /// sends this to the lookup service, which chooses a server and sends it on. The list
    /// goes in pieces.
    Rewrite {
        block_id: u64,
        length: u64,
        checksum: u32,
        keep: Piece,
    },
    /// The answer to a `Rewrite`, once there is one. `length` and `checksum` are those of the
    /// request.
    RewriteEnded {
        block_id: u64,
        length: u64,
        checksum: u32,
        end: RewriteEnd,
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
    /// Asks the disk worker to write a new sealed file of `block_id` under the job's
    /// temporary name, synced if `sync`. It holds only the allocations in `keep`, taken from
    /// the block's sealed file, which must have this length and checksum. The list goes in
    /// pieces.
    RewriteSealed {
        job: u64,
        block_id: u64,
        length: u64,
        checksum: u32,
        chunk_size: u32,
        sync: bool,
        keep: Piece,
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
        group: u32,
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
    /// them, 0 when `from` is 1. Entries up to `commit` are committed. Empty, it is a
    /// heartbeat and a probe.
    Append {
        partition_id: u64,
        epoch: u64,
        from: u64,
        previous_epoch: u64,
        commit: u64,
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

    // The lookup service and a partition's primary.
    /// Asks for an entry whose line is `line` or above, and whose cut is `cut` or above, to
    /// be added to the partition's log. It is answered `LineMoved` each time, and is asked
    /// again until the answer says that such an entry is committed.
    MoveLine {
        partition_id: u64,
        epoch: u64,
        line: u64,
        cut: u64,
    },
    /// The last committed entry of the partition's log has the line `line` and the cut `cut`.
    LineMoved {
        partition_id: u64,
        line: u64,
        cut: u64,
    },

    // A client and a partition's primary.
    GetHead {
        partition_id: u64,
    },
    /// The head: the last committed entry, with the line and the cut it holds.
    Head {
        epoch: u64,
        index: u64,
        root: Option<u128>,
        line: u64,
        cut: u64,
    },
    GetEntry {
        partition_id: u64,
        index: u64,
    },
    /// Asks for the version that was the newest at `time`, which is the last committed entry
    /// added at that time or before. The answer is `Entry`, `NotFound` if there was none, or
    /// `Reclaimed`.
    GetVersion {
        partition_id: u64,
        time: Time,
    },
    /// A committed entry. Answered `NotFound` past the head.
    Entry {
        index: u64,
        root: Option<u128>,
    },
    /// The entry asked for is before the cut. Its version is not kept any more, unless a
    /// snapshot has the root `root`.
    Reclaimed {
        index: u64,
        root: Option<u128>,
    },
    /// Asks for the committed entries from `from` on, `most` at the most, or as many as one
    /// reply holds. Entries before the cut are given too, though the blocks of their versions
    /// may be gone.
    GetEntries {
        partition_id: u64,
        from: u64,
        most: u64,
    },
    /// Committed entries in order, none if `from` is past the head. `head` is the index of
    /// the last committed entry, and `cut` is the cut it holds.
    Entries {
        head: u64,
        cut: u64,
        entries: Vec<LogEntry>,
    },
    /// Asks for `root`, built on the entry `base_index` whose root is `base_root`, to
    /// be added. The client wrote its blocks for `group`. `oldest` is the oldest block it
    /// stored anything in, or `None` if it stored nothing.
    Commit {
        partition_id: u64,
        epoch: u64,
        commit_id: u64,
        base_index: u64,
        base_root: Option<u128>,
        root: Option<u128>,
        group: u32,
        oldest: Option<u64>,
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
    /// `between` holds the root of each entry after the base and before the head,
    /// oldest first, leaving out an entry whose root is the root before it, or `None`
    /// when there were more than the server sends.
    Evaluate {
        job: u64,
        base_index: u64,
        base_root: Option<u128>,
        head_index: u64,
        head_root: Option<u128>,
        proposal: Option<u128>,
        between: Option<Vec<Option<u128>>>,
    },
    Verdict {
        job: u64,
        outcome: Outcome,
    },

    // The parts of the sweeper, and who asks it.
    Sweep(Box<Sweep>),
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
const GET_VERSION: u8 = 86;
const MOVE_LINE: u8 = 87;
const LINE_MOVED: u8 = 88;
const LIST_PARTITIONS: u8 = 89;
const PARTITION_LIST: u8 = 90;
const LIST_BLOCKS: u8 = 91;
const BLOCK_LIST: u8 = 92;
const MEASURE_BLOCK: u8 = 93;
const BLOCK_MEASURED: u8 = 94;
const GET_ENTRIES: u8 = 95;
const ENTRIES: u8 = 96;
const SWEEP: u8 = 97;
const DROPPED: u8 = 98;
const REWRITE: u8 = 99;
const REWRITE_ENDED: u8 = 100;
const REWRITE_SEALED: u8 = 101;
const RECLAIMED: u8 = 102;
const SET_RETENTION: u8 = 103;
const GET_RETENTION: u8 = 104;
const RETENTION_IS: u8 = 105;
const RETENTION_TOO_SHORT: u8 = 106;
const MOVE_CUT: u8 = 107;
const CUT_TAKEN: u8 = 108;
const SNAPSHOTS_TOO_CLOSE: u8 = 109;
const GET_SNAPSHOTS: u8 = 110;
const SNAPSHOTS_ARE: u8 = 111;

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

fn option_name(w: &mut Writer, name: Option<&str>) {
    w.bool(name.is_some());
    if let Some(name) = name {
        w.name(name);
    }
}

fn read_option_name(r: &mut Reader) -> Result<Option<String>, WireError> {
    Ok(if r.bool()? { Some(r.name()?) } else { None })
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
            Message::Dropped { .. } => DROPPED,
            Message::Rewrite { .. } => REWRITE,
            Message::RewriteEnded { .. } => REWRITE_ENDED,
            Message::RewriteSealed { .. } => REWRITE_SEALED,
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
            Message::GetVersion { .. } => GET_VERSION,
            Message::MoveLine { .. } => MOVE_LINE,
            Message::LineMoved { .. } => LINE_MOVED,
            Message::Reclaimed { .. } => RECLAIMED,
            Message::SetRetention { .. } => SET_RETENTION,
            Message::GetRetention { .. } => GET_RETENTION,
            Message::RetentionIs { .. } => RETENTION_IS,
            Message::RetentionTooShort { .. } => RETENTION_TOO_SHORT,
            Message::MoveCut { .. } => MOVE_CUT,
            Message::CutTaken { .. } => CUT_TAKEN,
            Message::SnapshotsTooClose { .. } => SNAPSHOTS_TOO_CLOSE,
            Message::GetSnapshots { .. } => GET_SNAPSHOTS,
            Message::SnapshotsAre { .. } => SNAPSHOTS_ARE,
            Message::ListPartitions { .. } => LIST_PARTITIONS,
            Message::PartitionList { .. } => PARTITION_LIST,
            Message::ListBlocks { .. } => LIST_BLOCKS,
            Message::BlockList { .. } => BLOCK_LIST,
            Message::MeasureBlock { .. } => MEASURE_BLOCK,
            Message::BlockMeasured { .. } => BLOCK_MEASURED,
            Message::GetEntries { .. } => GET_ENTRIES,
            Message::Entries { .. } => ENTRIES,
            Message::Sweep(_) => SWEEP,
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
            DROPPED => "Dropped",
            REWRITE => "Rewrite",
            REWRITE_ENDED => "RewriteEnded",
            REWRITE_SEALED => "RewriteSealed",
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
            GET_VERSION => "GetVersion",
            MOVE_LINE => "MoveLine",
            LINE_MOVED => "LineMoved",
            RECLAIMED => "Reclaimed",
            SET_RETENTION => "SetRetention",
            GET_RETENTION => "GetRetention",
            RETENTION_IS => "RetentionIs",
            RETENTION_TOO_SHORT => "RetentionTooShort",
            MOVE_CUT => "MoveCut",
            CUT_TAKEN => "CutTaken",
            SNAPSHOTS_TOO_CLOSE => "SnapshotsTooClose",
            GET_SNAPSHOTS => "GetSnapshots",
            SNAPSHOTS_ARE => "SnapshotsAre",
            LIST_PARTITIONS => "ListPartitions",
            PARTITION_LIST => "PartitionList",
            LIST_BLOCKS => "ListBlocks",
            BLOCK_LIST => "BlockList",
            MEASURE_BLOCK => "MeasureBlock",
            BLOCK_MEASURED => "BlockMeasured",
            GET_ENTRIES => "GetEntries",
            ENTRIES => "Entries",
            SWEEP => "Sweep",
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
            Message::NextBlock {
                group,
                full,
                failed,
            } => {
                w.u32(*group);
                w.option_u64(*full);
                w.option_u64(*failed);
            }
            Message::BlockAssigned { block_id, servers } => {
                w.u64(*block_id);
                w.nodes(servers);
            }
            Message::MoveLine {
                partition_id,
                epoch,
                line,
                cut,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
                w.u64(*line);
                w.u64(*cut);
            }
            Message::LineMoved {
                partition_id,
                line,
                cut,
            } => {
                w.u64(*partition_id);
                w.u64(*line);
                w.u64(*cut);
            }
            Message::SetRetention {
                name,
                retention,
                only_check,
            } => {
                option_name(w, name.as_deref());
                retention.encode(w);
                w.bool(*only_check);
            }
            Message::GetRetention { name } => option_name(w, name.as_deref()),
            Message::RetentionIs { retention } => retention.encode(w),
            Message::RetentionTooShort { least } => w.u64(*least),
            Message::SnapshotsTooClose { least } => w.u64(*least),
            Message::MoveCut {
                partition_id,
                cut,
                retention,
                added,
                drop_before,
            } => {
                w.u64(*partition_id);
                w.u64(*cut);
                retention.encode(w);
                w.u64(*drop_before);
                KeptSnapshot::encode_all(added, w);
            }
            Message::GetSnapshots { name } => w.name(name),
            Message::SnapshotsAre { cut, snapshots } => {
                w.u64(*cut);
                KeptSnapshot::encode_all(snapshots, w);
            }
            Message::Reclaimed { index, root } => {
                w.u64(*index);
                w.option_u128(*root);
            }
            Message::CutTaken { taken } => w.bool(*taken),
            Message::ListPartitions { after } => w.u64(*after),
            Message::PartitionList { partitions, done } => {
                w.bool(*done);
                w.u32(partitions.len() as u32);
                for p in partitions {
                    w.u64(p.partition_id);
                    w.u32(p.group);
                    w.name(&p.name);
                    p.retention.encode(w);
                    p.snapshots.encode(w);
                }
            }
            Message::ListBlocks { group, from } => {
                w.u32(*group);
                w.u64(*from);
            }
            Message::BlockList { line, blocks, done } => {
                w.u64(*line);
                w.bool(*done);
                w.u32(blocks.len() as u32);
                for b in blocks {
                    w.u64(b.block_id);
                    b.state.encode(w);
                    w.nodes(&b.servers);
                }
            }
            Message::MeasureBlock { block_id } => w.u64(*block_id),
            Message::BlockMeasured { block_id, bytes } => {
                w.u64(*block_id);
                w.u64(*bytes);
            }
            Message::GetEntries {
                partition_id,
                from,
                most,
            } => {
                w.u64(*partition_id);
                w.u64(*from);
                w.u64(*most);
            }
            Message::Entries { head, cut, entries } => {
                w.u64(*head);
                w.u64(*cut);
                w.u32(entries.len() as u32);
                for entry in entries {
                    entry.encode(w);
                }
            }
            Message::Sweep(sweep) => sweep.encode(w),
            Message::NewBlock { block_id, group } => {
                w.u64(*block_id);
                w.u32(*group);
            }
            Message::Locate { block_id }
            | Message::RequestSeal { block_id }
            | Message::Freeze { block_id }
            | Message::Drop { block_id }
            | Message::Dropped { block_id } => w.u64(*block_id),
            Message::Rewrite {
                block_id,
                length,
                checksum,
                keep,
            } => {
                w.u64(*block_id);
                w.u64(*length);
                w.u32(*checksum);
                encode_piece(keep, w);
            }
            Message::RewriteEnded {
                block_id,
                length,
                checksum,
                end,
            } => {
                w.u64(*block_id);
                w.u64(*length);
                w.u32(*checksum);
                end.encode(w);
            }
            Message::RewriteSealed {
                job,
                block_id,
                length,
                checksum,
                chunk_size,
                sync,
                keep,
            } => {
                w.u64(*job);
                w.u64(*block_id);
                w.u64(*length);
                w.u32(*checksum);
                w.u32(*chunk_size);
                w.bool(*sync);
                encode_piece(keep, w);
            }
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
                group,
                checksum,
                bytes,
            } => {
                w.u128(*alloc_id);
                w.u32(*group);
                w.u32(*checksum);
                w.bytes(bytes);
            }
            Message::Allocation {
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
                group,
                epoch,
                primary,
                members,
            } => {
                w.u64(*partition_id);
                w.name(kind);
                caps.encode(w);
                w.u32(*group);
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
                commit,
                entries,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
                w.u64(*from);
                w.u64(*previous_epoch);
                w.u64(*commit);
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
            Message::Head {
                epoch,
                index,
                root,
                line,
                cut,
            } => {
                w.u64(*epoch);
                w.u64(*index);
                w.option_u128(*root);
                w.u64(*line);
                w.u64(*cut);
            }
            Message::GetEntry {
                partition_id,
                index,
            } => {
                w.u64(*partition_id);
                w.u64(*index);
            }
            Message::GetVersion { partition_id, time } => {
                w.u64(*partition_id);
                w.u64(time.0);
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
                group,
                oldest,
            } => {
                w.u64(*partition_id);
                w.u64(*epoch);
                w.u64(*commit_id);
                w.u64(*base_index);
                w.option_u128(*base_root);
                w.option_u128(*root);
                w.u32(*group);
                w.option_u64(*oldest);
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
                between,
            } => {
                w.u64(*job);
                w.u64(*base_index);
                w.option_u128(*base_root);
                w.u64(*head_index);
                w.option_u128(*head_root);
                w.option_u128(*proposal);
                match between {
                    None => w.u8(0),
                    Some(roots) => {
                        w.u8(1);
                        w.u32(u32::try_from(roots.len()).expect("a frame's worth"));
                        for root in roots {
                            w.option_u128(*root);
                        }
                    }
                }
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
                group: r.u32()?,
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
            NEW_BLOCK => Message::NewBlock {
                block_id: r.u64()?,
                group: r.u32()?,
            },
            OK => Message::Ok,
            WRITE_TO => Message::WriteTo {
                alloc_id: r.u128()?,
                group: r.u32()?,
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
            DROPPED => Message::Dropped { block_id: r.u64()? },
            REWRITE => Message::Rewrite {
                block_id: r.u64()?,
                length: r.u64()?,
                checksum: r.u32()?,
                keep: decode_piece(r)?,
            },
            REWRITE_ENDED => Message::RewriteEnded {
                block_id: r.u64()?,
                length: r.u64()?,
                checksum: r.u32()?,
                end: RewriteEnd::decode(r)?,
            },
            REWRITE_SEALED => Message::RewriteSealed {
                job: r.u64()?,
                block_id: r.u64()?,
                length: r.u64()?,
                checksum: r.u32()?,
                chunk_size: r.u32()?,
                sync: r.bool()?,
                keep: decode_piece(r)?,
            },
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
                group: r.u32()?,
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
                let commit = r.u64()?;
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
                    commit,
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
                line: r.u64()?,
                cut: r.u64()?,
            },
            GET_ENTRY => Message::GetEntry {
                partition_id: r.u64()?,
                index: r.u64()?,
            },
            MOVE_LINE => Message::MoveLine {
                partition_id: r.u64()?,
                epoch: r.u64()?,
                line: r.u64()?,
                cut: r.u64()?,
            },
            LINE_MOVED => Message::LineMoved {
                partition_id: r.u64()?,
                line: r.u64()?,
                cut: r.u64()?,
            },
            RECLAIMED => Message::Reclaimed {
                index: r.u64()?,
                root: r.option_u128()?,
            },
            SNAPSHOTS_TOO_CLOSE => Message::SnapshotsTooClose { least: r.u64()? },
            GET_SNAPSHOTS => Message::GetSnapshots { name: r.name()? },
            SNAPSHOTS_ARE => Message::SnapshotsAre {
                cut: r.u64()?,
                snapshots: KeptSnapshot::decode_all(r)?,
            },
            SET_RETENTION => Message::SetRetention {
                name: read_option_name(r)?,
                retention: Retention::decode(r)?,
                only_check: r.bool()?,
            },
            GET_RETENTION => Message::GetRetention {
                name: read_option_name(r)?,
            },
            RETENTION_IS => Message::RetentionIs {
                retention: Retention::decode(r)?,
            },
            RETENTION_TOO_SHORT => Message::RetentionTooShort { least: r.u64()? },
            MOVE_CUT => Message::MoveCut {
                partition_id: r.u64()?,
                cut: r.u64()?,
                retention: Retention::decode(r)?,
                drop_before: r.u64()?,
                added: KeptSnapshot::decode_all(r)?,
            },
            CUT_TAKEN => Message::CutTaken { taken: r.bool()? },
            LIST_PARTITIONS => Message::ListPartitions { after: r.u64()? },
            PARTITION_LIST => {
                let done = r.bool()?;
                let partitions = (0..r.count(55)?).map(|_| {
                    Ok(ListedPartition {
                        partition_id: r.u64()?,
                        group: r.u32()?,
                        name: r.name()?,
                        retention: Retention::decode(r)?,
                        snapshots: SnapshotSpan::decode(r)?,
                    })
                });
                Message::PartitionList {
                    partitions: partitions.collect::<Result<_, WireError>>()?,
                    done,
                }
            }
            LIST_BLOCKS => Message::ListBlocks {
                group: r.u32()?,
                from: r.u64()?,
            },
            BLOCK_LIST => {
                let line = r.u64()?;
                let done = r.bool()?;
                let blocks = (0..r.count(13)?).map(|_| {
                    Ok(ListedBlock {
                        block_id: r.u64()?,
                        state: BlockState::decode(r)?,
                        servers: r.nodes()?,
                    })
                });
                Message::BlockList {
                    line,
                    blocks: blocks.collect::<Result<_, WireError>>()?,
                    done,
                }
            }
            MEASURE_BLOCK => Message::MeasureBlock { block_id: r.u64()? },
            BLOCK_MEASURED => Message::BlockMeasured {
                block_id: r.u64()?,
                bytes: r.u64()?,
            },
            GET_ENTRIES => Message::GetEntries {
                partition_id: r.u64()?,
                from: r.u64()?,
                most: r.u64()?,
            },
            ENTRIES => {
                let head = r.u64()?;
                let cut = r.u64()?;
                let entries = (0..r.count(ENTRY_LEN)?).map(|_| LogEntry::decode(r));
                Message::Entries {
                    head,
                    cut,
                    entries: entries.collect::<Result<_, WireError>>()?,
                }
            }
            SWEEP => Message::Sweep(Box::new(Sweep::decode(r)?)),
            GET_VERSION => Message::GetVersion {
                partition_id: r.u64()?,
                time: Time(r.u64()?),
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
                group: r.u32()?,
                oldest: r.option_u64()?,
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
                between: match r.u8()? {
                    0 => None,
                    1 => {
                        let n = r.u32()? as usize;
                        // Each root takes at least a byte: a count past what is left
                        // cannot be one.
                        if n > r.remaining() {
                            return Err(WireError::Invalid("more roots than bytes"));
                        }
                        // Grown as it reads: a count is not trusted with an allocation.
                        let mut roots = Vec::with_capacity(n.min(4096));
                        for _ in 0..n {
                            roots.push(r.option_u128()?);
                        }
                        Some(roots)
                    }
                    _ => return Err(WireError::Invalid("an option tag is neither 0 nor 1")),
                },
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
mod tests;
