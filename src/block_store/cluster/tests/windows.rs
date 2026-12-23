//! `write_many`'s windows: moving to other blocks, writing again, failures, and
//! a B-tree flush's batches; and `write_linked`'s.

use std::sync::atomic::{AtomicU64, Ordering};

use super::support::{cluster, uncached};
use crate::block_server::BlockServerConfig;
use crate::block_store::cluster::*;
use crate::block_store::{Link, LinkedBlock};
use crate::btree::{BTree, BTreeConfig, RecordKey};
use crate::lookup::LookupConfig;
use crate::test_support::{
    Rng, SimCluster, ask, block_of, locate, read_from, sim_client_config, sim_lookup_config,
    tiny_server_config,
};
use crate::transport::Endpoint;
use crate::transport::sim::{Crash, SimConfig, SimEndpoint};
use crate::wire::{BlockState, NO_GROUP};

/// The capacity race from the client's side: one server of a block has no room for
/// the allocation, so the client moves on and ends with one id on every server.
#[test]
fn a_write_refused_by_one_server_moves_to_another_block() {
    let mut c = SimCluster::new(
        "client_race",
        SimConfig::default(),
        3,
        tiny_server_config(),
        LookupConfig {
            open_pool_size: 1,
            ..sim_lookup_config()
        },
    );
    let mut store = c.client(uncached());
    let probe = c.endpoint();
    let first = store.write(b"first").unwrap();
    let block = block_of(first);

    // Another writer fills the block on the first server only.
    let mut seq = 0;
    loop {
        let id = AllocId {
            block_id: block,
            client_id: 9999,
            seq,
        };
        let bytes = vec![5; 200];
        let message = Message::WriteTo {
            alloc_id: id.as_u128(),
            checksum: allocation_checksum(id, &bytes),
            bytes,
            group: NO_GROUP,
        };
        seq += 1;
        match ask(&probe, c.servers[0], message) {
            Message::Written { .. } => {}
            Message::Rejected {
                reason: RejectReason::Full,
            } => break,
            other => panic!("unexpected reply {other:?}"),
        }
    }

    let bytes = vec![6; 256];
    let key = store.write(&bytes).unwrap();
    assert_ne!(block_of(key), block);
    assert_eq!(store.stats().moved_on, 1);
    for &server in &c.servers {
        assert_eq!(read_from(&probe, server, key).as_ref(), Some(&bytes));
    }
    // The block was reported full, so it is sealed. The refused attempt left orphans
    // on the other two servers, and the seal keeps the union, so every server now
    // holds the orphan too.
    c.network.run_for(Duration::from_secs(2));
    assert!(matches!(locate(&probe, block).1, BlockState::Sealed { .. }));
    let orphan = BlockKey::from_u128(
        AllocId {
            seq: 1,
            ..AllocId::from_u128(first.as_u128())
        }
        .as_u128(),
    );
    for &server in &c.servers {
        assert_eq!(read_from(&probe, server, orphan).as_ref(), Some(&bytes));
    }
}

fn slices(blocks: &[Vec<u8>]) -> Vec<&[u8]> {
    blocks.iter().map(Vec::as_slice).collect()
}

/// Windows of `max_in_flight` bytes each go to the block's servers together, and the
/// keys come back in order, with sequence numbers in order within the block.
#[test]
fn write_many_sends_each_window_together_and_keeps_the_order() {
    let mut c = cluster("client_many", SimConfig::default());
    let mut store = c.client(ClientConfig {
        max_in_flight: 100,
        ..uncached()
    });
    let probe = c.endpoint();
    assert!(store.write_many(&[]).is_empty());
    assert_eq!(
        store.client_id(),
        None,
        "nothing to write, so no registration"
    );
    // Ten allocations of 20 bytes, five to a window, all in one block.
    let blocks: Vec<Vec<u8>> = (0..10u8).map(|n| vec![n; 20]).collect();
    let keys: Vec<BlockKey> = store
        .write_many(&slices(&blocks))
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let stats = store.stats();
    assert_eq!((stats.batches, stats.writes, stats.moved_on), (2, 10, 0));
    for (n, key) in keys.iter().enumerate() {
        let id = AllocId::from_u128(key.as_u128());
        assert_eq!((id.block_id, id.seq), (block_of(keys[0]), n as u32));
        for &server in &c.servers {
            assert_eq!(read_from(&probe, server, *key).as_ref(), Some(&blocks[n]));
        }
    }
}

