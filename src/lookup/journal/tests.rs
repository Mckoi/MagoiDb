//! Tests of the lookup journal: records encoded and replayed in order, a journal cut
//! anywhere or damaged, the sync at open, and reading one without changing it.

use std::time::Duration;

use super::*;
use crate::test_support::TempDir;
use crate::wire::{Keep, NO_GROUP, Time};

fn records() -> Vec<Record> {
    vec![
        Record::ClientIdsReserved { upto: 64 },
        Record::BlockCreated {
            block_id: 1,
            servers: vec![NodeId(1), NodeId(2), NodeId(3)],
            group: NO_GROUP,
            at: Time(0),
        },
        Record::BlockCreated {
            block_id: 2,
            servers: vec![NodeId(2), NodeId(3), NodeId(1)],
            group: NO_GROUP,
            at: Time(0),
        },
        Record::SealStarted { block_id: 1 },
        Record::ClientIdsReserved { upto: 128 },
        Record::Sealed {
            block_id: 1,
            length: 1 << 40,
            checksum: 0xfeed,
        },
        Record::CopyHeld {
            block_id: 1,
            server: NodeId(2),
        },
        Record::CopyLost {
            block_id: 1,
            server: NodeId(3),
        },
        Record::ServerReplaced {
            block_id: 1,
            old: NodeId(3),
            new: NodeId(9),
        },
        Record::PartitionCreated {
            partition_id: 1,
            meta: PartitionMeta {
                name: "users-db".to_string(),
                kind: "records".to_string(),
                caps: crate::wire::TreeCaps {
                    max_leaf_size: 8,
                    max_branch_entries: 4,
                    max_root_entries: 4,
                },
                group: 3,
                line: 9,
            },
            members: vec![NodeId(500), NodeId(501), NodeId(502)],
            retention: Retention {
                versions: Keep::For(Duration::from_secs(90)),
                at_least: 7,
                snapshots: None,
            },
        },
        Record::RetentionSet {
            partition_id: None,
            retention: Retention {
                versions: Keep::For(Duration::ZERO),
                at_least: 0,
                snapshots: None,
            },
        },
        Record::RetentionSet {
            partition_id: Some(1),
            retention: Retention::default(),
        },
        Record::CutMoved {
            partition_id: 1,
            cut: 9,
            added: vec![
                KeptSnapshot::default(),
                KeptSnapshot {
                    index: 5,
                    time: Time(6),
                    root: Some(u128::MAX),
                },
            ],
            drop_before: 3,
        },
        Record::EpochStarted {
            partition_id: 1,
            epoch: 1,
        },
        Record::PrimaryAppointed {
            partition_id: 1,
            epoch: 1,
            primary: NodeId(501),
        },
        Record::BlockServers {
            block_id: 1,
            servers: vec![NodeId(1), NodeId(2), NodeId(3), NodeId(4), NodeId(5)],
        },
        Record::PartitionMembers {
            partition_id: 1,
            members: vec![NodeId(500)],
        },
    ]
}

/// The read-only reading gives the same records as opening, and changes nothing:
/// not even a damaged tail, which it leaves out.
#[test]
fn reading_a_journal_changes_nothing() {
    let dir = TempDir::new("journal_read");
    let path = dir.path().join("journal");
    assert_eq!(read(&path).unwrap(), (Vec::new(), Vec::new()));
    {
        let (mut journal, _) = Journal::open(&path, false).unwrap();
        for record in records() {
            journal.append(&record).unwrap();
        }
    }
    let whole = std::fs::read(&path).unwrap();
    let mut damaged = whole.clone();
    damaged.extend_from_slice(&[7, 0, 0, 0, 1, 2]);
    std::fs::write(&path, &damaged).unwrap();
    let (replayed, bytes) = read(&path).unwrap();
    assert_eq!(replayed, records());
    assert_eq!(bytes, whole);
    assert_eq!(std::fs::read(&path).unwrap(), damaged);
    let framed: Vec<u8> = records().iter().flat_map(framed).collect();
    assert_eq!(framed, whole);
}

/// A journal opened again has synced what was appended before, even if nothing
/// synced it then.
#[test]
fn opening_a_journal_syncs_it() {
    use crate::test_support::synced;
    let dir = TempDir::new("journal_sync_at_open");
    let path = dir.path().join("journal");
    let (mut journal, _) = Journal::open(&path, false).unwrap();
    for record in records() {
        journal.append(&record).unwrap();
    }
    assert!(journal.has_unsynced());
    assert_eq!(synced::get(&path), Some(0));
    let len = journal.lengths.len();
    drop(journal);
    let (journal, _) = Journal::open(&path, false).unwrap();
    assert!(!journal.has_unsynced());
    assert_eq!(synced::get(&path), Some(len));
}

#[test]
fn records_replay_in_order() {
    let dir = TempDir::new("journal_replay");
    let path = dir.path().join("journal");
    {
        let (mut journal, replayed) = Journal::open(&path, false).unwrap();
        assert!(replayed.is_empty());
        for record in records() {
            journal.append(&record).unwrap();
        }
    }
    let (mut journal, replayed) = Journal::open(&path, true).unwrap();
    assert_eq!(replayed, records());
    journal
        .append(&Record::SealStarted { block_id: 2 })
        .unwrap();
    drop(journal);
    let (_, replayed) = Journal::open(&path, false).unwrap();
    assert_eq!(replayed.len(), records().len() + 1);
}

#[test]
fn a_journal_cut_anywhere_replays_its_whole_records() {
    let dir = TempDir::new("journal_cut");
    let path = dir.path().join("journal");
    let mut ends = Vec::new();
    {
        let (mut journal, _) = Journal::open(&path, false).unwrap();
        for record in records() {
            journal.append(&record).unwrap();
            ends.push(journal.lengths.len());
        }
    }
    let whole = std::fs::read(&path).unwrap();
    for cut in 0..=whole.len() {
        std::fs::write(&path, &whole[..cut]).unwrap();
        let whole_records = ends.iter().filter(|&&end| end <= cut as u64).count();
        let (mut journal, replayed) = Journal::open(&path, false).unwrap();
        assert_eq!(replayed, records()[..whole_records], "cut at {cut}");
        // Appending after a cut makes a journal that replays cleanly.
        journal
            .append(&Record::SealStarted { block_id: 9 })
            .unwrap();
        drop(journal);
        let (_, replayed) = Journal::open(&path, false).unwrap();
        assert_eq!(replayed.len(), whole_records + 1, "cut at {cut}");
    }
}

#[test]
fn a_damaged_record_ends_replay() {
    let dir = TempDir::new("journal_damaged");
    let path = dir.path().join("journal");
    {
        let (mut journal, _) = Journal::open(&path, false).unwrap();
        for record in records() {
            journal.append(&record).unwrap();
        }
    }
    let mut bytes = std::fs::read(&path).unwrap();
    // A byte of the second record's payload.
    bytes[13 + 9] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    let (_, replayed) = Journal::open(&path, false).unwrap();
    assert_eq!(replayed, records()[..1]);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 13);
}
