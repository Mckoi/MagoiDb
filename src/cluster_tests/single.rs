//! The single shape: one block server, one copy of each block. Seals of a set of one,
//! the server losing power at each step of a seal, a block cut back by a power loss
//! and then sealed, and damage to the only sealed copy.
//!
//! The lookup service runs with the preset's heartbeat timeout, out of reach
//! (`test_support::single_lookup_config`): no server is ever taken as lost, so a seal
//! never starts because the server went silent, as in `LocalConfig::single`.

use std::io::Write;
use std::time::Duration;

use super::support::{
    Written, aging, assert_everywhere, open_file_exists, sealed_file, tell, wait_until_sealed,
    write_some,
};
use crate::block_server::BlockServerConfig;
use crate::block_store::{BlockStore, BlockStoreError, ClientConfig, ClusterBlockStore};
use crate::test_support::{
    SimCluster, block_of, locate, read_from, sim_client_config, single_lookup_config,
    tiny_server_config,
};
use crate::transport::sim::{Crash, SimConfig, SimEndpoint};
use crate::wire::{BlockState, Message, NodeId};

fn single_with(name: &str, server: BlockServerConfig) -> SimCluster {
    SimCluster::new(
        name,
        SimConfig::default(),
        1,
        server,
        single_lookup_config(),
    )
}

fn single(name: &str) -> SimCluster {
    single_with(name, tiny_server_config())
}

/// A client with no cache, so that reads go to the server.
fn uncached(c: &mut SimCluster) -> ClusterBlockStore<SimEndpoint> {
    c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    })
}

/// Every allocation reads back through a new client with no cache.
fn reads_back(c: &mut SimCluster, written: &Written) {
    let reader = uncached(c);
    for (key, bytes) in written {
        assert_eq!(reader.read(*key).as_ref(), Ok(bytes), "{key}");
    }
}

/// Asks for `block` to be sealed and waits until it is.
fn seal(c: &SimCluster, probe: &SimEndpoint, block: u64) -> Vec<u8> {
    tell(
        probe,
        NodeId::LOOKUP,
        Message::RequestSeal { block_id: block },
    );
    wait_until_sealed(c, probe, block)
}

#[test]
fn a_set_of_one_seals() {
    let mut c = single("single_seals");
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let written = write_some(&mut store, 80, 60, 21);
    let mut blocks: Vec<u64> = written.iter().map(|(k, _)| block_of(*k)).collect();
    blocks.dedup();
    assert!(blocks.len() >= 3, "{blocks:?}");
    for &block in &blocks {
        assert_eq!(locate(&probe, block).0, vec![NodeId(1)]);
    }
    // Every block but the last was reported full.
    for &block in &blocks[..blocks.len() - 1] {
        wait_until_sealed(&c, &probe, block);
    }
    assert_everywhere(&probe, &written);
    reads_back(&mut c, &written);
}

/// The server loses power in the step that appends an allocation, before its sync. It
/// never acknowledged it, so the client sends it again to the server started again.
#[test]
fn the_server_losing_power_while_appending_never_acknowledged_the_allocation() {
    let mut c = single("single_power_append");
    let mut store = uncached(&mut c);
    let probe = c.endpoint();
    let first = store.write(b"first").unwrap();
    c.network
        .crash_on(NodeId(1), Crash::PowerLoss, |m: &Message| {
            matches!(m, Message::WriteTo { .. })
        });
    let second = store.write(b"second").unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 1);
    assert_eq!(read_from(&probe, NodeId(1), first), Some(b"first".to_vec()));
    assert_eq!(
        read_from(&probe, NodeId(1), second),
        Some(b"second".to_vec())
    );
    reads_back(
        &mut c,
        &vec![(first, b"first".to_vec()), (second, b"second".to_vec())],
    );
}

/// Writes a few allocations into one block, then plans a power loss of the server in
/// the step that delivers the first message `when` matches, asks for the block to be
/// sealed, and waits until it is. Every allocation is in the sealed block.
fn power_loss_during_a_seal(name: &str, when: fn(&Message) -> bool) {
    let mut c = single(name);
    let mut store = uncached(&mut c);
    let probe = c.endpoint();
    let written = write_some(&mut store, 5, 30, 22);
    let block = block_of(written[0].0);
    assert!(written.iter().all(|(k, _)| block_of(*k) == block));
    c.network.crash_on_step(NodeId(1), Crash::PowerLoss, when);
    seal(&c, &probe, block);
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 1);
    assert!(!open_file_exists(&c, 0, block));
    assert_everywhere(&probe, &written);
    reads_back(&mut c, &written);
}

#[test]
fn the_server_losing_power_while_frozen() {
    power_loss_during_a_seal("single_power_frozen", |m| {
        matches!(m, Message::Freeze { .. })
    });
}

