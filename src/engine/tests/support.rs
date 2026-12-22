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

/// `config` with every service syncing its files, and the default request timeouts in
/// place of [`quick`]'s: on a busy disk one sync can outlast three of those, and the
/// request that waits for it then fails `Unavailable`.
pub(super) fn synced(mut config: LocalConfig) -> LocalConfig {
    config.lookup.sync_journal = true;
    config.block_server.sync_writes = true;
    config.partition_server.sync_log = true;
    let defaults = LocalConfig::default();
    config.partition_server.worker_request_timeout =
        defaults.partition_server.worker_request_timeout;
    config.settings.block_client.request_timeout = defaults.settings.block_client.request_timeout;
    config.settings.partition_client.request_timeout =
        defaults.settings.partition_client.request_timeout;
    config
}
