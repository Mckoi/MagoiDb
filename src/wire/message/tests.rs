//! Tests of the message encoding: every message round trips, and cut, damaged
//! or unknown frames are refused.

use std::time::Duration;

use super::*;
use crate::wire::Snapshots;
use crate::wire::partition::MAX_DETAIL;
use crate::wire::runs::pieces;
use crate::wire::sweep::{
    Checked, GroupSpace, Marked, PartitionRetention, PartitionSpace, Picked, Space,
};
use crate::wire::{
    HEADER_LEN, Keep, MAX_FRAME, NO_GROUP, RetentionChange, decode_frame, encode_frame,
};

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

/// One of each message of the sweeper.
fn every_sweep() -> Vec<Sweep> {
    let group = GroupSpace {
        group: 2,
        line: 3,
        live: 4,
        old: 5,
        unfinished: 6,
        dead: 7,
        given_back: 9,
        looked_at: Some(Time(8)),
        held_by: Some("a partition".to_string()),
        stopped: None,
    };
    let snapshots = SnapshotSpan {
        count: 9,
        oldest: 10,
        since: Time(11),
    };
    let marked = Marked {
        through: 1,
        head: 2,
        version: 3,
        line: 4,
        cut: 5,
        base: 6,
        since: Time(7),
        versions: 8,
        snapshots,
    };
    let picked = Picked {
        cut: 1,
        since: Time(2),
        left: 3,
        gone: 4,
        snapshots,
    };
    let retention = window();
    vec![
        Sweep::Mark {
            partition_id: 1,
            name: "p".to_string(),
        },
        Sweep::Marked(marked),
        Sweep::PickCut {
            partition_id: 1,
            name: "p".to_string(),
            retention,
        },
        Sweep::Picked {
            picked,
            added: two_snapshots(),
            drop_before: 5,
        },
        Sweep::Rebase {
            partition_id: 1,
            name: "p".to_string(),
        },
        Sweep::Rebased {
            marked,
            dropped: Some(5),
        },
        Sweep::TryRetention {
            name: Some("p".to_string()),
            change: RetentionChange {
                versions: Some(Keep::Forever),
                at_least: None,
                snapshots: Some(None),
            },
        },
        Sweep::TryRetention {
            name: None,
            change: RetentionChange {
                versions: None,
                at_least: Some(9),
                snapshots: None,
            },
        },
        Sweep::TryRetention {
            name: None,
            change: RetentionChange {
                snapshots: Some(window().snapshots),
                ..RetentionChange::default()
            },
        },
        Sweep::Retentions(vec![PartitionRetention {
            name: "p".to_string(),
            retention,
            picked,
        }]),
        Sweep::GetUsed {
            partition_id: 1,
            from: u128::MAX - 1,
            to: u128::MAX,
        },
        Sweep::Used {
            used: vec![(1 << 100, 5), (2 << 100, 6)],
            line: 4,
            done: true,
        },
        Sweep::Check { partition_id: 1 },
        Sweep::Restart { group: 3 },
        Sweep::Forget { partition_id: 1 },
        Sweep::Forgotten,
        Sweep::Checked(Checked {
            version: 1,
            missing: Some(7),
            bytes: 9,
        }),
        Sweep::Failed("why".to_string()),
        Sweep::GetSpace { fresh: true },
        Sweep::Space(Space {
            groups: vec![group, GroupSpace::default()],
            partitions: vec![PartitionSpace {
                name: "p".to_string(),
                group: 2,
                head: 5,
                marked: 4,
                live: 3,
                retention,
                kept_from: 6,
                since: Time(7),
                versions: 8,
                snapshots,
            }],
        }),
    ]
}

fn window() -> Retention {
    Retention {
        versions: Keep::For(Duration::from_secs(9)),
        at_least: 4,
        snapshots: Some(Snapshots {
            every: Duration::from_secs(5),
            keep: Keep::Forever,
            at_least: 6,
        }),
    }
}

