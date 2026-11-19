//! End-to-end tests of the block services on a simulated network: the seal protocol,
//! driven message by message where it matters, and the neighbour count.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::block_server::BlockServerConfig;
use crate::block_store::{BlockKey, BlockStore, BlockStoreError, ClientConfig, ClusterBlockStore};
use crate::btree::{BTree, BTreeConfig, RecordKey};
use crate::test_support::{
    Rng, SimCluster, ask, block_of, chunk_from, locate, read_from, sim_client_config,
    sim_lookup_config, tiny_server_config,
};
use crate::transport::Endpoint;
use crate::transport::sim::{SimConfig, SimEndpoint};
use crate::wire::{
    AllocId, BlockState, Message, NodeId, RejectReason, allocation_checksum, crc32c, encode_frame,
};

fn cluster_with(name: &str, server: BlockServerConfig) -> SimCluster {
    SimCluster::new(name, SimConfig::default(), 3, server, sim_lookup_config())
}

fn cluster(name: &str) -> SimCluster {
    cluster_with(name, tiny_server_config())
}

/// Blocks that age quickly, so that seals start on their own.
fn aging() -> BlockServerConfig {
    BlockServerConfig {
        max_open_age: Duration::from_secs(1),
        ..tiny_server_config()
    }
}

type Written = Vec<(BlockKey, Vec<u8>)>;

fn write_some(store: &mut impl BlockStore, n: usize, most: u64, seed: u64) -> Written {
    let mut rng = Rng::new(seed);
    (0..n)
        .map(|_| {
            let bytes = rng.bytes_upto(most);
            (store.write(&bytes).unwrap(), bytes)
        })
        .collect()
}

/// A server's sealed file for `block`, if it has one.
fn sealed_file(c: &SimCluster, server: usize, block: u64) -> Option<Vec<u8>> {
    std::fs::read(c.server_dir(server).join(format!("{block:016x}.sealed"))).ok()
}

fn open_file_exists(c: &SimCluster, server: usize, block: u64) -> bool {
    c.server_dir(server)
        .join(format!("{block:016x}.open"))
        .exists()
}

fn index_of(c: &SimCluster, node: NodeId) -> usize {
    c.servers.iter().position(|&s| s == node).unwrap()
}

/// Runs the network until the lookup service has sealed `block` and every server in
/// its set holds the sealed file, byte for byte the same. Returns that file.
fn wait_until_sealed(c: &SimCluster, probe: &SimEndpoint, block: u64) -> Vec<u8> {
    for _ in 0..100 {
        let (servers, state) = locate(probe, block);
        if let BlockState::Sealed { length, checksum } = state {
            let files: Vec<Option<Vec<u8>>> = servers
                .iter()
                .map(|&s| sealed_file(c, index_of(c, s), block))
                .collect();
            if files.iter().all(|f| f.is_some()) {
                let file = files[0].clone().unwrap();
                assert_eq!(file.len() as u64, length);
                assert_eq!(crc32c(&file[..file.len() - 8]), checksum);
                for other in &files {
                    assert_eq!(other.as_ref(), Some(&file), "copies differ");
                }
                for &s in &servers {
                    assert!(!open_file_exists(c, index_of(c, s), block));
                }
                return file;
            }
        }
        c.network.run_for(Duration::from_millis(100));
    }
    panic!("block {block} was never sealed everywhere");
}

/// Checks that every allocation reads back from every server in its block's set.
fn assert_everywhere(probe: &SimEndpoint, written: &Written) {
    for (key, bytes) in written {
        let (servers, state) = locate(probe, block_of(*key));
        for server in servers {
            assert_eq!(
                read_from(probe, server, *key).as_ref(),
                Some(bytes),
                "{key} on {server}"
            );
            if let BlockState::Sealed { .. } = state {
                let local = AllocId::from_u128(key.as_u128()).local();
                let chunk = chunk_from(probe, server, *key).unwrap();
                assert!(chunk.contains(&(local, bytes.clone())));
            }
        }
    }
}

/// Sends a message that needs no reply.
fn tell(probe: &SimEndpoint, to: NodeId, message: Message) {
    probe.send(to, encode_frame(1 << 41, probe.id(), &message));
}

