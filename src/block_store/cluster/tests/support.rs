//! Shared helpers: a simulated cluster and client configs.

use crate::block_store::cluster::*;
use crate::test_support::{SimCluster, sim_client_config, sim_lookup_config, tiny_server_config};
use crate::transport::sim::SimConfig;

/// Keys a client returned, with the bytes written under each.
pub(super) type Written = Vec<(BlockKey, Vec<u8>)>;

pub(super) fn cluster(name: &str, sim: SimConfig) -> SimCluster {
    SimCluster::new(name, sim, 3, tiny_server_config(), sim_lookup_config())
}

pub(super) fn uncached() -> ClientConfig {
    ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    }
}
