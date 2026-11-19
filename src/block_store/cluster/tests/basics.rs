//! Writes and reads on a simulated cluster: full blocks, the cache, faults, and
//! servers or the lookup service down.

use std::collections::{BTreeMap, BTreeSet};

use super::support::{cluster, uncached};
use crate::block_store::cluster::*;
use crate::test_support::{Rng, SimCluster, block_of, locate, read_from, sim_client_config};
use crate::transport::sim::SimConfig;
use crate::wire::BlockState;

#[test]
fn writes_read_back_from_every_server() {
    let mut c = cluster("client_every_server", SimConfig::default());
    let mut store = c.client(uncached());
    let probe = c.endpoint();
    let mut rng = Rng::new(1);
    let mut written = Vec::new();
    for _ in 0..60 {
        let bytes = rng.bytes_upto(100);
        let key = store.write(&bytes).unwrap();
        written.push((key, bytes));
    }
    let client_id = store.client_id().unwrap();
    for (n, (key, bytes)) in written.iter().enumerate() {
        assert_eq!(store.read(*key).as_ref(), Ok(bytes), "allocation {n}");
        let (servers, _) = locate(&probe, block_of(*key));
        assert_eq!(servers.len(), 3);
        for server in servers {
            assert_eq!(read_from(&probe, server, *key).as_ref(), Some(bytes));
        }
        assert_eq!(AllocId::from_u128(key.as_u128()).client_id, client_id);
    }
    // Each block's ids count up from 0.
    let mut by_block: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
    for (key, _) in &written {
        let id = AllocId::from_u128(key.as_u128());
        by_block.entry(id.block_id).or_default().push(id.seq);
    }
    for seqs in by_block.values() {
        assert_eq!(*seqs, (0..seqs.len() as u32).collect::<Vec<_>>());
    }
    assert_eq!(store.stats().cache_misses, 60);
}

#[test]
fn a_full_block_is_reported_and_left() {
    let mut c = cluster("client_full", SimConfig::default());
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let keys: Vec<BlockKey> = (0..50).map(|n| store.write(&[n; 100]).unwrap()).collect();
    let blocks: Vec<u64> = keys.iter().map(|k| block_of(*k)).collect();
    // 50 entries of 116 bytes fill at least four 1024-byte blocks.
    let mut distinct = blocks.clone();
    distinct.dedup();
    assert!(distinct.len() >= 5, "{distinct:?}");
    assert!(store.stats().full_blocks >= 4);
    assert_eq!(store.stats().moved_on, 0);
    // Every block the client left was reported full, and is being sealed or is
    // sealed. The pool holds two blocks, so the client left one only because it
    // filled.
    let last = *distinct.last().unwrap();
    for &block in &distinct[..distinct.len() - 1] {
        assert_ne!(locate(&probe, block).1, BlockState::Open, "block {block}");
    }
    assert_eq!(locate(&probe, last).1, BlockState::Open);
}

#[test]
fn the_cache_answers_without_messages_and_drops_the_oldest() {
    let mut c = cluster("client_cache", SimConfig::default());
    let mut store = c.client(ClientConfig {
        cache_budget: 3 * (100 + CACHE_ENTRY_OVERHEAD),
        ..sim_client_config()
    });
    let keys: Vec<BlockKey> = (0..5).map(|n| store.write(&[n; 100]).unwrap()).collect();
    let sent = c.network.stats().sent;
    for (n, key) in keys.iter().enumerate().skip(2) {
        assert_eq!(store.read(*key).unwrap(), vec![n as u8; 100]);
    }
    assert_eq!(c.network.stats().sent, sent);
    assert_eq!(store.stats().cache_hits, 3);

    assert_eq!(store.read(keys[0]).unwrap(), vec![0; 100]);
    assert_eq!(store.stats().cache_misses, 1);
    assert!(c.network.stats().sent > sent);
}

#[test]
fn unknown_keys_are_not_found() {
    let mut c = cluster("client_not_found", SimConfig::default());
    let mut store = c.client(uncached());
    let key = store.write(b"exists").unwrap();
    let id = AllocId::from_u128(key.as_u128());

    let missing = BlockKey::from_u128(AllocId { seq: 7, ..id }.as_u128());
    assert_eq!(store.read(missing), Err(BlockStoreError::NotFound(missing)));

    let no_block = BlockKey::from_u128(
        AllocId {
            block_id: 999,
            ..id
        }
        .as_u128(),
    );
    assert_eq!(
        store.read(no_block),
        Err(BlockStoreError::NotFound(no_block))
    );
}

#[test]
fn free_is_unsupported_and_large_writes_are_refused() {
    let mut c = cluster("client_refused", SimConfig::default());
    let mut store = c.client(sim_client_config());
    let key = store.write(b"kept").unwrap();
    assert_eq!(store.free(key), Err(BlockStoreError::Unsupported));
    assert_eq!(store.read(key).unwrap(), b"kept");

    // Over the servers' max_allocation, and over what a frame can carry.
    assert_eq!(store.write(&[1; 257]), Err(BlockStoreError::TooLarge));
    assert_eq!(
        store.write(&vec![1; MAX_PAYLOAD + 1]),
        Err(BlockStoreError::TooLarge)
    );
    assert_eq!(store.stats().moved_on, 0);
    assert!(store.write(&[1; 256]).is_ok());
}