fn two_snapshots() -> Vec<KeptSnapshot> {
    let one = KeptSnapshot {
        index: 7,
        time: Time(8),
        root: Some(u128::MAX - 1),
    };
    vec![one, KeptSnapshot::default()]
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
            group: NO_GROUP,
        },
        Message::NextBlock {
            full: Some(9),
            failed: Some(u64::MAX),
            group: NO_GROUP,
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
        Message::NewBlock {
            block_id: 12,
            group: NO_GROUP,
        },
        Message::Ok,
        Message::WriteTo {
            alloc_id: u128::MAX - 1,
            checksum: 0x1234_5678,
            bytes: b"some bytes".to_vec(),
            group: NO_GROUP,
        },
        Message::WriteTo {
            alloc_id: 0,
            checksum: 0,
            bytes: Vec::new(),
            group: NO_GROUP,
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
        Message::Dropped { block_id: 21 },
        Message::FetchFailed {
            block_id: 20,
            source: NodeId(3),
            length: 1 << 40,
            checksum: 9,
        },
    ]);
    out.extend(disk_messages());
    out.extend(rewrite_messages());
    out.extend(partition_messages());
    out.extend(
        every_sweep()
            .into_iter()
            .map(|s| Message::Sweep(Box::new(s))),
    );
    out
}

