//! Tests of the partition client, with the lookup service and the primaries played
//! by the test.

use std::sync::{Arc, Mutex};

use super::*;
use crate::transport::sim::{SimConfig, SimEndpoint, SimNetwork};

/// The report of a client that works for the partition's group and wrote no block.
const WRITTEN: Written = Written {
    group: 1,
    oldest: None,
};

/// The next frame at `endpoint`: its sender, request id and message.
fn next(endpoint: &SimEndpoint) -> (NodeId, u64, Message) {
    let (_, frame) = endpoint.recv(Duration::from_secs(10)).expect("a frame");
    let frame = decode_frame(&frame).unwrap();
    (frame.from, frame.request_id, frame.message)
}

fn reply(from: &SimEndpoint, to: NodeId, request_id: u64, message: &Message) {
    from.send(to, encode_frame(request_id, from.id(), message));
}

fn located(primary: NodeId, epoch: u64) -> Message {
    Message::PartitionLocated {
        partition_id: 1,
        kind: "head-only".to_string(),
        caps: TreeCaps {
            max_leaf_size: 64,
            max_branch_entries: 8,
            max_root_entries: 8,
        },
        epoch,
        primary: Some(primary),
        members: vec![NodeId(500), NodeId(501)],
        group: 1,
    }
}

/// `resume` asks P0, which stays silent, then P1, the new primary, which adds the
/// commit. P0's rejection, sent before it was replaced, arrives late and first. It
/// is not taken: the answer is P1's.
#[test]
fn resume_takes_only_the_answers_of_the_primary_it_asks_now() {
    let network = SimNetwork::new(SimConfig::default());
    let lookup = network.endpoint(NodeId::LOOKUP);
    let old = network.endpoint(NodeId(500));
    let new = network.endpoint(NodeId(501));
    let config = PartitionClientConfig {
        request_timeout: Duration::from_millis(100),
        commit_timeout: Duration::from_secs(5),
    };
    let pending = PendingCommit {
        name: "db".to_string(),
        commit_id: (1 << 32) | 1,
        proposed: Box::new(Proposed {
            base: Head {
                index: 1,
                root: None,
            },
            root: Some(BlockKey::from_u128(5)),
            written: WRITTEN,
        }),
    };
    let answer = Arc::new(Mutex::new(None));
    let out = answer.clone();
    network.start_thread(move |a, _| {
        let mut client = PartitionClient::new(a, NodeId::LOOKUP, config);
        *out.lock().unwrap() = Some(client.resume(pending));
    });
    // Located at P0, which gets the commit twice and says nothing.
    let (client, request, _) = next(&lookup);
    reply(&lookup, client, request, &located(old.id(), 1));
    let (_, first, _) = next(&old);
    next(&old);
    // Located again, at P1.
    let (_, request, _) = next(&lookup);
    reply(&lookup, client, request, &located(new.id(), 2));
    let (_, to_new, message) = next(&new);
    assert!(matches!(message, Message::Commit { epoch: 2, .. }));
    // P0's rejection arrives, then P1's answer.
    let rejected = Message::CommitRejected {
        reason: CommitRejection::BaseTooOld,
        head_index: 1,
        head_root: None,
    };
    reply(&old, client, first, &rejected);
    network.run_for(Duration::from_millis(20));
    let committed = Message::Committed {
        index: 2,
        root: Some(5),
    };
    reply(&new, client, to_new, &committed);
    network.run_for(Duration::from_millis(50));
    assert_eq!(
        *answer.lock().unwrap(),
        Some(Ok(Head {
            index: 2,
            root: Some(BlockKey::from_u128(5))
        }))
    );
    network.shutdown();
}

fn quick() -> PartitionClientConfig {
    PartitionClientConfig {
        request_timeout: Duration::from_millis(100),
        commit_timeout: Duration::from_secs(5),
    }
}

/// Starts a client on a hosted thread that registers and makes two commits to
/// "db", each on the last's head, and returns where their answers will be.
fn two_commits(network: &SimNetwork) -> Arc<Mutex<Vec<Result<Head, CommitError>>>> {
    let answers = Arc::new(Mutex::new(Vec::new()));
    let out = answers.clone();
    network.start_thread(move |a, _| {
        let mut client = PartitionClient::new(a, NodeId::LOOKUP, quick());
        let first = client.commit("db", Head::EMPTY, Some(BlockKey::from_u128(5)), WRITTEN);
        let base = first.clone().unwrap_or(Head::EMPTY);
        out.lock().unwrap().push(first);
        let second = client.commit("db", base, Some(BlockKey::from_u128(6)), WRITTEN);
        out.lock().unwrap().push(second);
    });
    answers
}

/// Answers the client's registration, then its `LocatePartition` with `primary`,
/// and returns the client's address.
fn register_and_locate(lookup: &SimEndpoint, primary: NodeId) -> NodeId {
    let (client, request, message) = next(lookup);
    assert_eq!(message, Message::RegisterClient);
    reply(
        lookup,
        client,
        request,
        &Message::ClientRegistered { client_id: 1 },
    );
    let (_, request, message) = next(lookup);
    assert!(
        matches!(message, Message::LocatePartition { .. }),
        "{message:?}"
    );
    reply(lookup, client, request, &located(primary, 1));
    client
}

