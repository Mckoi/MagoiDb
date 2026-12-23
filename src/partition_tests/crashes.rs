//! Members losing power or crashing while appending.

use std::time::Duration;

use super::support::{Session, cluster_setup, create, locate, propose};
use crate::model::named;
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
    create(&mut c, "db", named::KIND);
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
    create(&mut c, "db", named::KIND);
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

/// The only member of two partitions loses power just after a sync ends, with the
/// next in flight. Of two commits sent together, one to each partition, the first's
/// entry began a sync of 30 ms, and the second's entry was appended to the other log
/// during it. The first is answered when that sync ends; the second waits for the
/// next, which the power loss cuts short, taking the second entry with it. It was
/// reported to no client. With the cover rule broken, the end of the first sync
/// answered the second too, and the member then lost it.
#[test]
fn the_only_member_losing_power_just_after_a_sync_has_told_no_client_of_what_followed() {
    use crate::transport::Endpoint;
    use crate::transport::sim::Crash;
    use crate::wire::{decode_frame, encode_frame};

    let sync = Duration::from_millis(30);
    let sim = SimConfig {
        min_sync: sync,
        max_sync: sync,
        ..SimConfig::default()
    };
    let mut c = cluster_setup("crash_commit_after_sync", sim, 1, |_| {});
    create(&mut c, "first", named::KIND);
    create(&mut c, "second", named::KIND);
    let mut a = Session::new(&mut c, "first");
    a.commit(&[(1, b"one")]).unwrap();
    let mut b = Session::new(&mut c, "second");
    b.commit(&[(1, b"one")]).unwrap();
    // Both trees flushed first, so that the two commits leave together. The second is
    // sent by hand, so that the test does not wait for it.
    let first_root = propose(&mut a, &[(2, b"two")]);
    let second_root = propose(&mut b, &[(2, b"two")]);
    let commit_id = b.partitions.next_commit_id().unwrap();
    let probe = c.endpoint();
    let (partition_id, epoch, member) = locate(&probe, "second");
    let second = Message::Commit {
        partition_id,
        epoch,
        commit_id,
        base_index: b.head.index,
        base_root: b.head.root.map(|k| k.as_u128()),
        root: second_root.map(|k| k.as_u128()),
        group: 1,
        oldest: None,
    };
    const SECOND: u64 = 777;
    // A millisecond late, so that it arrives after the first.
    c.network
        .set_link_delay(probe.id(), member, Duration::from_millis(1));
    probe.send(member, encode_frame(SECOND, probe.id(), &second));
    c.network.crash_on(member, Crash::PowerLoss, |m| {
        matches!(m, Message::Ping { .. })
    });
    a.partitions
        .commit("first", a.head, first_root, a.written())
        .unwrap();
    // Answered as the first sync ended, with the second's sync in flight: a ping sent
    // now reaches the member during it.
    probe.send(
        member,
        encode_frame(1, probe.id(), &Message::Ping { token: 1 }),
    );
    c.network.run_for(Duration::from_secs(3));
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 1);
    let mut told = false;
    while let Some((_, frame)) = probe.recv(Duration::ZERO) {
        let frame = decode_frame(&frame).unwrap();
        told |= frame.request_id == SECOND && matches!(frame.message, Message::Committed { .. });
    }
    let first = Session::new(&mut c, "first");
    assert_eq!(first.read(2), b"two");
    let second = Session::new(&mut c, "second");
    assert_eq!(second.read(1), b"one");
    if told {
        assert_eq!(
            second.read(2),
            b"two",
            "the client was told it was committed"
        );
    }
}

/// Each member loses power in its next step once its log has moved entries out: the
/// moved entries are in its old file and the rest in its new log, all synced, so each
/// starts again with every entry it acknowledged, and every commit reads back.
#[test]
fn every_member_losing_power_just_after_a_move_keeps_every_commit() {
    use crate::partition::{log_file_name, read_log_file};
    use crate::transport::sim::Crash;
    let mut c = cluster_setup("crash_after_move", SimConfig::default(), 3, |_| {});
    create(&mut c, "db", named::KIND);
    let mut a = Session::new(&mut c, "db");
    let probe = c.endpoint();
    let (pid, _, _) = locate(&probe, "db");
    let start = |c: &crate::test_support::SimCluster, i: usize| {
        let path = c.partition_server_dir(i).join(log_file_name(pid));
        read_log_file(&path).map_or(0, |(log, _)| log.start.index)
    };
    let mut planned = [false; 3];
    let mut n = 0u128;
    while planned.iter().any(|p| !p) {
        n += 1;
        assert!(n < 100, "no move on every member");
        a.commit(&[(n, &n.to_le_bytes())]).unwrap();
        for (i, planned) in planned.iter_mut().enumerate() {
            if !*planned && start(&c, i) > 0 {
                *planned = true;
                c.network
                    .crash_on_step(partition_server_id(i), Crash::PowerLoss, |_| true);
            }
        }
    }
    c.network.run_for(Duration::from_secs(3));
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 3);
    let b = Session::new(&mut c, "db");
    for k in 1..=n {
        assert_eq!(b.read(k), k.to_le_bytes(), "record {k} of {n}");
    }
}