/// Writes an orphan: an allocation sent to one server only.
fn orphan(probe: &SimEndpoint, server: NodeId, id: AllocId, bytes: &[u8]) -> Message {
    let message = Message::WriteTo {
        alloc_id: id.as_u128(),
        checksum: allocation_checksum(id, bytes),
        bytes: bytes.to_vec(),
    };
    ask(probe, server, message)
}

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
    let mut c = cluster_with("seal_by_age", aging());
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
    let mut c = cluster_with("seal_server_down", aging());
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
fn neighbours_come_with_chunk_replies() {
    let server = BlockServerConfig {
        soft_limit: 4096,
        hard_limit: 6144,
        max_allocation: 1024,
        chunk_size: 512,
        max_open_age: Duration::from_secs(1),
        ..tiny_server_config()
    };
    let mut c = cluster_with("neighbours", server);
    let probe = c.endpoint();
    let config = BTreeConfig::new(64, 8);
    let mut rng = Rng::new(8);
    let records: BTreeMap<u128, Vec<u8>> = (0..12)
        .map(|key| {
            let n = 1 + rng.below(1500) as usize;
            (key, rng.bytes(n))
        })
        .collect();
    let mut tree = BTree::with_config(c.client(sim_client_config()), config.clone()).unwrap();
    for (key, bytes) in &records {
        tree.write(RecordKey::from_u128(*key), 0, bytes).unwrap();
    }
    tree.flush().unwrap();
    let root = tree.root();
    let blocks: BTreeSet<u64> = BTreeSet::from([block_of(root.unwrap())]);
    drop(tree);

    // The root's block ages and is sealed.
    c.network.run_for(Duration::from_secs(4));
    for &block in &blocks {
        wait_until_sealed(&c, &probe, block);
    }

    let walk = |store: ClusterBlockStore<SimEndpoint>| {
        let tree = BTree::open(store, root, config.clone()).unwrap();
        tree.verify().unwrap();
        for (key, bytes) in &records {
            let key = RecordKey::from_u128(*key);
            assert_eq!(tree.read(key, 0, bytes.len() as u64).unwrap(), *bytes);
        }
        tree
    };
    let with = walk(c.client(sim_client_config()));
    let without = walk(c.client(ClientConfig {
        neighbours: false,
        ..sim_client_config()
    }));
    let (a, b) = (with.store().stats(), without.store().stats());
    assert!(a.neighbours_received > 0, "{a:?}");
    assert!(a.neighbours_used > 0, "{a:?}");
    assert_eq!(b.neighbours_received, 0);
    assert!(a.cache_misses < b.cache_misses, "{a:?} {b:?}");
    eprintln!(
        "neighbours: {} received, {} used ({:.0}%); reads from servers: {} with, {} without",
        a.neighbours_received,
        a.neighbours_used,
        100.0 * a.neighbours_used as f64 / a.neighbours_received as f64,
        a.cache_misses,
        b.cache_misses,
    );
}

#[test]
fn a_lost_server_is_replaced_in_a_sealed_block() {
    let mut c = SimCluster::new(
        "repair_replace",
        SimConfig::default(),
        4,
        tiny_server_config(),
        sim_lookup_config(),
    );
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 5, 30, 9);
    let block = block_of(written[0].0);
    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    let file = wait_until_sealed(&c, &probe, block);
    let (set, _) = locate(&probe, block);
    let outside = *c.servers.iter().find(|s| !set.contains(s)).unwrap();
    let lost = set[1];

    c.stop_server(index_of(&c, lost));
    c.network.run_for(Duration::from_secs(3));
    let (new_set, _) = locate(&probe, block);
    assert!(!new_set.contains(&lost), "{new_set:?}");
    assert!(new_set.contains(&outside), "{new_set:?}");
    assert_eq!(wait_until_sealed(&c, &probe, block), file);
    assert_everywhere(&probe, &written);

    // When the lost server comes back, it is told to drop the block.
    c.start_server(index_of(&c, lost));
    c.network.run_for(Duration::from_secs(1));
    assert_eq!(sealed_file(&c, index_of(&c, lost), block), None);
    assert!(!open_file_exists(&c, index_of(&c, lost), block));
    assert_eq!(locate(&probe, block).0, new_set);
}

