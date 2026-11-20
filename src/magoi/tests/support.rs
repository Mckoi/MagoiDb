//! Shared helpers: those of `test_support` the client API's tests use, under shorter
//! names, and whole-record writes and reads.

use crate::magoi::*;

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
