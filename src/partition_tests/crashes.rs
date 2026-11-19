//! Members losing power or crashing while appending.

use std::time::Duration;

use super::support::{Session, cluster_setup, create, locate};
use crate::partition::merge;
use crate::test_support::partition_server_id;
use crate::transport::sim::SimConfig;
use crate::wire::Message;

/// The only member of a partition loses power in the step that appends a commit's
/// entry, which for one member also commits it. With nothing synced, it has told the
/// client nothing: the client sends the commit again, and once a new epoch has started
/// it is added. With the hold rule broken, the client was told the commit was added,
/// and it is gone.
#[test]
fn a_member_losing_power_while_appending_has_told_no_client() {
    use crate::transport::sim::Crash;
    let mut c = cluster_setup("crash_commit_one_member", SimConfig::default(), 1, |_| {});
    create(&mut c, "db", merge::RECORDS);
    let mut a = Session::new(&mut c, "db");
    a.commit(&[(1, b"one")]).unwrap();
    let member = c.partition_servers[0];
    c.network.crash_on(member, Crash::PowerLoss, |m| {
        matches!(m, Message::Verdict { .. })
    });
    let head = a.commit(&[(2, b"two")]).unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 1);
    let b = Session::new(&mut c, "db");
    assert!(b.head.index >= head.index, "{:?} {head:?}", b.head);
    assert_eq!(b.read(1), b"one");
    assert_eq!(b.read(2), b"two");
}

/// A replica crashes in the step that appends an entry, keeping the unsynced tail,
/// while the other replica is stopped, so the commit needs its acknowledgement. Started
/// again, it answers the primary's resent `Append` from its log, writing nothing, and
/// the commit is added. Then the primary stops, and the replica loses power in the
/// step of its vote for the next primary. Its log was synced when it was opened, so
/// it still holds the entry, and the new primary has it. With the sync at open
/// skipped, the power loss takes the entry from the replica, and no member that can
/// be chosen holds it.
#[test]
fn a_replica_restarted_with_an_unsynced_tail_keeps_the_entries_it_then_acknowledges() {
    use crate::transport::sim::Crash;
    let mut c = cluster_setup("crash_replica_open", SimConfig::default(), 3, |_| {});
    create(&mut c, "db", merge::RECORDS);
    let mut a = Session::new(&mut c, "db");
    a.commit(&[(1, b"one")]).unwrap();
    let probe = c.endpoint();
    let (_, _, primary) = locate(&probe, "db");
    let p = (0..3).find(|&i| partition_server_id(i) == primary).unwrap();
    let replicas: Vec<usize> = (0..3).filter(|&i| i != p).collect();
    let (r, other) = (replicas[0], replicas[1]);

    c.stop_partition_server(other);
    c.network
        .crash_on(partition_server_id(r), Crash::Process, |m| {
            matches!(m, Message::Append { .. })
        });
    a.commit(&[(2, b"two")]).unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().process_crashes, 1);

    // Nothing is left to repair the replica: the primary stops before it loses power.
    c.stop_partition_server(p);
    c.network
        .crash_on(partition_server_id(r), Crash::PowerLoss, |m| {
            matches!(m, Message::Promise { .. })
        });
    c.start_partition_server(other);
    c.network.run_for(Duration::from_secs(3));
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 1);
    let b = Session::new(&mut c, "db");
    assert_eq!(b.read(1), b"one");
    assert_eq!(b.read(2), b"two");
}