/// A window larger than a block's room runs on into the next blocks. Those blocks do
/// not count against its allocations' attempts, so it uses more blocks than
/// `max_attempts` and still succeeds.
#[test]
fn a_window_runs_on_into_as_many_blocks_as_it_needs() {
    let mut c = cluster("client_runs_on", SimConfig::default());
    let mut store = c.client(ClientConfig {
        max_in_flight: 1 << 20,
        ..uncached()
    });
    // 40 allocations of 100 bytes: a block holds at most 13 of them.
    let blocks: Vec<Vec<u8>> = (0..40u8).map(|n| vec![n; 100]).collect();
    let keys: Vec<BlockKey> = store
        .write_many(&slices(&blocks))
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let mut used: Vec<u64> = keys.iter().map(|k| block_of(*k)).collect();
    used.dedup();
    assert!(used.len() > sim_client_config().max_attempts, "{used:?}");
    let stats = store.stats();
    assert_eq!(stats.batches, used.len() as u64, "{stats:?}");
    assert_eq!(stats.moved_on, used.len() as u64 - 1, "{stats:?}");
    assert_eq!(stats.writes, 40);
    for (key, bytes) in keys.iter().zip(&blocks) {
        assert_eq!(store.read(*key).as_ref(), Ok(bytes));
    }
}

/// One server of the block has room for only two of a window's four allocations. The
/// two it took are kept where they are, and only the other two are written again, in
/// another block.
#[test]
fn a_window_writes_again_only_what_not_every_server_stored() {
    let mut c = SimCluster::new(
        "client_window_partial",
        SimConfig::default(),
        3,
        tiny_server_config(),
        LookupConfig {
            open_pool_size: 1,
            ..sim_lookup_config()
        },
    );
    let mut store = c.client(uncached());
    let probe = c.endpoint();
    let first = store.write(b"first").unwrap();
    let block = block_of(first);
    // Another writer fills the first server's file to 1456 bytes: room for exactly
    // two entries of 24 bytes (and 16 of header each) under the 1536-byte hard limit.
    for (seq, n) in [256, 256, 256, 256, 256, 39].into_iter().enumerate() {
        let id = AllocId {
            block_id: block,
            client_id: 9999,
            seq: seq as u32,
        };
        let bytes = vec![5; n];
        let message = Message::WriteTo {
            alloc_id: id.as_u128(),
            checksum: allocation_checksum(id, &bytes),
            bytes,
            group: NO_GROUP,
        };
        assert!(matches!(
            ask(&probe, c.servers[0], message),
            Message::Written { .. }
        ));
    }

    let blocks: Vec<Vec<u8>> = (1..=4u8).map(|n| vec![n; 24]).collect();
    let keys: Vec<BlockKey> = store
        .write_many(&slices(&blocks))
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let ids: Vec<AllocId> = keys
        .iter()
        .map(|k| AllocId::from_u128(k.as_u128()))
        .collect();
    assert_eq!((ids[0].block_id, ids[0].seq), (block, 1));
    assert_eq!((ids[1].block_id, ids[1].seq), (block, 2));
    let next = ids[2].block_id;
    assert_ne!(next, block);
    assert_eq!((ids[2].seq, ids[3].block_id, ids[3].seq), (0, next, 1));
    let stats = store.stats();
    assert_eq!((stats.batches, stats.moved_on, stats.writes), (3, 1, 5));
    for (key, bytes) in keys.iter().zip(&blocks) {
        for &server in &c.servers {
            assert_eq!(read_from(&probe, server, *key).as_ref(), Some(bytes));
        }
    }
    // The new block holds the two written again and nothing else from this client.
    let beyond = BlockKey::from_u128(AllocId { seq: 2, ..ids[3] }.as_u128());
    for &server in &c.servers {
        assert_eq!(read_from(&probe, server, beyond), None);
    }
    // The first try of the third is an orphan in the old block, on the servers that
    // took it (and, once the block is sealed with the union, on the first too).
    let orphan = BlockKey::from_u128(AllocId { seq: 3, ..ids[0] }.as_u128());
    assert_eq!(read_from(&probe, c.servers[1], orphan), Some(vec![3; 24]));
}

