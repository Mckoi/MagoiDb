//! Groups: which one a new partition gets, and the pool of open blocks that each has.

use super::support::{call, config, register_partition_servers, register_servers, service};
use crate::lookup::*;
use crate::test_support::TempDir;
use crate::wire::TreeCaps;

fn grouped(dir: &Path, groups: u32) -> LookupService {
    let config = LookupConfig { groups, ..config() };
    LookupService::open(dir, config).unwrap()
}

/// Creates partition `name` and returns its group.
fn create(s: &mut LookupService, name: &str) -> u32 {
    let message = Message::CreatePartition {
        name: name.to_string(),
        kind: "head-only".to_string(),
        caps: TreeCaps::DEFAULT,
    };
    let created = call(s, message, 0);
    assert!(matches!(created, Some(Message::PartitionCreated { .. })));
    group_of(s, name)
}

fn group_of(s: &mut LookupService, name: &str) -> u32 {
    let name = name.to_string();
    match call(s, Message::LocatePartition { name }, 0) {
        Some(Message::PartitionLocated { group, .. }) => group,
        other => panic!("unexpected reply {other:?}"),
    }
}

fn next(s: &mut LookupService, group: u32, full: Option<u64>) -> Option<u64> {
    let message = Message::NextBlock {
        group,
        full,
        failed: None,
    };
    match call(s, message, 0) {
        Some(Message::BlockAssigned { block_id, .. }) => Some(block_id),
        Some(Message::NotFound) => None,
        other => panic!("unexpected reply {other:?}"),
    }
}

/// A new partition goes to the group with the fewest partitions, and keeps that group. A
/// later start with more groups or fewer moves no partition that is there already.
#[test]
fn a_partition_gets_the_group_with_the_fewest_and_keeps_it() {
    let dir = TempDir::new("groups_partitions");
    let servers = [501, 502, 503].map(NodeId);
    {
        let mut s = grouped(dir.path(), 2);
        register_partition_servers(&mut s, &servers, 0);
        let groups = ["a", "b", "c"].map(|name| create(&mut s, name));
        assert_eq!(groups, [1, 2, 1]);
    }
    {
        let mut s = grouped(dir.path(), 3);
        register_partition_servers(&mut s, &servers, 0);
        let groups = ["d", "e", "f"].map(|name| create(&mut s, name));
        assert_eq!(groups, [3, 2, 3]);
    }
    let mut s = grouped(dir.path(), 1);
    register_servers(&mut s, [1, 2, 3], 0);
    register_partition_servers(&mut s, &servers, 0);
    assert_eq!(create(&mut s, "g"), 1);
    let groups = ["a", "b", "c", "d", "e", "f"].map(|name| group_of(&mut s, name));
    assert_eq!(groups, [1, 2, 1, 3, 2, 3]);
    // A group that a partition has still gets blocks. A group that none has does not.
    assert!(next(&mut s, 3, None).is_some());
    assert_eq!(next(&mut s, 4, None), None);
    assert!(s.pool(4).is_empty());
}

/// Each group has open blocks of its own, and so has `NO_GROUP`. A full block leaves its own
/// pool, even if the client that reports it asks for a block of another group.
#[test]
fn each_group_has_open_blocks_of_its_own() {
    let dir = TempDir::new("groups_pools");
    let mut s = grouped(dir.path(), 2);
    register_servers(&mut s, [1, 2, 3], 0);
    let size = s.config.open_pool_size;
    let mut handed: BTreeMap<u32, BTreeSet<u64>> = BTreeMap::new();
    for _ in 0..2 * size {
        for group in [NO_GROUP, 1, 2] {
            let block = next(&mut s, group, None).unwrap();
            handed.entry(group).or_default().insert(block);
        }
    }
    let all: BTreeSet<u64> = handed.values().flatten().copied().collect();
    assert_eq!(all.len(), 3 * size, "{handed:?}");
    for (&group, blocks) in &handed {
        assert_eq!(s.pool(group).len(), size);
        assert!(s.pool(group).iter().all(|b| blocks.contains(b)));
    }

    let full = s.pool(1)[0];
    let (two, none) = (s.pool(2).to_vec(), s.pool(NO_GROUP).to_vec());
    next(&mut s, 2, Some(full)).unwrap();
    assert_eq!(s.blocks[&full].state, BlockState::Sealing);
    assert_eq!(s.pool(1).len(), size - 1);
    assert_eq!((s.pool(2), s.pool(NO_GROUP)), (&two[..], &none[..]));

    // A restart gives each block back to its own pool.
    let pools = [NO_GROUP, 1, 2].map(|group| s.pool(group).to_vec());
    let times: Vec<_> = (s.blocks.values().map(|b| (b.created, b.closed))).collect();
    drop(s);
    let s = grouped(dir.path(), 2);
    assert_eq!([NO_GROUP, 1, 2].map(|group| s.pool(group).to_vec()), pools);
    let again: Vec<_> = (s.blocks.values().map(|b| (b.created, b.closed))).collect();
    assert_eq!(again, times);
}

#[test]
fn a_system_has_one_group_at_the_least() {
    let dir = TempDir::new("groups_none");
    let config = LookupConfig {
        groups: 0,
        ..config()
    };
    assert!(LookupService::open(dir.path(), config).is_err());
    let mut s = service(dir.path());
    register_servers(&mut s, [1, 2, 3], 0);
    assert!(next(&mut s, 1, None).is_some());
    assert_eq!(next(&mut s, 2, None), None);
}
