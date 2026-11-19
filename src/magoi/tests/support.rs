//! Shared helpers: simulated clusters, settings and partitions.

use crate::lookup::LookupConfig;
use crate::magoi::*;
use crate::test_support::{
    SimCluster, SimConnector, sim_client_config, sim_lookup_config, sim_partition_client_config,
    tiny_server_config,
};
use crate::transport::sim::SimConfig;

/// Leaves of 16 bytes and branches of 4 entries: every root fits a tiny allocation.
pub(super) fn caps() -> TreeCaps {
    TreeCaps {
        max_leaf_size: 16,
        max_branch_entries: 4,
        max_root_entries: 4,
    }
}

pub(super) fn rk(n: u128) -> RecordKey {
    RecordKey::from_u128(n)
}

/// The type of the tests' partitions that take only commits built on the head.
pub(super) const PLAIN: &str = "plain";

pub(super) fn settings() -> Settings {
    Settings {
        block_client: sim_client_config(),
        partition_client: sim_partition_client_config(),
        write_buffer: 64,
        ..Settings::default()
    }
}

/// Three block servers and three partition servers, each partition held by all of
/// them. `setup` runs before the partition servers start.
pub(super) fn cluster_with(name: &str, setup: impl FnOnce(&mut SimCluster)) -> SimCluster {
    let lookup = LookupConfig {
        partition_replication: 3,
        ..sim_lookup_config()
    };
    let mut c = SimCluster::new(name, SimConfig::default(), 3, tiny_server_config(), lookup);
    setup(&mut c);
    c.add_partition_servers(3);
    c
}

pub(super) fn cluster(name: &str) -> SimCluster {
    cluster_with(name, |_| {})
}

/// A partition of type `kind`, created and found.
pub(super) fn partition(
    magoi: &Magoi<SimConnector>,
    name: &str,
    kind: &str,
) -> Partition<SimConnector> {
    magoi.create_partition(name, kind, caps()).unwrap();
    magoi.partition(name).unwrap()
}

/// Commits `records` as whole records in one transaction.
pub(super) fn put_all<C: Connector>(db: &Partition<C>, records: &[(u128, &[u8])]) -> Head {
    let mut tx = db.begin().unwrap();
    for (key, bytes) in records {
        tx.put(rk(*key), bytes).unwrap();
    }
    tx.commit().unwrap()
}

pub(super) fn get<C: Connector>(db: &Partition<C>, key: u128) -> Vec<u8> {
    db.begin().unwrap().get(rk(key)).unwrap()
}
