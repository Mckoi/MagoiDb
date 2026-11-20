//! Partition servers: a worker cut off from the block servers, primaries spread
//! over the same members, and several partitions on one server.

use std::time::Duration;

use super::support::{Session, cluster, create, locate, propose, raw_commit};
use crate::lookup::LookupConfig;
use crate::model::named;
use crate::partition::CommitRejection;
use crate::test_support::{SimCluster, ask, sim_lookup_config, tiny_server_config};
use crate::transport::sim::SimConfig;
use crate::wire::{Message, NodeId};

#[test]
fn a_worker_that_cannot_reach_the_block_servers() {
    let mut c = cluster("worker_unavailable", 1);
    create(&mut c, "db", named::KIND);
    let probe = c.endpoint();
    let (pid, epoch, primary) = locate(&probe, "db");
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    a.commit(&[(1, b"a")]).unwrap();
    // B's proposal needs merging, and the worker must read it.
    let root = propose(&mut b, &[(2, b"b")]);
    for i in 0..3 {
        c.stop_server(i);
    }
    let commit = raw_commit((pid, epoch), 1, b.head, root);
    let reply = ask(&probe, primary, commit.clone());
    assert!(
        matches!(
            reply,
            Message::CommitRejected {
                reason: CommitRejection::Unavailable,
                ..
            }
        ),
        "{reply:?}"
    );
    for i in 0..3 {
        c.start_server(i);
    }
    c.network.run_for(Duration::from_secs(1));
    let reply = ask(&probe, primary, commit);
    assert!(matches!(reply, Message::Committed { .. }), "{reply:?}");
}

/// Three partitions held by the same three servers, all created with empty logs,
/// each get a different primary: between members whose logs are as advanced, the one
/// that is primary for the fewest partitions is chosen.
#[test]
fn partitions_held_by_the_same_servers_spread_their_primaries() {
    let mut c = cluster("partition_spread", 3);
    let names = ["a", "b", "c"];
    for name in names {
        create(&mut c, name, "head-only");
    }
    c.network.run_for(Duration::from_secs(1));
    let probe = c.endpoint();
    let primaries: std::collections::BTreeSet<NodeId> =
        names.iter().map(|name| locate(&probe, name).2).collect();
    assert_eq!(primaries.len(), 3, "{primaries:?}");
}

/// A partition server holds several partitions, primary for some and a replica for
/// others, each with its own worker. Stopping one that is primary for one partition
/// and a replica for the other leaves both committing.
#[test]
fn a_server_holds_several_partitions() {
    let lookup = LookupConfig {
        partition_replication: 3,
        ..sim_lookup_config()
    };
    let mut c = SimCluster::new(
        "several_partitions",
        SimConfig::default(),
        3,
        tiny_server_config(),
        lookup,
    );
    c.add_partition_servers(4);
    create(&mut c, "a", "head-only");
    create(&mut c, "b", named::KIND);
    let probe = c.endpoint();
    let members = |name: &str| match ask(
        &probe,
        NodeId::LOOKUP,
        Message::LocatePartition {
            name: name.to_string(),
        },
    ) {
        Message::PartitionLocated {
            primary, members, ..
        } => (primary.unwrap(), members),
        other => panic!("unexpected reply {other:?}"),
    };
    let (a_primary, a_members) = members("a");
    let (b_primary, b_members) = members("b");
    assert_ne!(a_primary, b_primary);
    // The primary of b is a replica of a.
    assert!(a_members.contains(&b_primary), "{a_members:?} {b_primary}");
    assert_ne!(a_members, b_members);

    let mut a = Session::new(&mut c, "a");
    let mut b = Session::new(&mut c, "b");
    let mut b2 = Session::new(&mut c, "b");
    for n in 0..3u8 {
        a.commit(&[(1, &[n + 1; 4])]).unwrap();
        b.commit(&[(1, &[n + 1; 4])]).unwrap();
        // A merge on b while a commits: the right worker answers each.
        b2.commit(&[(2, &[n + 9; 4])]).unwrap();
    }
    let i = c
        .partition_servers
        .iter()
        .position(|&s| s == b_primary)
        .unwrap();
    c.stop_partition_server(i);
    for n in 3..6u8 {
        a.commit(&[(1, &[n + 1; 4])]).unwrap();
        b.commit(&[(1, &[n + 1; 4])]).unwrap();
    }
    assert_eq!(members("a").0, a_primary);
    assert_ne!(members("b").0, b_primary);
    a.refresh();
    b.refresh();
    assert_eq!(a.read(1), [6; 4]);
    assert_eq!(b.read(1), [6; 4]);
    assert_eq!(b.read(2), [11; 4]);
}