#[test]
fn a_returning_server_with_another_sealed_version_fetches_the_journaled_one() {
    let mut c = cluster("repair_other_version");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 5, 30, 10);
    let block = block_of(written[0].0);
    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    let file = wait_until_sealed(&c, &probe, block);

    // Server 2 comes back with a different, valid sealed file: an extra orphan.
    c.stop_server(2);
    let mut allocations: Vec<(u64, Vec<u8>)> = written
        .iter()
        .map(|(k, b)| (AllocId::from_u128(k.as_u128()).local(), b.clone()))
        .collect();
    allocations.push((u64::MAX, b"orphan".to_vec()));
    allocations.sort();
    let path = c.server_dir(2).join(format!("{block:016x}.sealed"));
    crate::block_server::write_sealed_file(&path, block, &allocations, 128);
    assert_ne!(sealed_file(&c, 2, block).unwrap(), file);
    c.start_server(2);

    c.network.run_for(Duration::from_secs(1));
    assert_eq!(wait_until_sealed(&c, &probe, block), file);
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

/// The odds, after each delivery or tick, that the model tests crash the service.
pub(crate) const CRASH_ONE_IN: u64 = 4000;

/// The model test of the block services: rounds of writes and reads on a network that
/// drops, delays, duplicates and reorders frames, while servers stop and restart, up
/// to two of the four at a time, and the lookup service restarts part way through the
/// seals and repairs a round sets off. Every service also crashes now and then, losing
/// the unsynced tails of its files or keeping them, and starts again at once.
/// After every round, each key a write returned reads back the same bytes from every
/// running server in its block's set, whether the block is open, being sealed or
/// sealed.
#[test]
fn the_model_with_faults() {
    let mut rounds_with_two_down = 0;
    for seed in 0..8u64 {
        let server = BlockServerConfig {
            max_open_age: Duration::from_millis(1500),
            ..tiny_server_config()
        };
        let mut c = SimCluster::new(
            &format!("model_faults_{seed}"),
            SimConfig::crashing(seed, CRASH_ONE_IN),
            4,
            server,
            sim_lookup_config(),
        );
        let mut store = c.client(ClientConfig {
            cache_budget: 0,
            ..sim_client_config()
        });
        let probe = c.endpoint();
        let mut rng = Rng::new(seed ^ 0xfa);
        let mut model: BTreeMap<u128, Vec<u8>> = BTreeMap::new();
        let mut down: Vec<usize> = Vec::new();
        let mut failed_writes = 0;
        let mut stops = 0;
        let mut lookup_restarts = 0;

        for round in 0..20 {
            let context = format!("seed {seed} round {round}");
            if down.len() < 2 && rng.one_in(3) {
                let up: Vec<usize> = (0..4).filter(|i| !down.contains(i)).collect();
                let i = up[rng.below(up.len() as u64) as usize];
                c.stop_server(i);
                down.push(i);
                stops += 1;
            } else if !down.is_empty() && rng.one_in(2) {
                let i = down.remove(rng.below(down.len() as u64) as usize);
                c.start_server(i);
            }
            if down.len() == 2 {
                rounds_with_two_down += 1;
            }
            for _ in 0..6 {
                let bytes = rng.bytes_upto(80);
                match store.write(&bytes) {
                    Ok(key) => {
                        assert!(model.insert(key.as_u128(), bytes).is_none(), "{context}");
                    }
                    // Allowed while a server is down and not yet seen as lost.
                    Err(BlockStoreError::Unavailable) => failed_writes += 1,
                    Err(err) => panic!("write: {err}: {context}"),
                }
            }
            for _ in 0..6 {
                if model.is_empty() {
                    break;
                }
                let n = rng.below(model.len() as u64) as usize;
                let (&key, bytes) = model.iter().nth(n).unwrap();
                let got = store.read(BlockKey::from_u128(key));
                assert_eq!(got.as_ref(), Ok(bytes), "read {key:x}: {context}");
            }
            // The rest of the round, with the lookup service perhaps restarting in
            // the middle of seals and repairs.
            let rest = rng.below(2500);
            if rng.one_in(4) {
                let at = rng.below(rest + 1);
                c.network.run_for(Duration::from_millis(at));
                c.stop_lookup();
                c.network.run_for(Duration::from_millis(rng.below(300)));
                c.start_lookup();
                c.network.run_for(Duration::from_millis(rest - at));
                lookup_restarts += 1;
            } else {
                c.network.run_for(Duration::from_millis(rest));
            }
            check_everywhere(&c, &probe, &model, &down, &context);
        }

        // With every server back, every block ends sealed on every server in its set.
        for i in down.drain(..) {
            c.start_server(i);
        }
        c.network.run_for(Duration::from_secs(5));
        let blocks: BTreeSet<u64> = model
            .keys()
            .map(|&k| block_of(BlockKey::from_u128(k)))
            .collect();
        for &block in &blocks {
            wait_until_sealed(&c, &probe, block);
        }
        check_everywhere(&c, &probe, &model, &[], &format!("seed {seed} end"));
        assert!(model.len() > 50, "seed {seed}: only {} writes", model.len());
        assert!(stops > 0, "seed {seed}: no server stopped");
        eprintln!(
            "seed {seed}: {stops} stops, {lookup_restarts} lookup restarts, {} writes kept, {failed_writes} failed, {} blocks, {:?}",
            model.len(),
            blocks.len(),
            c.network.stats()
        );
    }
    assert!(rounds_with_two_down > 0);
    eprintln!("{rounds_with_two_down} rounds with two servers down");
}