/// Answers the next `Commit` at `primary` as added at `index`.
fn commit_at(primary: &SimEndpoint, client: NodeId, epoch: u64, index: u64) {
    let (_, request, message) = next(primary);
    let Message::Commit {
        epoch: sent_epoch,
        root,
        ..
    } = message
    else {
        panic!("{message:?}");
    };
    assert_eq!(sent_epoch, epoch);
    reply(
        primary,
        client,
        request,
        &Message::Committed { index, root },
    );
}

fn finish(network: &SimNetwork, answers: &Mutex<Vec<Result<Head, CommitError>>>) {
    for _ in 0..100 {
        if answers.lock().unwrap().len() == 2 {
            return;
        }
        network.run_for(Duration::from_millis(10));
    }
    panic!("the commits did not finish: {:?}", answers.lock().unwrap());
}

/// The first commit locates the partition. The second goes straight to the primary
/// the first found, and the lookup service hears nothing more.
#[test]
fn a_commit_starts_from_where_the_partition_was_last_located() {
    let network = SimNetwork::new(SimConfig::default());
    let lookup = network.endpoint(NodeId::LOOKUP);
    let primary = network.endpoint(NodeId(500));
    let answers = two_commits(&network);
    let client = register_and_locate(&lookup, primary.id());
    commit_at(&primary, client, 1, 2);
    commit_at(&primary, client, 1, 3);
    finish(&network, &answers);
    let answers = answers.lock().unwrap();
    assert!(
        matches!(answers[1], Ok(Head { index: 3, .. })),
        "{answers:?}"
    );
    assert!(lookup.recv(Duration::from_millis(500)).is_none());
    network.shutdown();
}

/// The primary in the cache has stopped. The commit asks it once, and after one
/// silent window locates the partition again and is added by the new primary.
#[test]
fn a_silent_primary_from_the_cache_is_given_up_after_one_window() {
    let network = SimNetwork::new(SimConfig::default());
    let lookup = network.endpoint(NodeId::LOOKUP);
    let old = network.endpoint(NodeId(500));
    let new = network.endpoint(NodeId(501));
    let answers = two_commits(&network);
    let client = register_and_locate(&lookup, old.id());
    commit_at(&old, client, 1, 2);
    // The second commit reaches the old primary, which says nothing.
    let (_, _, message) = next(&old);
    assert!(matches!(message, Message::Commit { .. }), "{message:?}");
    let (_, request, message) = next(&lookup);
    assert!(
        matches!(message, Message::LocatePartition { .. }),
        "{message:?}"
    );
    reply(&lookup, client, request, &located(new.id(), 2));
    commit_at(&new, client, 2, 3);
    finish(&network, &answers);
    let answers = answers.lock().unwrap();
    assert!(
        matches!(answers[1], Ok(Head { index: 3, .. })),
        "{answers:?}"
    );
    // The old primary was asked once only.
    assert!(old.recv(Duration::from_millis(500)).is_none());
    network.shutdown();
}

/// The primary in the cache answers `Busy`. It is not silent, so the commit sends
/// to it again once the window ends, without asking the lookup service, and is
/// added there.
#[test]
fn a_cached_primary_that_answers_busy_is_kept() {
    let network = SimNetwork::new(SimConfig::default());
    let lookup = network.endpoint(NodeId::LOOKUP);
    let primary = network.endpoint(NodeId(500));
    let answers = two_commits(&network);
    let client = register_and_locate(&lookup, primary.id());
    commit_at(&primary, client, 1, 2);
    let (_, request, message) = next(&primary);
    assert!(matches!(message, Message::Commit { .. }), "{message:?}");
    let busy = Message::CommitRejected {
        reason: CommitRejection::Busy,
        head_index: 2,
        head_root: Some(5),
    };
    reply(&primary, client, request, &busy);
    commit_at(&primary, client, 1, 3);
    finish(&network, &answers);
    let answers = answers.lock().unwrap();
    assert!(
        matches!(answers[1], Ok(Head { index: 3, .. })),
        "{answers:?}"
    );
    assert!(lookup.recv(Duration::from_millis(500)).is_none());
    network.shutdown();
}

/// The lookup service's answer while the partition's epoch is being decided.
fn located_without_primary() -> Message {
    match located(NodeId(500), 1) {
        Message::PartitionLocated {
            partition_id,
            kind,
            caps,
            epoch,
            members,
            ..
        } => Message::PartitionLocated {
            partition_id,
            kind,
            caps,
            epoch,
            primary: None,
            members,
            group: 1,
        },
        _ => unreachable!(),
    }
}