#[test]
fn a_faulty_network_loses_no_write() {
    let mut c = cluster("client_faulty", SimConfig::faulty(5));
    let mut store = c.client(uncached());
    let mut rng = Rng::new(5);
    let mut written: Vec<(BlockKey, Vec<u8>)> = Vec::new();
    for step in 0..400 {
        if written.is_empty() || rng.one_in(2) {
            let bytes = rng.bytes_upto(200);
            let key = store
                .write(&bytes)
                .unwrap_or_else(|e| panic!("write at step {step}: {e}"));
            written.push((key, bytes));
        } else {
            let (key, bytes) = &written[rng.below(written.len() as u64) as usize];
            assert_eq!(store.read(*key).as_ref(), Ok(bytes), "step {step}");
        }
    }
    let mut keys: Vec<u128> = written.iter().map(|(k, _)| k.as_u128()).collect();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), written.len());
    let stats = c.network.stats();
    assert!(stats.dropped > 10 && stats.duplicated > 10, "{stats:?}");
}

#[test]
fn clients_share_open_blocks() {
    let mut c = cluster("client_share", SimConfig::default());
    // The pool holds two blocks, handed out in turn, so three clients share them.
    let mut writers: Vec<_> = (0..3).map(|_| c.client(sim_client_config())).collect();
    let mut reader = c.client(uncached());
    let mut written = Vec::new();
    for n in 0..30u8 {
        let store = &mut writers[usize::from(n) % 3];
        let bytes = vec![n; 30];
        written.push((store.write(&bytes).unwrap(), bytes));
    }
    let ids: Vec<u32> = writers.iter().map(|w| w.client_id().unwrap()).collect();
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
    let mut clients_per_block: BTreeMap<u64, BTreeSet<u32>> = BTreeMap::new();
    for (key, bytes) in &written {
        assert_eq!(reader.read(*key).as_ref(), Ok(bytes));
        let id = AllocId::from_u128(key.as_u128());
        clients_per_block
            .entry(id.block_id)
            .or_default()
            .insert(id.client_id);
    }
    assert_eq!(clients_per_block.len(), 2, "{clients_per_block:?}");
    assert!(
        clients_per_block.values().any(|c| c.len() == 2),
        "{clients_per_block:?}"
    );
    // The reader never wrote, so never registered.
    assert_eq!(reader.client_id(), None);
    reader.write(b"x").unwrap();
    assert!(reader.client_id().is_some());
}

#[test]
fn a_stopped_server_does_not_stop_reads() {
    let mut c = cluster("client_server_down", SimConfig::default());
    let mut store = c.client(uncached());
    let probe = c.endpoint();
    let written: Vec<(BlockKey, Vec<u8>)> = (0..20u8)
        .map(|n| (store.write(&[n; 50]).unwrap(), vec![n; 50]))
        .collect();

    c.stop_server(0);
    let reader = c.client(uncached());
    for (key, bytes) in &written {
        assert_eq!(reader.read(*key).as_ref(), Ok(bytes));
    }
    // Every block is on all three servers, so writes need the stopped one.
    assert_eq!(store.write(b"blocked"), Err(BlockStoreError::Unavailable));

    // Back from its directory, it has everything it acknowledged.
    c.start_server(0);
    for (key, bytes) in &written {
        assert_eq!(read_from(&probe, c.servers[0], *key).as_ref(), Some(bytes));
    }
    let key = store.write(b"unblocked").unwrap();
    assert_eq!(reader.read(key).unwrap(), b"unblocked");
}

#[test]
fn writes_and_reads_carry_on_while_the_lookup_service_is_down() {
    let mut c = cluster("client_lookup_down", SimConfig::default());
    let mut store = c.client(uncached());
    let first = store.write(b"first").unwrap();

    c.stop_lookup();
    // The current block and the known server sets need no lookup service.
    let second = store.write(b"second").unwrap();
    assert_eq!(block_of(first), block_of(second));
    assert_eq!(store.read(first).unwrap(), b"first");
    // A new client knows no server set, and cannot register.
    let mut fresh = c.client(uncached());
    assert_eq!(fresh.read(first), Err(BlockStoreError::Unavailable));
    assert_eq!(fresh.write(b"x"), Err(BlockStoreError::Unavailable));

    c.start_lookup();
    // The servers register again on their next heartbeat.
    c.network.run_for(Duration::from_millis(500));
    assert_eq!(fresh.read(second).unwrap(), b"second");
    let key = fresh.write(b"third").unwrap();
    assert_eq!(store.read(key).unwrap(), b"third");
    // Filling the block makes the client ask for another, from the restarted service.
    let keys: Vec<BlockKey> = (0..20).map(|_| store.write(&[7; 100]).unwrap()).collect();
    assert!(keys.iter().any(|k| block_of(*k) != block_of(first)));
}

/// Flips the last byte of server `i`'s file for `block`, while the server is running.
fn damage_last_byte(c: &SimCluster, i: usize, block: u64) {
    use std::io::{Seek, SeekFrom, Write};
    let path = c.server_dir(i).join(format!("{block:016x}.open"));
    let mut bytes = std::fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(last as u64)).unwrap();
    file.write_all(&bytes[last..]).unwrap();
}

#[test]
fn a_damaged_copy_is_skipped_and_damage_everywhere_is_reported() {
    let mut c = cluster("client_corrupt", SimConfig::default());
    let mut store = c.client(uncached());
    let key = store.write(b"payload").unwrap();
    let block = block_of(key);

    damage_last_byte(&c, 0, block);
    for _ in 0..3 {
        // Whichever server a read starts at, the damaged copy is passed over.
        assert_eq!(store.read(key).unwrap(), b"payload");
    }

    damage_last_byte(&c, 1, block);
    damage_last_byte(&c, 2, block);
    assert_eq!(store.read(key), Err(BlockStoreError::Corrupt(key)));
}