/// A recorded run, which must go exactly as it did, frame for frame. Recorded first
/// before the simulator could host threads, and again once, in step 3 of the service
/// throughput plan, when seal work moved to a disk worker on a hosted thread, builds
/// spread over the servers and sealed files gained version 2.
#[test]
fn a_cluster_run_matches_the_recorded_baseline() {
    // Sealed blocks read on the servers' threads, as when the baseline was recorded:
    // read workers add frames of their own.
    let config = BlockServerConfig {
        read_workers: 0,
        ..aging()
    };
    let mut c = SimCluster::new(
        "baseline",
        SimConfig::faulty(5),
        4,
        config,
        sim_lookup_config(),
    );
    let mut store = c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    });
    let written = write_some(&mut store, 40, 80, 5);
    for (key, bytes) in &written {
        assert_eq!(store.read(*key).as_ref(), Ok(bytes));
    }
    c.stop_server(1);
    c.network.run_for(Duration::from_secs(3));
    for (key, bytes) in &written {
        assert_eq!(store.read(*key).as_ref(), Ok(bytes));
    }
    let s = c.network.stats();
    assert_eq!(
        (
            c.network.now().0,
            s.sent,
            s.dropped,
            s.duplicated,
            s.delivered
        ),
        (5854, 902, 23, 27, 859)
    );
}

/// Every key reads back from every running server in its block's current set.
fn check_everywhere(
    c: &SimCluster,
    probe: &SimEndpoint,
    model: &BTreeMap<u128, Vec<u8>>,
    down: &[usize],
    context: &str,
) {
    let down: Vec<NodeId> = down.iter().map(|&i| c.servers[i]).collect();
    let mut sets = BTreeMap::new();
    for (&key, bytes) in model {
        let key = BlockKey::from_u128(key);
        let block = block_of(key);
        let set = sets
            .entry(block)
            .or_insert_with(|| locate(probe, block).0)
            .clone();
        for server in set {
            if down.contains(&server) {
                continue;
            }
            assert_eq!(
                read_from(probe, server, key).as_ref(),
                Some(bytes),
                "{key} on {server}: {context}"
            );
        }
    }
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

/// Flips the first byte of `bytes` where they lie in a server's open file.
fn damage_in_open_file(c: &SimCluster, server: NodeId, block: u64, bytes: &[u8]) {
    use std::io::{Seek, SeekFrom, Write};
    let path = c
        .server_dir(index_of(c, server))
        .join(format!("{block:016x}.open"));
    let file_bytes = std::fs::read(&path).unwrap();
    let at = file_bytes
        .windows(bytes.len())
        .position(|w| w == bytes)
        .expect("the bytes are in the file");
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(at as u64)).unwrap();
    file.write_all(&[file_bytes[at] ^ 0xff]).unwrap();
}

