//! Partitions of several groups on one system. A group is a set of partitions that share
//! block files, and a partition may use blocks of its own group alone.

use std::collections::BTreeMap;

use super::support::{PLAIN, get, partition, rk, settings};
use crate::engine::*;
use crate::lookup::{LookupConfig, LookupService};
use crate::model::named;
use crate::test_support::{SimCluster, sim_lookup_config, tiny_server_config};
use crate::transport::sim::SimConfig;
use crate::wire::AllocId;

/// One client set serves partitions of two groups in turn. It makes commits, uploads and
/// commits that a worker merges. Every root in a partition's log is in a block of the
/// partition's group, whether the client or the worker wrote it.
#[test]
fn a_client_set_lent_to_each_group_in_turn_keeps_them_apart() {
    let lookup = LookupConfig {
        groups: 2,
        ..sim_lookup_config()
    };
    let name = "magoi_groups";
    let mut c = SimCluster::new(name, SimConfig::default(), 3, tiny_server_config(), lookup);
    c.add_partition_servers(3);
    let engine = c.engine(Settings {
        max_idle_sets: 1,
        ..settings()
    });
    let kinds = [named::KIND, named::KIND, PLAIN, PLAIN];
    let dbs = [0, 1, 2, 3].map(|n| partition(&engine, &format!("db {n}"), kinds[n]));
    let groups = dbs.each_ref().map(|db| db.info.group);
    assert_eq!(groups, [1, 2, 1, 2]);

    for round in 0..4u8 {
        for (n, db) in dbs.iter().enumerate() {
            let bytes = vec![round * 10 + n as u8; 60];
            if kinds[n] == PLAIN {
                let mut upload = db.upload();
                upload.append(&bytes).unwrap();
                let uploaded = upload.finish().unwrap();
                for key in [1, 2] {
                    let mut tx = db.begin().unwrap();
                    tx.adopt(rk(key), &uploaded).unwrap();
                    tx.commit().unwrap();
                }
                continue;
            }
            // Two transactions on one base, so that the second is merged.
            let mut first = named::begin(db).unwrap();
            let mut second = named::begin(db).unwrap();
            first.put(rk(1), &bytes).unwrap();
            second.put(rk(2), &bytes).unwrap();
            let head = first.commit().unwrap();
            let merged = second.commit().unwrap();
            assert_eq!(merged.index, head.index + 1);
        }
    }
    let mut roots = Vec::new();
    for (n, db) in dbs.iter().enumerate() {
        for key in [1, 2] {
            assert_eq!(get(db, key), vec![30 + n as u8; 60]);
        }
        for index in 1..=db.head().unwrap().index {
            let root = db.view_at(index).unwrap().head().root;
            roots.extend(root.map(|root| (groups[n], root)));
        }
    }
    assert_eq!(roots.len(), 4 * 2 * 4);

    c.stop_all();
    let journal = LookupService::read_only(&c.dir().join("lookup")).unwrap();
    let group_of: BTreeMap<u64, u32> = (journal.block_summaries().iter())
        .map(|b| (b.block_id, b.group))
        .collect();
    for (group, root) in roots {
        let block_id = AllocId::from_u128(root.as_u128()).block_id;
        assert_eq!(group_of[&block_id], group, "block {block_id}");
    }
}
