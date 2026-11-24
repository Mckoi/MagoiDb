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
        servers_of.extend(s.pool().iter().map(|&b| (b, s.blocks[&b].servers.clone())));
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
    assert_eq!(s.pool(), open.as_slice());

    // Servers register again before new blocks are placed, and block ids carry on.
    assert_eq!(s.live_servers(Time(0)), vec![]);
    register_servers(&mut s, [1, 2, 3], 0);
    let (block, _) = next_block(&mut s, Some(open[0]), None, 0);
    let newest = *servers_of.keys().max().unwrap();
    assert!(block == open[1] || block == newest + 1);
    assert!(s.pool().contains(&(newest + 1)));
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
    assert!(!s.pool().contains(&replaced) && !s.pool().contains(&resealed));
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