/// The builder's own copies are checked as it builds: a damaged acknowledged
/// allocation is fetched again from another server, and a damaged orphan with no
/// other copy is left out, so that the seal still finishes.
#[test]
fn damage_on_the_builder_never_reaches_the_sealed_file() {
    let mut c = cluster("seal_damage_on_builder");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 5, 30, 22);
    let block = block_of(written[0].0);
    let (set, _) = locate(&probe, block);
    let builder = set[0];
    // Orphans make it the builder.
    let orphans: Vec<(BlockKey, Vec<u8>)> = (0..3)
        .map(|seq| {
            let id = AllocId {
                block_id: block,
                client_id: 9999,
                seq,
            };
            let bytes = format!("only on the builder {seq}").into_bytes();
            orphan(&probe, builder, id, &bytes);
            (BlockKey::from_u128(id.as_u128()), bytes)
        })
        .collect();
    let (_, damaged) = written
        .iter()
        .find(|(_, b)| b.len() >= 8)
        .expect("a long allocation");
    damage_in_open_file(&c, builder, block, damaged);
    damage_in_open_file(&c, builder, block, &orphans[0].1);

    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    wait_until_sealed(&c, &probe, block);
    assert_everywhere(&probe, &written);
    for &server in &set {
        assert_eq!(read_from(&probe, server, orphans[0].0), None);
        for (key, bytes) in &orphans[1..] {
            assert_eq!(read_from(&probe, server, *key).as_ref(), Some(bytes));
        }
    }
}

/// The only holder of a sealed file is lost before anyone copies it: it stays down,
/// or comes back without the file. The others still have their frozen open files,
/// and the block is sealed again from them.
#[test]
fn a_block_whose_only_holder_is_lost_is_sealed_again() {
    for comes_back in [false, true] {
        let mut c = SimCluster::new(
            &format!("reseal_{comes_back}"),
            SimConfig::default(),
            4,
            tiny_server_config(),
            sim_lookup_config(),
        );
        let mut store = c.client(sim_client_config());
        let probe = c.endpoint();
        let written = write_some(&mut store, 5, 30, 21);
        let block = block_of(written[0].0);
        let (set, _) = locate(&probe, block);
        let builder = set[0];
        for seq in 0..3 {
            let id = AllocId {
                block_id: block,
                client_id: 9999,
                seq,
            };
            orphan(&probe, builder, id, b"makes it the builder");
        }
        // Nothing the builder sends to another server arrives in time.
        for &s in &c.servers {
            if s != builder {
                c.network
                    .set_link_delay(builder, s, Duration::from_secs(3600));
            }
        }
        tell(
            &probe,
            NodeId::LOOKUP,
            Message::RequestSeal { block_id: block },
        );
        let mut sealed = false;
        for _ in 0..200 {
            c.network.run_for(Duration::from_millis(5));
            if matches!(locate(&probe, block).1, BlockState::Sealed { .. }) {
                sealed = true;
                break;
            }
        }
        assert!(sealed);
        let b = index_of(&c, builder);
        c.stop_server(b);
        for &s in &c.servers {
            c.network.set_link_delay(builder, s, Duration::ZERO);
        }
        if comes_back {
            std::fs::remove_file(c.server_dir(b).join(format!("{block:016x}.sealed"))).unwrap();
            c.start_server(b);
        }

        c.network.run_for(Duration::from_secs(10));
        wait_until_sealed(&c, &probe, block);
        let (now_set, _) = locate(&probe, block);
        assert_eq!(now_set.contains(&builder), comes_back, "{now_set:?}");
        assert_everywhere(&probe, &written);
    }
}

