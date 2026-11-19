//! Repair: replacing lost servers, fetching the journaled version, and sealing again
//! a block whose only holder is lost.

use std::time::Duration;

use super::support::{
    assert_everywhere, cluster, index_of, open_file_exists, orphan, sealed_file, tell,
    wait_until_sealed, write_some,
};
use crate::test_support::{
    SimCluster, block_of, locate, sim_client_config, sim_lookup_config, tiny_server_config,
};
use crate::transport::sim::SimConfig;
use crate::wire::{AllocId, BlockState, Message, NodeId};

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
