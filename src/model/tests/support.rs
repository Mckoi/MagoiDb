//! Shared helpers: those of `test_support` the model's tests use, under the short
//! names the client API's tests use, and whole-record writes and reads through the
//! reference model's handle.

use crate::engine::{Connector, Head, Partition};
use crate::model::Entry;
use crate::model::named::{self, Op};

pub(super) use crate::test_support::{
    PLAIN, client_caps as caps, client_cluster as cluster, client_partition as partition,
    client_settings as settings, rk,
};

/// Commits `records` as whole records in one transaction of the reference model.
pub(super) fn put_all<C: Connector>(db: &Partition<C>, records: &[(u128, &[u8])]) -> Head {
    let mut tx = named::begin(db).unwrap();
    for (key, bytes) in records {
        tx.put(rk(*key), bytes).unwrap();
    }
    tx.commit().unwrap()
}

/// Record `key` at the head.
pub(super) fn get<C: Connector>(db: &Partition<C>, key: u128) -> Vec<u8> {
    named::view(db).unwrap().get(rk(key)).unwrap()
}

/// The entries of a stored log.
pub(super) fn decode_log(bytes: &[u8]) -> Vec<Op> {
    let mut ops = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        ops.push(Op::decode(&bytes[at + 4..at + 4 + len]).unwrap());
        at += 4 + len;
    }
    ops
}
