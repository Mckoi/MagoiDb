//! The journal replayed after a restart, and configs refused at startup.

use super::support::{call, client_id, config, next_block, register_servers, service};
use crate::lookup::*;
use crate::test_support::TempDir;

#[test]
fn a_restarted_service_replays_its_journal() {
    let dir = TempDir::new("restart");
    let (servers_of, sealing, last_client) = {
        let mut s = service(dir.path());
        register_servers(&mut s, [1, 2, 3, 4], 0);
        let mut servers_of = BTreeMap::new();
        let mut full = None;
        for _ in 0..5 {
            let (block, servers) = next_block(&mut s, full, None, 0);
            servers_of.insert(block, servers);
            full = Some(block);
        }
        servers_of.extend(
            s.pool(NO_GROUP)
                .iter()
                .map(|&b| (b, s.blocks[&b].servers.clone())),
        );
        let sealing: Vec<u64> = s
            .blocks
            .iter()
            .filter(|(_, b)| b.state == BlockState::Sealing)
            .map(|(&id, _)| id)
            .collect();
        (servers_of, sealing, client_id(&mut s))
    };

    let mut s = service(dir.path());
    assert!(client_id(&mut s) > last_client);
    for (&block, servers) in &servers_of {
        let want_state = if sealing.contains(&block) {
            BlockState::Sealing
        } else {
            BlockState::Open
        };
        assert_eq!(
            call(&mut s, Message::Locate { block_id: block }, 0),
            Some(Message::Located {
                block_id: block,
                servers: servers.clone(),
                state: want_state
            })
        );
    }
    let open: Vec<u64> = servers_of
        .keys()
        .copied()
        .filter(|b| !sealing.contains(b))
        .collect();
    assert_eq!(s.pool(NO_GROUP), open.as_slice());

    // Servers register again before new blocks are placed, and block ids carry on.
    assert_eq!(s.live_servers(Time(0)), vec![]);
    register_servers(&mut s, [1, 2, 3], 0);
    let (block, _) = next_block(&mut s, Some(open[0]), None, 0);
    let newest = *servers_of.keys().max().unwrap();
    assert!(block == open[1] || block == newest + 1);
    assert!(s.pool(NO_GROUP).contains(&(newest + 1)));
}

