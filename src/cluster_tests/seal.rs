//! The seal protocol: with every server, with servers down, late or returning, with
//! the lookup service restarting, in many pieces, and builders that stop or give up.

use std::collections::BTreeSet;
use std::time::Duration;

use super::support::{
    Written, assert_everywhere, cluster, cluster_aging, open_file_exists, orphan, sealed_file,
    tell, wait_until_sealed, write_some,
};
use crate::block_store::{BlockKey, BlockStore, ClientConfig};
use crate::test_support::{block_of, locate, read_from, sim_client_config, tiny_server_config};
use crate::transport::sim::SimEndpoint;
use crate::wire::{AllocId, BlockState, Message, NodeId, RejectReason};

#[test]
fn a_seal_with_every_server_present() {
    let mut c = cluster("seal_all_present");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 80, 60, 1);
    let mut blocks: Vec<u64> = written.iter().map(|(k, _)| block_of(*k)).collect();
    blocks.dedup();
    assert!(blocks.len() >= 3, "{blocks:?}");
    // Every block but the last was reported full.
    for &block in &blocks[..blocks.len() - 1] {
        let file = wait_until_sealed(&c, &probe, block);
        assert!(file.len() > 100);
    }
    assert_eq!(locate(&probe, *blocks.last().unwrap()).1, BlockState::Open);
    assert_everywhere(&probe, &written);

    let fresh = c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    });
    for (key, bytes) in &written {
        assert_eq!(fresh.read(*key).as_ref(), Ok(bytes));
    }
}

#[test]
fn a_block_open_too_long_is_sealed() {
    let mut c = cluster_aging("seal_by_age", tiny_server_config());
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 3, 30, 2);
    let block = block_of(written[0].0);
    assert_eq!(locate(&probe, block).1, BlockState::Open);
    c.network.run_for(Duration::from_secs(2));
    wait_until_sealed(&c, &probe, block);
    assert_everywhere(&probe, &written);

    // The client's next write finds the block frozen and moves on.
    let key = store.write(b"later").unwrap();
    assert_ne!(block_of(key), block);
    assert_eq!(store.read(key).unwrap(), b"later");
}

#[test]
fn a_server_down_during_the_freeze_gets_the_copy_when_it_returns() {
    let mut c = cluster_aging("seal_server_down", tiny_server_config());
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 5, 30, 3);
    let block = block_of(written[0].0);

    c.stop_server(2);
    // The block ages, and the server is lost: either starts the seal, which decides
    // without the stopped server once the seal timeout passes.
    c.network.run_for(Duration::from_secs(5));
    let (_, state) = locate(&probe, block);
    assert!(matches!(state, BlockState::Sealed { .. }), "{state:?}");
    let file = sealed_file(&c, 0, block).unwrap();
    assert_eq!(sealed_file(&c, 1, block), Some(file.clone()));
    assert_eq!(sealed_file(&c, 2, block), None);
    assert!(open_file_exists(&c, 2, block));

    c.start_server(2);
    assert_eq!(wait_until_sealed(&c, &probe, block), file);
    assert_everywhere(&probe, &written);
}

#[test]
fn a_server_that_lost_an_acknowledged_allocation() {
    let mut c = cluster("seal_lost_allocation");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 5, 30, 4);
    let block = block_of(written[0].0);
    let (last, last_bytes) = written.last().unwrap().clone();

    // Server 0 comes back without its last entry, as after a crash with unsynced
    // writes.
    c.stop_server(0);
    let path = c.server_dir(0).join(format!("{block:016x}.open"));
    let len = std::fs::metadata(&path).unwrap().len();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(len - 16 - last_bytes.len() as u64).unwrap();
    drop(file);
    c.start_server(0);
    assert_eq!(read_from(&probe, c.servers[0], last), None);

    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    wait_until_sealed(&c, &probe, block);
    // The union kept it, so the sealed block restores it on server 0.
    assert_eq!(read_from(&probe, c.servers[0], last), Some(last_bytes));
    assert_everywhere(&probe, &written);
}