/// A failed allocation fails the windows after its own, with its error, and they are
/// not sent. Allocations of its own window keep their own results.
#[test]
fn a_failure_stops_the_windows_after_it() {
    let mut c = cluster("client_window_fails", SimConfig::default());
    let mut store = c.client(ClientConfig {
        max_in_flight: 100,
        ..uncached()
    });
    // The servers refuse the 300-byte allocation, which is a window of its own.
    let blocks = vec![
        vec![1; 50],
        vec![2; 50],
        vec![3; 300],
        vec![4; 50],
        vec![5; 50],
    ];
    let results = store.write_many(&slices(&blocks));
    assert!(results[0].is_ok() && results[1].is_ok(), "{results:?}");
    for result in &results[2..] {
        assert_eq!(*result, Err(BlockStoreError::TooLarge));
    }
    assert_eq!((store.stats().batches, store.stats().writes), (2, 2));

    // In one window, the allocation after the refused one is stored all the same.
    let mut store = c.client(ClientConfig {
        max_in_flight: 1000,
        ..uncached()
    });
    let blocks = vec![vec![1; 50], vec![2; 300], vec![3; 50]];
    let results = store.write_many(&slices(&blocks));
    assert!(results[0].is_ok() && results[2].is_ok(), "{results:?}");
    assert_eq!(results[1], Err(BlockStoreError::TooLarge));
    let key = *results[2].as_ref().unwrap();
    assert_eq!(store.read(key).unwrap(), vec![3; 50]);

    // One too large for any frame ends the window before it, and is not sent.
    let mut store = c.client(uncached());
    let blocks = vec![vec![1; 50], vec![2; MAX_PAYLOAD + 1], vec![3; 50]];
    let results = store.write_many(&slices(&blocks));
    assert!(results[0].is_ok(), "{results:?}");
    assert_eq!(
        results[1..],
        [
            Err(BlockStoreError::TooLarge),
            Err(BlockStoreError::TooLarge)
        ]
    );
    assert_eq!((store.stats().batches, store.stats().writes), (1, 1));
}

/// A flush goes to the servers as one batch, whatever the tree's height: every branch
/// holds the ids its children are given in the same window. With syncs that take
/// time, a flush into a block already open waits for no more than two of them (the
/// simulator hands a server one frame a step, so the first frame's sync begins alone
/// and the next covers the rest), where a level at a time would wait for at least
/// one a level.
#[test]
fn a_flush_goes_in_one_batch() {
    let server = BlockServerConfig {
        soft_limit: 64 << 10,
        hard_limit: 128 << 10,
        max_allocation: 4096,
        ..tiny_server_config()
    };
    let sync = Duration::from_millis(10);
    let sim = SimConfig {
        min_sync: sync,
        max_sync: sync,
        ..SimConfig::default()
    };
    let mut c = SimCluster::new("client_flush_linked", sim, 3, server, sim_lookup_config());
    let client = c.client(ClientConfig {
        max_in_flight: 64 << 10,
        ..uncached()
    });
    let probe = c.endpoint();
    let mut tree = BTree::with_config(client, BTreeConfig::new(64, 8)).unwrap();
    let mut rng = Rng::new(3);
    for key in 0..12u128 {
        let n = 100 + rng.below(200) as usize;
        tree.write(RecordKey::from_u128(key), 0, &rng.bytes(n))
            .unwrap();
    }
    // The leaves and at least two levels of branches above them: a branch block
    // starts with its level.
    let check = |tree: &BTree<ClusterBlockStore<SimEndpoint>>, before: ClientStats| {
        let after = tree.store().stats();
        let root = tree.root().unwrap();
        let levels = 2 + u64::from(tree.store().read(root).unwrap()[0]);
        assert!(levels >= 3, "{levels}");
        assert_eq!(after.batches - before.batches, 1, "{after:?}");
        assert_eq!(after.moved_on, before.moved_on);
        assert_eq!(after.relinked, before.relinked);
        after.writes - before.writes
    };
    let before = tree.store().stats();
    tree.flush().unwrap();
    let written = check(&tree, before);
    assert!(written > 40, "{written} blocks");

    // An edit rewrites a leaf or two and the branches above them, in the block the
    // first flush opened.
    let before = tree.store().stats();
    tree.replace(RecordKey::from_u128(5), 10, 20, b"replaced")
        .unwrap();
    let start = probe.now();
    tree.flush().unwrap();
    let took = probe.now().since(start);
    check(&tree, before);
    assert!(took < sync * 3, "{took:?}");
    tree.verify().unwrap();
}