/// A source's copies are checked as it sends them: a damaged one is reported missing,
/// and the builder fetches the allocation from the next source.
#[test]
fn damage_on_a_source_never_reaches_the_sealed_file() {
    let mut c = cluster("seal_damage_on_source");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 5, 30, 23);
    let block = block_of(written[0].0);
    let (set, _) = locate(&probe, block);
    let (builder, first, second) = (set[0], set[1], set[2]);
    let plant = |server, client_id, bytes: &[u8]| {
        let id = AllocId {
            block_id: block,
            client_id,
            seq: 0,
        };
        orphan(&probe, server, id, bytes);
        BlockKey::from_u128(id.as_u128())
    };
    // The builder holds the most, and the first source the most after it.
    for n in 0..3 {
        plant(
            builder,
            9000 + n,
            format!("only on the builder {n}").as_bytes(),
        );
    }
    let shared: &[u8] = b"on both sources, damaged on the first";
    let key = plant(first, 9100, shared);
    plant(second, 9100, shared);
    plant(first, 9101, b"only on the first source");
    damage_in_open_file(&c, first, block, shared);

    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    wait_until_sealed(&c, &probe, block);
    assert_everywhere(&probe, &written);
    for &server in &set {
        assert_eq!(read_from(&probe, server, key).as_deref(), Some(shared));
    }
}

/// Flips a byte inside the first chunk of a server's sealed file.
fn damage_first_chunk(c: &SimCluster, server: usize, block: u64) {
    use std::io::{Seek, SeekFrom, Write};
    let path = c.server_dir(server).join(format!("{block:016x}.sealed"));
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[20] ^= 0xff;
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(20)).unwrap();
    file.write_all(&bytes[20..21]).unwrap();
}

#[test]
fn a_damaged_sealed_chunk_is_skipped_and_damage_everywhere_is_reported() {
    let mut c = cluster("seal_damaged_chunk");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 6, 30, 14);
    let block = block_of(written[0].0);
    tell(
        &probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    wait_until_sealed(&c, &probe, block);
    // The first allocation written has the lowest id, so it is in the first chunk.
    let (key, bytes) = written[0].clone();

    damage_first_chunk(&c, 0, block);
    for neighbours in [true, false] {
        let config = ClientConfig {
            cache_budget: 0,
            neighbours,
            ..sim_client_config()
        };
        let reader = c.client(config);
        for _ in 0..3 {
            // Whichever server a read starts at, the damaged copy is passed over.
            assert_eq!(reader.read(key).as_ref(), Ok(&bytes), "{neighbours}");
        }
    }

    damage_first_chunk(&c, 1, block);
    damage_first_chunk(&c, 2, block);
    for neighbours in [true, false] {
        let config = ClientConfig {
            cache_budget: 0,
            neighbours,
            ..sim_client_config()
        };
        let reader = c.client(config);
        assert_eq!(
            reader.read(key),
            Err(BlockStoreError::Corrupt(key)),
            "{neighbours}"
        );
    }
}

mod by_hand;

/// A client with no cache, its first write, and the servers holding its block.
fn crash_setup(
    name: &str,
) -> (
    SimCluster,
    ClusterBlockStore<SimEndpoint>,
    SimEndpoint,
    Vec<NodeId>,
) {
    let mut c = cluster(name);
    let mut store = c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    });
    let probe = c.endpoint();
    let first = store.write(b"first").unwrap();
    let set = locate(&probe, block_of(first)).0;
    assert_eq!(set.len(), 3);
    (c, store, probe, set)
}

fn is_write(m: &Message) -> bool {
    matches!(m, Message::WriteTo { .. })
}

/// Reads `key` with a new client that has no cache, so it asks the servers.
fn read_fresh(c: &mut SimCluster, key: BlockKey) -> Result<Vec<u8>, BlockStoreError> {
    c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    })
    .read(key)
}

/// A server loses power in the step that appends an allocation, before its sync. It
/// never acknowledged the allocation, so the client sends it again and the server,
/// started again, stores it: its own file holds it before any seal. With the hold
/// rule broken it acknowledged, then lost it.
#[test]
fn a_server_that_loses_power_while_appending_never_acknowledged_the_allocation() {
    use crate::transport::sim::Crash;
    let (mut c, mut store, probe, set) = crash_setup("crash_hold_one");
    c.network.crash_on(set[0], Crash::PowerLoss, is_write);
    let key = store.write(b"second").unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 1);
    assert_eq!(read_from(&probe, set[0], key), Some(b"second".to_vec()));
    assert_eq!(read_fresh(&mut c, key), Ok(b"second".to_vec()));
}