#[test]
fn a_write_in_flight_during_the_freeze() {
    let mut c = cluster("seal_in_flight");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 3, 30, 5);
    let block = block_of(written[0].0);

    // An allocation reaches server 0 before the freeze...
    let id = AllocId {
        block_id: block,
        client_id: 9999,
        seq: 0,
    };
    assert!(matches!(
        orphan(&probe, c.servers[0], id, b"in flight"),
        Message::Written { .. }
    ));
    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    c.network.run_for(Duration::from_millis(20));
    // ...and the other servers after it, which refuse it. No client got an id.
    for &server in &c.servers[1..] {
        assert_eq!(
            orphan(&probe, server, id, b"in flight"),
            Message::Rejected {
                reason: RejectReason::NotOpen
            }
        );
    }
    wait_until_sealed(&c, &probe, block);
    // The union keeps it as an orphan, on every server.
    let key = BlockKey::from_u128(id.as_u128());
    for &server in &c.servers {
        assert_eq!(read_from(&probe, server, key), Some(b"in flight".to_vec()));
    }
    assert_everywhere(&probe, &written);
}

#[test]
fn the_lookup_service_restarting_during_a_seal() {
    // The seal request reaches the lookup service after 1 ms. The delays stop it at
    // each step of the seal, which the sealed files on the servers show: none while it
    // freezes or builds (2 and 3 ms), one while the file is copied (4 to 9 ms), and all
    // three once it is copied, perhaps before the lookup service hears of it.
    let mut sealed_at_stop = BTreeSet::new();
    for (n, delay) in [2u64, 3, 4, 5, 6, 8, 9, 10, 12, 50].into_iter().enumerate() {
        let mut c = cluster(&format!("seal_lookup_restart_{n}"));
        let mut store = c.client(sim_client_config());
        let probe = c.endpoint();
        let written = write_some(&mut store, 6, 40, 6 + n as u64);
        let block = block_of(written[0].0);
        tell(
            &probe,
            NodeId::LOOKUP,
            Message::RequestSeal { block_id: block },
        );
        c.network.run_for(Duration::from_millis(delay));
        c.stop_lookup();
        let sealed = (0..3)
            .filter(|&i| sealed_file(&c, i, block).is_some())
            .count();
        eprintln!("stopped after {delay} ms: {sealed} sealed files");
        sealed_at_stop.insert(sealed);
        c.network.run_for(Duration::from_millis(300));
        c.start_lookup();
        wait_until_sealed(&c, &probe, block);
        assert_everywhere(&probe, &written);
    }
    assert_eq!(sealed_at_stop, BTreeSet::from([0, 1, 3]));
}

#[test]
fn the_builder_stopping_part_way() {
    let mut c = cluster("seal_builder_stops");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 4, 30, 7);
    let block = block_of(written[0].0);
    let (s0, s1) = (c.servers[0], c.servers[1]);

    // Server 0 holds the most, so it builds. It lacks one allocation that only
    // server 1 holds, and server 1's answers to it are slow.
    for seq in 0..3 {
        let id = AllocId {
            block_id: block,
            client_id: 9999,
            seq,
        };
        orphan(&probe, s0, id, b"only on 0");
    }
    let only_on_1 = AllocId {
        block_id: block,
        client_id: 9998,
        seq: 0,
    };
    orphan(&probe, s1, only_on_1, b"only on 1");
    c.network.set_link_delay(s1, s0, Duration::from_secs(10));

    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    c.network.run_for(Duration::from_millis(30));
    assert_eq!(locate(&probe, block).1, BlockState::Sealing);
    c.stop_server(0);

    // The seal times out on the builder and starts again without it.
    c.network.run_for(Duration::from_secs(6));
    let (_, state) = locate(&probe, block);
    assert!(matches!(state, BlockState::Sealed { .. }), "{state:?}");
    assert_eq!(sealed_file(&c, 0, block), None);
    let key = BlockKey::from_u128(only_on_1.as_u128());
    assert_eq!(read_from(&probe, s1, key), Some(b"only on 1".to_vec()));
    // Server 0's orphans did not make it into the sealed block.
    let gone = BlockKey::from_u128(
        AllocId {
            block_id: block,
            client_id: 9999,
            seq: 0,
        }
        .as_u128(),
    );
    assert_eq!(read_from(&probe, s1, gone), None);

    c.network.set_link_delay(s1, s0, Duration::ZERO);
    c.start_server(0);
    wait_until_sealed(&c, &probe, block);
    assert_everywhere(&probe, &written);
}