/// One of every message about rewriting a block, with fields that are not all zero.
fn rewrite_messages() -> Vec<Message> {
    let runs: Vec<Run> = (1..=4)
        .map(|n| Run {
            client_id: n,
            first_seq: 7 * n,
            count: n + 1,
        })
        .collect();
    let mut out = Vec::new();
    for keep in pieces(&runs).into_iter().chain(pieces(&[])) {
        out.push(Message::Rewrite {
            block_id: 22,
            length: 1 << 25,
            checksum: 80,
            keep: keep.clone(),
        });
        out.push(Message::RewriteSealed {
            job: 14,
            block_id: 23,
            length: 1 << 24,
            checksum: 81,
            chunk_size: 32 << 10,
            sync: true,
            keep,
        });
    }
    for end in [
        RewriteEnd::Sealed {
            length: 1 << 20,
            checksum: 82,
        },
        RewriteEnd::Freed,
        RewriteEnd::Missing { id: (3 << 32) | 5 },
        RewriteEnd::Refused,
        RewriteEnd::Failed,
    ] {
        out.push(Message::RewriteEnded {
            block_id: 24,
            length: 1 << 25,
            checksum: 83,
            end,
        });
    }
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
        group: 7,
        line: 1 << 40,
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
            time: Time(1 << 41),
            line: 12,
            cut: 3,
        },
        LogEntry {
            index: 8,
            epoch: 3,
            commit_id: 0,
            root: None,
            time: Time((1 << 41) + 1),
            line: 13,
            cut: 4,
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
            group: 1,
        },
        Message::PartitionLocated {
            partition_id: 4,
            kind: "k".to_string(),
            caps: caps(),
            epoch: 10,
            primary: None,
            members: members.clone(),
            group: 1,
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
            commit: 5,
            entries,
        },
        Message::Append {
            partition_id: 5,
            epoch: 3,
            from: 1,
            previous_epoch: 0,
            commit: 0,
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
            line: 0,
            cut: 0,
        },
        Message::Head {
            epoch: 2,
            index: 5,
            root: Some(1),
            line: u64::MAX,
            cut: 3,
        },
        Message::Reclaimed {
            index: 4,
            root: Some(9),
        },
        Message::GetSnapshots {
            name: "p".to_string(),
        },
        Message::SnapshotsAre {
            cut: 4,
            snapshots: two_snapshots(),
        },
        Message::SnapshotsTooClose { least: 5 },
        Message::GetEntry {
            partition_id: 6,
            index: 3,
        },
        Message::GetVersion {
            partition_id: 3,
            time: Time(1 << 42),
        },
        Message::MoveLine {
            partition_id: 3,
            epoch: 2,
            line: 77,
            cut: 8,
        },
        Message::LineMoved {
            partition_id: 3,
            line: 77,
            cut: 8,
        },
        Message::SetRetention {
            name: Some("p".to_string()),
            retention: window(),
            only_check: true,
        },
        Message::SetRetention {
            name: None,
            retention: Retention::default(),
            only_check: false,
        },
        Message::GetRetention { name: None },
        Message::GetRetention {
            name: Some("p".to_string()),
        },
        Message::RetentionIs {
            retention: window(),
        },
        Message::RetentionTooShort { least: 5 },
        Message::MoveCut {
            partition_id: 3,
            cut: 8,
            retention: window(),
            added: two_snapshots(),
            drop_before: 3,
        },
        Message::CutTaken { taken: true },
        Message::ListPartitions { after: 9 },
        Message::PartitionList {
            partitions: vec![ListedPartition {
                partition_id: 10,
                group: 2,
                name: "p".to_string(),
                retention: window(),
                snapshots: SnapshotSpan::of(&two_snapshots()),
            }],
            done: false,
        },
        Message::ListBlocks { group: 2, from: 9 },
        Message::BlockList {
            line: 12,
            blocks: vec![
                ListedBlock {
                    block_id: 9,
                    state: BlockState::Sealed {
                        length: 5,
                        checksum: 6,
                    },
                    servers: vec![NodeId(1), NodeId(u64::MAX)],
                },
                ListedBlock {
                    block_id: 10,
                    state: BlockState::Open,
                    servers: Vec::new(),
                },
            ],
            done: true,
        },
        Message::MeasureBlock { block_id: 9 },
        Message::BlockMeasured {
            block_id: 9,
            bytes: 1 << 40,
        },
        Message::GetEntries {
            partition_id: 3,
            from: 8,
            most: 7,
        },
        Message::Entries {
            head: 9,
            cut: 2,
            entries: vec![LogEntry::default(); 2],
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
            group: 1,
            oldest: None,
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
            between: None,
        },
        Message::Evaluate {
            job: 13,
            base_index: 4,
            base_root: Some(19),
            head_index: 6,
            head_root: Some(20),
            proposal: None,
            between: Some(Vec::new()),
        },
        Message::Evaluate {
            job: 14,
            base_index: 1,
            base_root: None,
            head_index: 9,
            head_root: Some(20),
            proposal: Some(21),
            between: Some(vec![None, Some(3), Some(u128::MAX)]),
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
        CommitRejection::WrongGroup,
        CommitRejection::Expired,
    ];
    for reason in reasons.clone() {
        out.push(Message::CommitRejected {
            reason,
            head_index: 3,
            head_root: Some(4),
        });
    }
    let merged = |root, oldest| Outcome::Merged { root, oldest };
    let outcomes = [Outcome::Accept, merged(Some(5), Some(9)), Outcome::Failed]
        .into_iter()
        .chain([merged(None, None)])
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
        // The partition, the epoch, `from`, the previous epoch and the commit point.
        for v in [1, 2, from, 0, 0] {
            w.u64(v);
        }
        w.u32(1);
        w.u64(entry.index);
        w.u64(entry.epoch);
        w.u64(entry.commit_id);
        w.u8(has_root);
        w.u128(entry.root.unwrap_or(0));
        w.u64(entry.time.0);
        w.u64(entry.line);
        w.u64(entry.cut);
        w.into_bytes()
    };
    let entry = LogEntry {
        index: 4,
        epoch: 1,
        commit_id: 1,
        root: Some(3),
        ..LogEntry::default()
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
    // Every one of the 97 variants appears, some more than once.
    assert_eq!(kinds.len(), 97);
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
        group: NO_GROUP,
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