/// The server hands the build to its disk worker and loses power: the worker stops
/// with it, part way, and its temporary file is deleted when the server starts again.
#[test]
fn the_server_losing_power_while_its_disk_worker_builds() {
    power_loss_during_a_seal("single_power_build", |m| matches!(m, Message::Build { .. }));
}

/// The disk worker's answer arrives and the server puts the sealed file in place, then
/// loses power before its `Built` leaves: the lookup service never recorded the
/// sealed version. When the seal is asked for again, the server answers that it holds
/// one, and it is adopted.
#[test]
fn the_server_losing_power_after_the_build_before_the_seal_is_recorded() {
    power_loss_during_a_seal("single_power_built", |m| {
        matches!(m, Message::SealedBuilt { .. })
    });
}

/// A power loss cut a write that was never acknowledged part way: its entry is torn,
/// so the server, started again, cuts it off and marks the block incomplete. The seal
/// decides from that one list, as a first seal does, and keeps every acknowledged
/// allocation.
#[test]
fn a_block_cut_back_by_a_power_loss_is_sealed() {
    let mut c = single("single_cut_back");
    let mut store = uncached(&mut c);
    let probe = c.endpoint();
    let written = write_some(&mut store, 5, 30, 23);
    let block = block_of(written[0].0);
    c.stop_server(0);
    let path = c.server_dir(0).join(format!("{block:016x}.open"));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    // An entry header whose length runs past the end of the file.
    file.write_all(&[9, 0, 0, 0, 1, 0, 0, 0, 200, 0, 0, 0, 1, 2])
        .unwrap();
    drop(file);
    c.start_server(0);
    c.network.run_for(Duration::from_millis(200));
    let header = std::fs::read(&path).unwrap();
    let flags = u16::from_le_bytes([header[6], header[7]]);
    assert_eq!(flags & 2, 2, "the block is marked incomplete");
    seal(&c, &probe, block);
    assert_everywhere(&probe, &written);
    reads_back(&mut c, &written);
}

/// The only sealed copy of a block is damaged while the server is stopped. What
/// happens is pinned here, and `docs/operators/operations.md` describes it: the scrub sets the
/// file aside as `.corrupt` and the server registers again without the block; the
/// lookup service finds no live holder and seals the block again; the server has no
/// file for it, makes an empty frozen one marked incomplete and reports its list as
/// not complete; a second seal decides only from a complete list, so the block stays
/// `Sealing`, and a read of any of its allocations is `NotFound`. Every other block
/// still reads.
#[test]
fn damage_to_the_only_sealed_copy_loses_the_block() {
    let mut c = SimCluster::new(
        "single_damage",
        SimConfig::default(),
        1,
        tiny_server_config(),
        aging(single_lookup_config()),
    );
    let mut store = uncached(&mut c);
    let probe = c.endpoint();
    let written = write_some(&mut store, 40, 100, 24);
    c.network.run_for(Duration::from_secs(3));
    let mut blocks: Vec<u64> = written.iter().map(|(k, _)| block_of(*k)).collect();
    blocks.dedup();
    let sealed: Vec<u64> = blocks
        .iter()
        .copied()
        .filter(|&b| sealed_file(&c, 0, b).is_some())
        .collect();
    assert!(sealed.len() >= 2, "{blocks:?}");
    let block = sealed[0];
    let BlockState::Sealed { .. } = locate(&probe, block).1 else {
        panic!("block {block} is not sealed");
    };

    c.stop_server(0);
    let path = c.server_dir(0).join(format!("{block:016x}.sealed"));
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[16 + 5] ^= 0x10;
    std::fs::write(&path, &bytes).unwrap();
    c.start_server(0);
    c.network.run_for(Duration::from_secs(10));

    assert!(path.with_extension("corrupt").exists());
    assert!(!path.exists());
    assert_eq!(locate(&probe, block).1, BlockState::Sealing);
    let open = c.server_dir(0).join(format!("{block:016x}.open"));
    let header = std::fs::read(&open).unwrap();
    let flags = u16::from_le_bytes([header[6], header[7]]);
    assert_eq!(flags & 3, 3, "an empty block, frozen and marked incomplete");
    assert_eq!(header.len(), 20, "the open file holds no allocation");

    let reader = uncached(&mut c);
    let (lost, kept): (Written, Written) = written
        .iter()
        .cloned()
        .partition(|(k, _)| block_of(*k) == block);
    assert!(!lost.is_empty());
    for (key, _) in &lost {
        assert_eq!(reader.read(*key), Err(BlockStoreError::NotFound(*key)));
    }
    for (key, bytes) in &kept {
        assert_eq!(reader.read(*key).as_ref(), Ok(bytes), "{key}");
    }
    // It stays so.
    c.network.run_for(Duration::from_secs(10));
    assert_eq!(locate(&probe, block).1, BlockState::Sealing);
}