/// A block of `size` bytes from `rng` that links to each of `to`: a branch's header of
/// four bytes, then 16 bytes for each link, then its own bytes.
fn linked(rng: &mut Rng, to: &[usize], size: usize) -> LinkedBlock {
    let mut bytes = vec![1, 0, 0, 0];
    bytes.resize(4 + 16 * to.len(), 0);
    let own = size.saturating_sub(bytes.len());
    bytes.extend(rng.bytes(own));
    let links = to
        .iter()
        .enumerate()
        .map(|(k, &to)| Link { at: 4 + 16 * k, to })
        .collect();
    LinkedBlock { bytes, links }
}

/// A tree of `leaves` leaves of `size` bytes and branches of up to `fan` children, as a
/// flush writes one: the leaves first, then each level of branches.
fn linked_tree(rng: &mut Rng, leaves: usize, fan: usize, size: usize) -> Vec<LinkedBlock> {
    let mut blocks: Vec<LinkedBlock> = (0..leaves).map(|_| linked(rng, &[], size)).collect();
    let mut level: Vec<usize> = (0..leaves).collect();
    while level.len() > 1 {
        let mut next = Vec::new();
        for children in level.chunks(fan) {
            next.push(blocks.len());
            blocks.push(linked(rng, children, 0));
        }
        level = next;
    }
    blocks
}

/// Checks the results of a `write_linked` of `sent`: every block is stored on every
/// server of its block's set, holding its own bytes and, at each link, the key that
/// came back for the block it links to. `after`, the blocks as the call left them,
/// hold the same.
fn check_linked(
    c: &mut SimCluster,
    sent: &[LinkedBlock],
    after: &[LinkedBlock],
    results: &[Result<BlockKey, BlockStoreError>],
) {
    let probe = c.endpoint();
    for (i, result) in results.iter().enumerate() {
        let key = result
            .as_ref()
            .unwrap_or_else(|err| panic!("block {i}: {err}"));
        let mut want = sent[i].bytes.clone();
        for link in &sent[i].links {
            let to = results[link.to].as_ref().unwrap();
            want[link.at..link.at + 16].copy_from_slice(&to.as_u128().to_le_bytes());
        }
        assert_eq!(after[i].bytes, want, "block {i}");
        let (servers, _) = locate(&probe, block_of(*key));
        for server in servers {
            assert_eq!(
                read_from(&probe, server, *key),
                Some(want.clone()),
                "block {i}"
            );
        }
    }
}

/// A tree written with `write_linked` in one window: one batch, nothing written again,
/// and each branch holds its children's keys.
#[test]
fn a_tree_goes_in_one_window_with_its_links() {
    let mut c = SimCluster::new(
        "client_linked_tree",
        SimConfig::default(),
        3,
        BlockServerConfig {
            soft_limit: 64 << 10,
            hard_limit: 128 << 10,
            ..tiny_server_config()
        },
        sim_lookup_config(),
    );
    let mut store = c.client(ClientConfig {
        max_in_flight: 64 << 10,
        ..uncached()
    });
    let mut rng = Rng::new(4);
    let sent = linked_tree(&mut rng, 20, 3, 60);
    let mut blocks = sent.clone();
    let results = store.write_linked(&mut blocks);
    let stats = store.stats();
    assert_eq!(
        (stats.batches, stats.writes, stats.relinked, stats.moved_on),
        (1, sent.len() as u64, 0, 0)
    );
    check_linked(&mut c, &sent, &blocks, &results);
    assert!(store.write_linked(&mut []).is_empty());

    // In windows of 200 bytes: each window holds the final keys of the blocks of
    // earlier windows it links to.
    let mut store = c.client(ClientConfig {
        max_in_flight: 200,
        ..uncached()
    });
    let mut blocks = sent.clone();
    let results = store.write_linked(&mut blocks);
    assert!(store.stats().batches > 3, "{:?}", store.stats());
    check_linked(&mut c, &sent, &blocks, &results);
}

