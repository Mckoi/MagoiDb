//! Damage in open and sealed files never reaching a sealed file, and the scrub.

use std::time::Duration;

use super::support::{
    assert_everywhere, cluster, index_of, orphan, sealed_file, tell, wait_until_sealed, write_some,
};
use crate::block_store::{BlockKey, BlockStore, BlockStoreError, ClientConfig};
use crate::test_support::{SimCluster, block_of, locate, read_from, sim_client_config};
use crate::wire::{AllocId, Message, NodeId};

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