/// While the partition has no primary, the client asks the lookup service again after
/// pauses of 10, 20 and 40 ms, then of half the `request_timeout` (50 ms here). A
/// primary found starts the pauses again from 10 ms: here, while it answers
/// `NotReady`, after which they grow again. Each frame takes 1 ms, so the gap between
/// two requests to the lookup service is the pause and 2 ms.
#[test]
fn the_pause_for_a_primary_grows_from_10_ms_to_half_the_request_timeout() {
    let network = SimNetwork::new(SimConfig::default());
    let lookup = network.endpoint(NodeId::LOOKUP);
    let primary = network.endpoint(NodeId(500));
    let answer = Arc::new(Mutex::new(None));
    let out = answer.clone();
    network.start_thread(move |a, _| {
        let mut client = PartitionClient::new(a, NodeId::LOOKUP, quick());
        *out.lock().unwrap() = Some(client.head("db"));
    });
    let mut asked = Vec::new();
    let mut client = NodeId(0);
    for _ in 0..7 {
        let (from, request, message) = next(&lookup);
        assert!(
            matches!(message, Message::LocatePartition { .. }),
            "{message:?}"
        );
        asked.push(network.now().0);
        client = from;
        reply(&lookup, client, request, &located_without_primary());
    }
    let gaps: Vec<u64> = asked.windows(2).map(|w| w[1] - w[0]).collect();
    assert_eq!(gaps, [12, 22, 42, 52, 52, 52]);

    let (_, request, message) = next(&lookup);
    assert!(matches!(message, Message::LocatePartition { .. }));
    reply(&lookup, client, request, &located(primary.id(), 1));
    // After `NotReady` the client asks the lookup service where the primary is, then
    // the primary: the gap is the pause and 4 ms.
    let mut asked = Vec::new();
    for i in 0..3 {
        if i > 0 {
            let (_, request, message) = next(&lookup);
            assert!(matches!(message, Message::LocatePartition { .. }));
            reply(&lookup, client, request, &located(primary.id(), 1));
        }
        let (_, request, message) = next(&primary);
        assert!(matches!(message, Message::GetHead { .. }), "{message:?}");
        asked.push(network.now().0);
        reply(&primary, client, request, &Message::NotReady);
    }
    let gaps: Vec<u64> = asked.windows(2).map(|w| w[1] - w[0]).collect();
    assert_eq!(gaps, [14, 24]);
    let (_, request, message) = next(&lookup);
    assert!(matches!(message, Message::LocatePartition { .. }));
    reply(&lookup, client, request, &located(primary.id(), 1));
    let (_, request, _) = next(&primary);
    let head = Message::Head {
        line: 0,
        cut: 0,
        index: 1,
        root: None,
        epoch: 1,
    };
    reply(&primary, client, request, &head);
    network.run_for(Duration::from_millis(10));
    assert_eq!(
        *answer.lock().unwrap(),
        Some(Ok(Head {
            index: 1,
            root: None
        }))
    );
    network.shutdown();
}

/// No primary ever comes: `commit_timeout` still ends the pauses, for a read of the
/// head (`Unavailable`) and for a commit (in doubt), and a pause is cut short at it.
#[test]
fn commit_timeout_ends_the_pauses_when_no_primary_comes() {
    let network = SimNetwork::new(SimConfig::default());
    let lookup = network.endpoint(NodeId::LOOKUP);
    let config = PartitionClientConfig {
        request_timeout: Duration::from_millis(100),
        commit_timeout: Duration::from_millis(1000),
    };
    let answers = Arc::new(Mutex::new(Vec::new()));
    let out = answers.clone();
    network.start_thread(move |a, _| {
        let mut client = PartitionClient::new(a, NodeId::LOOKUP, config);
        let started = client.endpoint.now();
        let head = client.head("db").map(|_| ());
        let read = client.endpoint.now().since(started);
        out.lock().unwrap().push((format!("{head:?}"), read));
        let started = client.endpoint.now();
        let commit = client.commit("db", Head::EMPTY, Some(BlockKey::from_u128(5)), WRITTEN);
        let committed = client.endpoint.now().since(started);
        let commit = match commit {
            Err(CommitError::InDoubt(_)) => "in doubt".to_string(),
            other => format!("{other:?}"),
        };
        out.lock().unwrap().push((commit, committed));
    });
    while answers.lock().unwrap().len() < 2 {
        let Some((_, frame)) = lookup.recv(Duration::from_millis(100)) else {
            continue;
        };
        let frame = decode_frame(&frame).unwrap();
        let answer = match frame.message {
            Message::RegisterClient => Message::ClientRegistered { client_id: 1 },
            Message::LocatePartition { .. } => located_without_primary(),
            other => panic!("{other:?}"),
        };
        reply(&lookup, frame.from, frame.request_id, &answer);
    }
    let answers = answers.lock().unwrap();
    assert_eq!(answers[0].0, "Err(Unavailable)");
    assert_eq!(answers[1].0, "in doubt");
    for (_, took) in answers.iter() {
        // The deadline, and at most the request in flight at it.
        assert!(
            *took >= Duration::from_millis(1000) && *took <= Duration::from_millis(1010),
            "{took:?}"
        );
    }
    network.shutdown();
}