/// One server of the block has room for the first and last of three blocks, not the
/// middle one, which the last links to. The first stays where it is; the middle one
/// and the last, which holds the middle one's old id, are written again in another
/// block, the last holding the middle one's new key. Its first copy stays behind,
/// never referenced.
#[test]
fn a_block_that_fills_part_way_sends_the_moved_blocks_and_their_parents_again() {
    let mut c = SimCluster::new(
        "client_linked_partial",
        SimConfig::default(),
        3,
        tiny_server_config(),
        LookupConfig {
            open_pool_size: 1,
            ..sim_lookup_config()
        },
    );
    let mut store = c.client(uncached());
    let probe = c.endpoint();
    let first = store.write(b"first").unwrap();
    let block = block_of(first);
    // Another writer fills the first server's file to 1436 bytes: 100 bytes of room
    // under the 1536-byte hard limit, for an entry of 24 bytes and one of 36 (each with
    // 16 of header), not one of 100.
    for (seq, n) in [256, 256, 256, 256, 256, 19].into_iter().enumerate() {
        let id = AllocId {
            block_id: block,
            client_id: 9999,
            seq: seq as u32,
        };
        let bytes = vec![5; n];
        let message = Message::WriteTo {
            alloc_id: id.as_u128(),
            checksum: allocation_checksum(id, &bytes),
            bytes,
            group: NO_GROUP,
        };
        assert!(matches!(
            ask(&probe, c.servers[0], message),
            Message::Written { .. }
        ));
    }
    let mut rng = Rng::new(5);
    let sent = vec![
        linked(&mut rng, &[], 24),
        linked(&mut rng, &[], 100),
        linked(&mut rng, &[0, 1], 36),
    ];
    let mut blocks = sent.clone();
    let results = store.write_linked(&mut blocks);
    check_linked(&mut c, &sent, &blocks, &results);
    let ids: Vec<AllocId> = results
        .iter()
        .map(|r| AllocId::from_u128(r.as_ref().unwrap().as_u128()))
        .collect();
    assert_eq!((ids[0].block_id, ids[0].seq), (block, 1));
    let next = ids[1].block_id;
    assert_ne!(next, block);
    assert_eq!((ids[1].seq, ids[2].block_id, ids[2].seq), (0, next, 1));
    let stats = store.stats();
    assert_eq!(
        (stats.batches, stats.moved_on, stats.relinked, stats.writes),
        (3, 1, 1, 4),
        "{stats:?}"
    );
    // The last block's first copy, in the old block, holds the first one's key and
    // the middle one's old id.
    let orphan = BlockKey::from_u128(AllocId { seq: 3, ..ids[0] }.as_u128());
    let old = AllocId { seq: 2, ..ids[0] }.as_u128();
    let copy = read_from(&probe, c.servers[1], orphan).unwrap();
    assert_eq!(copy[4..20], blocks[2].bytes[4..20]);
    assert_eq!(copy[20..36], old.to_le_bytes());
    assert_ne!(blocks[2].bytes[20..36], old.to_le_bytes());
}

/// One server of the set loses power in the step that appends the third allocation
/// of a window, and starts again: it never answered that one, so the client sends it
/// again. Every block ends stored, each holding its links' final keys.
#[test]
fn a_server_losing_power_part_way_through_a_window_loses_no_link() {
    for n in [1, 3, 8] {
        let mut c = SimCluster::new(
            &format!("client_linked_power_{n}"),
            SimConfig::default(),
            3,
            BlockServerConfig {
                soft_limit: 64 << 10,
                hard_limit: 128 << 10,
                ..tiny_server_config()
            },
            sim_lookup_config(),
        );
        let mut store = c.client(uncached());
        let probe = c.endpoint();
        let first = store.write(b"first").unwrap();
        let set = locate(&probe, block_of(first)).0;
        let seen = AtomicU64::new(0);
        c.network.crash_on(set[0], Crash::PowerLoss, move |m| {
            matches!(m, Message::WriteTo { .. }) && seen.fetch_add(1, Ordering::Relaxed) + 1 == n
        });
        let mut rng = Rng::new(6 + n);
        let sent = linked_tree(&mut rng, 9, 3, 50);
        let mut blocks = sent.clone();
        let results = store.write_linked(&mut blocks);
        assert_eq!(c.network.planned_crashes(), 0, "{n}");
        assert_eq!(c.network.stats().power_losses, 1, "{n}");
        check_linked(&mut c, &sent, &blocks, &results);
    }
}