/// A server crashes in the step that appends an allocation, keeping the unsynced
/// tail, and starts again. The client sends the allocation again, and the server
/// answers from its index. Then it loses power in the step of its next write. The
/// file was synced when it was opened, so the allocation it acknowledged survives.
/// With the sync at open skipped, it acknowledged one it then lost.
#[test]
fn a_server_restarted_with_an_unsynced_tail_keeps_what_it_then_acknowledges() {
    use crate::transport::sim::Crash;
    let (c, mut store, probe, set) = crash_setup("crash_open_one");
    c.network.crash_on(set[0], Crash::Process, is_write);
    let key = store.write(b"second").unwrap();
    c.network.crash_on(set[0], Crash::PowerLoss, is_write);
    let later = store.write(b"third").unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    let stats = c.network.stats();
    assert_eq!((stats.process_crashes, stats.power_losses), (1, 1));
    assert_eq!(read_from(&probe, set[0], key), Some(b"second".to_vec()));
    assert_eq!(read_from(&probe, set[0], later), Some(b"third".to_vec()));
}

/// Every server of the set loses power in the step that appends an allocation. No
/// copy is left to repair from, so a client's read shows whether a write counted
/// before it was durable.
#[test]
fn every_holder_losing_power_while_appending_loses_nothing_acknowledged() {
    use crate::transport::sim::Crash;
    let (mut c, mut store, _probe, set) = crash_setup("crash_hold_all");
    for &server in &set {
        c.network.crash_on(server, Crash::PowerLoss, is_write);
    }
    let key = store.write(b"second").unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 3);
    assert_eq!(read_fresh(&mut c, key), Ok(b"second".to_vec()));
}

/// Every server of the set crashes with an unsynced tail, starts again and answers
/// the resent write from its index. Then every one loses power in the step of its
/// next write. With the sync at open skipped, the acknowledged allocation is gone
/// from every copy.
#[test]
fn every_holder_restarted_with_an_unsynced_tail_keeps_what_it_then_acknowledges() {
    use crate::transport::sim::Crash;
    let (mut c, mut store, _probe, set) = crash_setup("crash_open_all");
    for &server in &set {
        c.network.crash_on(server, Crash::Process, is_write);
    }
    let key = store.write(b"second").unwrap();
    for &server in &set {
        c.network.crash_on(server, Crash::PowerLoss, is_write);
    }
    let later = store.write(b"third").unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    let stats = c.network.stats();
    assert_eq!((stats.process_crashes, stats.power_losses), (3, 3));
    assert_eq!(read_fresh(&mut c, key), Ok(b"second".to_vec()));
    assert_eq!(read_fresh(&mut c, later), Ok(b"third".to_vec()));
}

/// A chunk damaged in one server's sealed file while it was stopped: the server starts
/// with the block, its scrub sets the file aside, and every allocation still reads.
/// The server then registers again without the block, and the lookup service has the
/// copy repaired: the server copies the sealed file back from another holder.
#[test]
fn a_chunk_damaged_on_one_server_is_set_aside_by_its_scrub() {
    let mut c = cluster("scrub_on_a_cluster");
    let mut store = c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    });
    let written = write_some(&mut store, 40, 100, 11);
    c.network.run_for(Duration::from_secs(3));
    let block = written
        .iter()
        .map(|(k, _)| block_of(*k))
        .find(|&b| (0..3).all(|i| sealed_file(&c, i, b).is_some()))
        .expect("a block sealed on every server");
    c.stop_server(0);
    let path = c.server_dir(0).join(format!("{block:016x}.sealed"));
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[16 + 5] ^= 0x10;
    std::fs::write(&path, &bytes).unwrap();
    c.start_server(0);
    c.network.run_for(Duration::from_secs(1));
    assert!(path.with_extension("corrupt").exists());
    for (key, bytes) in &written {
        assert_eq!(store.read(*key).as_ref(), Ok(bytes));
    }
    c.network.run_for(Duration::from_secs(10));
    let repaired = sealed_file(&c, 0, block).expect("the copy is repaired");
    assert_eq!(Some(repaired), sealed_file(&c, 1, block));
}
