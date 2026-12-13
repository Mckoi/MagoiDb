//! Shared helpers: those of `test_support` the client API's tests use, under shorter
//! names, and whole-record writes and reads.

use std::time::Duration;

use crate::block_server::BlockServerConfig;
use crate::engine::*;
use crate::lookup::LookupConfig;
use crate::model;
use crate::partition::PartitionServerConfig;

pub(super) use crate::test_support::{
    PLAIN, client_caps as caps, client_cluster as cluster, client_cluster_with as cluster_with,
    client_partition as partition, client_settings as settings, rk,
};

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

/// Quick heartbeats and retries, and no syncing.
pub(super) fn quick() -> LocalConfig {
    let quick = Duration::from_millis(50);
    LocalConfig {
        lookup: LookupConfig {
            heartbeat_timeout: Duration::from_secs(2),
            retry_interval: quick,
            sync_journal: false,
            ..LookupConfig::default()
        },
        block_server: BlockServerConfig {
            sync_writes: false,
            heartbeat_interval: quick,
            retry_interval: quick,
            ..BlockServerConfig::default()
        },
        partition_server: PartitionServerConfig {
            heartbeat_interval: quick,
            retry_interval: quick,
            sync_log: false,
            worker_request_timeout: Duration::from_millis(500),
            ..PartitionServerConfig::default()
        },
        settings: Settings {
            block_client: ClientConfig {
                request_timeout: Duration::from_millis(500),
                ..ClientConfig::default()
            },
            partition_client: PartitionClientConfig {
                request_timeout: Duration::from_millis(500),
                commit_timeout: Duration::from_secs(20),
            },
            ..Settings::default()
        },
        registry: model::registry(),
        ..LocalConfig::default()
    }
}