#[test]
fn a_server_returning_while_its_block_is_freezing_joins_the_union() {
    let mut c = cluster("repair_rejoin_freeze");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 4, 30, 11);
    let block = block_of(written[0].0);
    let id = AllocId {
        block_id: block,
        client_id: 9999,
        seq: 0,
    };
    orphan(&probe, c.servers[2], id, b"only on 2");

    c.stop_server(2);
    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    c.network.run_for(Duration::from_millis(500));
    assert_eq!(locate(&probe, block).1, BlockState::Sealing);
    c.start_server(2);
    wait_until_sealed(&c, &probe, block);
    let key = BlockKey::from_u128(id.as_u128());
    assert_eq!(
        read_from(&probe, c.servers[0], key),
        Some(b"only on 2".to_vec())
    );
}

/// Plants orphans with gaps between their seqs, so that each is a run of its own.
fn plant_gapped(
    probe: &SimEndpoint,
    server: NodeId,
    block: u64,
    client_id: u32,
    n: u32,
) -> Written {
    (0..n)
        .map(|i| {
            let id = AllocId {
                block_id: block,
                client_id,
                seq: 2 * i,
            };
            let bytes = vec![client_id as u8 ^ i as u8; 40];
            assert!(matches!(
                orphan(probe, server, id, &bytes),
                Message::Written { .. }
            ));
            (BlockKey::from_u128(id.as_u128()), bytes)
        })
        .collect()
}

/// A seal whose lists, contents, fetches and copies all take many pieces: the union
/// has dozens of runs, and the builder lacks more allocations than one request asks
/// for and more bytes than one answer holds.
#[test]
fn a_seal_in_many_pieces() {
    let mut c = cluster("seal_many_pieces");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let mut written = write_some(&mut store, 4, 30, 12);
    let block = block_of(written[0].0);
    let (s0, s1) = (c.servers[0], c.servers[1]);
    // Server 0 holds the most, so it builds, and lacks what only server 1 holds.
    written.extend(plant_gapped(&probe, s0, block, 9001, 6));
    written.extend(plant_gapped(&probe, s0, block, 9002, 6));
    let on_1 = plant_gapped(&probe, s1, block, 9003, 7);

    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    let file = wait_until_sealed(&c, &probe, block);
    // The file is copied in several pieces.
    assert!(file.len() > 3 * 200, "{} bytes", file.len());
    written.extend(on_1);
    for (key, bytes) in &written {
        for &server in &c.servers {
            assert_eq!(
                read_from(&probe, server, *key).as_ref(),
                Some(bytes),
                "{key}"
            );
        }
    }
}

/// A builder that cannot get an allocation from any source gives up, and the seal
/// starts again with another builder.
#[test]
fn a_builder_that_gives_up() {
    let mut c = cluster("seal_builder_gives_up");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 4, 30, 13);
    let block = block_of(written[0].0);
    let (s0, s1) = (c.servers[0], c.servers[1]);
    let on_0 = plant_gapped(&probe, s0, block, 9001, 3);
    let on_1 = plant_gapped(&probe, s1, block, 9003, 1);
    // Server 1's answers to server 0 never arrive in time, so the builder tries
    // server 1, then server 2, which lacks the allocation, and gives up.
    c.network.set_link_delay(s1, s0, Duration::from_secs(60));

    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    c.network.run_for(Duration::from_secs(2));
    let (_, state) = locate(&probe, block);
    assert!(matches!(state, BlockState::Sealed { .. }), "{state:?}");
    // Server 1 built it, with server 0's allocations fetched over the fast link.
    assert!(sealed_file(&c, 1, block).is_some());
    c.network.set_link_delay(s1, s0, Duration::ZERO);
    wait_until_sealed(&c, &probe, block);
    for (key, bytes) in written.iter().chain(&on_0).chain(&on_1) {
        for &server in &c.servers {
            assert_eq!(
                read_from(&probe, server, *key).as_ref(),
                Some(bytes),
                "{key}"
            );
        }
    }
}