#[test]
fn bad_configs_are_rejected() {
    for config in [
        LookupConfig {
            replication: 0,
            ..config()
        },
        LookupConfig {
            open_pool_size: 0,
            ..config()
        },
    ] {
        let dir = TempDir::new("bad_lookup");
        let err = LookupService::open(dir.path(), config).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn seal_and_repair_records_replay() {
    let dir = TempDir::new("replay_repair");
    let (replaced, resealed, before) = {
        let mut s = service(dir.path());
        register_servers(&mut s, [1, 2, 3, 4], 0);
        let (replaced, set) = next_block(&mut s, None, None, 0);
        let (resealed, _) = next_block(&mut s, None, None, 0);
        assert_ne!(replaced, resealed);
        let sealed = |block_id| Record::Sealed {
            block_id,
            length: 10,
            checksum: 1,
        };
        for record in [
            Record::SealStarted { block_id: replaced },
            sealed(replaced),
            Record::CopyHeld {
                block_id: replaced,
                server: set[0],
            },
            Record::CopyHeld {
                block_id: replaced,
                server: set[1],
            },
            Record::CopyLost {
                block_id: replaced,
                server: set[1],
            },
            Record::ServerReplaced {
                block_id: replaced,
                old: set[2],
                new: NodeId(4),
            },
            Record::SealStarted { block_id: resealed },
            sealed(resealed),
            Record::CopyHeld {
                block_id: resealed,
                server: NodeId(2),
            },
            // No live server held it: sealed again.
            Record::SealStarted { block_id: resealed },
        ] {
            s.record(record).unwrap();
        }
        let block = &s.blocks[&replaced];
        assert_eq!(block.servers, vec![set[0], set[1], NodeId(4)]);
        assert_eq!(block.holders, BTreeSet::from([set[0], NodeId(4)]));
        assert_eq!(block.previous, None);
        let block = &s.blocks[&resealed];
        assert_eq!(block.state, BlockState::Sealing);
        assert!(block.holders.is_empty());
        // Sealed again, so only a complete list decides, and a late copy of the
        // version sealed before is adopted.
        assert_eq!(block.previous, Some((10, 1)));
        (replaced, resealed, s.blocks.clone())
    };

    let s = service(dir.path());
    assert_eq!(s.blocks, before);
    assert_eq!(s.blocks[&resealed].previous, Some((10, 1)));
    // The member that lost its copy is repaired, and the block sealed again carries
    // on from the freeze.
    assert!(s.needs_repair.contains(&replaced));
    assert!(s.seals.contains_key(&resealed));
    assert!(!s.pool(NO_GROUP).contains(&replaced) && !s.pool(NO_GROUP).contains(&resealed));
}

/// A sync of the journal begun and ended apart, as the runner's sync thread runs it:
/// a record appended meanwhile is not covered by its end. A failed end fails, and
/// every later sync of the journal fails too.
#[test]
fn a_sync_of_the_journal_covers_what_was_appended_before_it_began() {
    use crate::test_support::{failing_syncs, synced};
    let dir = TempDir::new("journal_begin_end");
    let mut s = service(dir.path());
    let path = dir.path().join(JOURNAL_FILE);
    let len = || std::fs::metadata(&path).unwrap().len();
    s.record(Record::ClientIdsReserved { upto: 10 }).unwrap();
    assert!(s.unsynced());
    let noted = len();
    let job = s.begin_sync().unwrap().expect("a sync begins");
    assert!(job.is_empty(), "the journal does not sync in the tests");
    assert!(!s.unsynced());
    s.record(Record::ClientIdsReserved { upto: 20 }).unwrap();
    assert!(s.unsynced());
    s.end_sync(job.run()).unwrap();
    assert_eq!(synced::get(&path), Some(noted));
    assert!(len() > noted);
    s.sync().unwrap();
    assert_eq!(synced::get(&path), Some(len()));
    assert!(s.begin_sync().unwrap().is_none());

    s.record(Record::ClientIdsReserved { upto: 30 }).unwrap();
    let job = s.begin_sync().unwrap().expect("a sync begins");
    failing_syncs::fail(&path);
    assert!(s.end_sync(job.run()).is_err());
    failing_syncs::heal(&path);
    s.record(Record::ClientIdsReserved { upto: 40 }).unwrap();
    assert!(
        s.sync().is_err(),
        "a journal whose sync failed is never trusted"
    );
}

/// The two records only a reshape writes: a block's set and a partition's members,
/// each replaced whole. Holders outside the new set are dropped, and so is a primary
/// outside the new members. The read-only replay agrees with the service's, and
/// leaves the file as it was.
#[test]
fn reshape_records_replay_and_the_read_only_replay_agrees() {
    use crate::wire::{PartitionMeta, TreeCaps};
    let dir = TempDir::new("replay_reshape");
    let block = {
        let mut s = service(dir.path());
        register_servers(&mut s, [1, 2, 3], 0);
        let (block, set) = next_block(&mut s, None, None, 0);
        assert_eq!(set, vec![NodeId(1), NodeId(2), NodeId(3)]);
        let meta = PartitionMeta {
            name: "db".to_string(),
            kind: "named".to_string(),
            caps: TreeCaps::DEFAULT,
            group: 1,
            line: 0,
        };
        for record in [
            Record::SealStarted { block_id: block },
            Record::Sealed {
                block_id: block,
                length: 10,
                checksum: 1,
            },
            Record::CopyHeld {
                block_id: block,
                server: NodeId(1),
            },
            Record::CopyHeld {
                block_id: block,
                server: NodeId(3),
            },
            Record::PartitionCreated {
                partition_id: 1,
                meta,
                members: vec![NodeId(500), NodeId(501), NodeId(502)],
                retention: crate::wire::Retention::default(),
            },
            Record::EpochStarted {
                partition_id: 1,
                epoch: 4,
            },
            Record::PrimaryAppointed {
                partition_id: 1,
                epoch: 4,
                primary: NodeId(502),
            },
            Record::BlockServers {
                block_id: block,
                servers: vec![NodeId(1), NodeId(2)],
            },
            Record::PartitionMembers {
                partition_id: 1,
                members: vec![NodeId(500), NodeId(501)],
            },
        ] {
            s.record(record).unwrap();
        }
        block
    };
    let check = |s: &LookupService| {
        let blocks = s.block_summaries();
        let b = blocks.iter().find(|b| b.block_id == block).unwrap();
        assert_eq!(b.servers, vec![NodeId(1), NodeId(2)]);
        assert_eq!(b.holders, vec![NodeId(1)]);
        assert_eq!(
            b.state,
            BlockState::Sealed {
                length: 10,
                checksum: 1
            }
        );
        let partitions = s.partition_summaries();
        assert_eq!(partitions.len(), 1);
        assert_eq!(partitions[0].members, vec![NodeId(500), NodeId(501)]);
        assert_eq!(partitions[0].epoch, 4);
        assert_eq!(partitions[0].primary, None);
    };
    let path = dir.path().join(JOURNAL_FILE);
    let before = std::fs::read(&path).unwrap();
    let read_only = LookupService::read_only(dir.path()).unwrap();
    check(&read_only);
    let s = service(dir.path());
    check(&s);
    assert_eq!(s.block_summaries(), read_only.block_summaries());
    assert_eq!(s.partition_summaries(), read_only.partition_summaries());
    drop(s);
    // A damaged tail is left out of the read-only replay, and left in the file.
    let mut damaged = before.clone();
    damaged.extend_from_slice(&[9, 0, 0, 0, 1, 2, 3]);
    std::fs::write(&path, &damaged).unwrap();
    let read_only = LookupService::read_only(dir.path()).unwrap();
    check(&read_only);
    drop(read_only);
    assert_eq!(std::fs::read(&path).unwrap(), damaged);
}

/// The journal's name is made durable at every open, whether this one created it or
/// one that died before its sync did, and a journal whose name cannot be is not opened.
#[test]
fn the_journals_name_is_durable_once_it_opens() {
    use crate::test_support::names::pending;
    use crate::test_support::{failing_syncs, sim_lookup_config};
    let base = TempDir::new("journal_name");
    let dir = base.path().join("lookup");
    drop(service(&dir));
    assert!(pending(&dir).is_empty());
    // The directory's own name is left to whoever made the system.
    assert_eq!(pending(base.path()), vec![dir.clone()]);

    crate::service::names::created(&dir.join(JOURNAL_FILE));
    drop(service(&dir));
    assert!(pending(&dir).is_empty());

    failing_syncs::fail(&dir);
    assert!(LookupService::open(&dir, sim_lookup_config()).is_err());
    failing_syncs::heal(&dir);
    drop(service(&dir));
}
