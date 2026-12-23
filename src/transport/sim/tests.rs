//! Tests of the simulated network itself.

use super::*;
use crate::service::tests::Echo;
use crate::wire::{Message, decode_frame};

/// Sends `n` pings, resending each until its pong arrives, and returns the time
/// taken and how many stale replies arrived.
fn ping_until_answered(network: &SimNetwork, n: u64) -> (Time, u64) {
    let client = network.endpoint(NodeId(2));
    let mut stale = 0;
    for token in 0..n {
        'resend: loop {
            client.send(
                NodeId(1),
                encode_frame(token, client.id(), &Message::Ping { token }),
            );
            while let Some((_, frame)) = client.recv(Duration::from_millis(40)) {
                let frame = decode_frame(&frame).unwrap();
                if frame.request_id == token {
                    assert_eq!(frame.message, Message::Pong { token });
                    break 'resend;
                }
                stale += 1;
            }
        }
    }
    (network.now(), stale)
}

/// Answers pings after the sync point, and fails the sync after a ping of 0.
#[derive(Default)]
struct FailingSync {
    fail: bool,
}

impl Service for FailingSync {
    fn handle(&mut self, envelope: crate::service::Envelope, _now: Time, out: &mut Outbox) {
        if let Message::Ping { token } = envelope.message {
            self.fail |= token == 0;
            out.reply(&envelope, Message::Pong { token });
        }
    }

    fn tick(&mut self, _now: Time, _out: &mut Outbox) {}

    fn sync(&mut self) -> std::io::Result<()> {
        if std::mem::take(&mut self.fail) {
            return Err(std::io::Error::other("the disk is gone"));
        }
        Ok(())
    }
}

/// A step's held messages leave after its sync. If the sync fails, none leaves, and
/// the service stops, as the runner stops it.
/// The time `ms` after a simulated network starts.
fn at(ms: u64) -> Time {
    Time(START.0 + ms)
}

#[test]
fn a_failed_sync_sends_nothing_held_and_stops_the_service() {
    let network = SimNetwork::new(SimConfig::default());
    network.add_service(NodeId(1), FailingSync::default(), Duration::from_millis(10));
    let client = network.endpoint(NodeId(2));
    let ping = |token| {
        client.send(
            NodeId(1),
            encode_frame(token, client.id(), &Message::Ping { token }),
        );
        client
            .recv(Duration::from_millis(100))
            .map(|(_, frame)| decode_frame(&frame).unwrap().message)
    };
    assert_eq!(ping(1), Some(Message::Pong { token: 1 }));
    assert_eq!(ping(0), None);
    assert_eq!(ping(2), None);
    assert!(!network.stop(NodeId(1)));
}

/// Syncs through a job, as a service that has moved does: a ping appends, and the
/// job of the sync after a ping of 0 fails.
#[derive(Default)]
struct JobSync {
    appended: bool,
    fail: bool,
}

impl Service for JobSync {
    fn handle(&mut self, envelope: crate::service::Envelope, _now: Time, out: &mut Outbox) {
        if let Message::Ping { token } = envelope.message {
            // From 1000, a ping appends nothing.
            self.appended |= token < 1000;
            self.fail |= token == 0;
            out.reply(&envelope, Message::Pong { token });
        }
    }

    fn tick(&mut self, _now: Time, _out: &mut Outbox) {}

    fn unsynced(&self) -> bool {
        self.appended
    }

    fn begin_sync(&mut self) -> std::io::Result<Option<crate::service::SyncJob>> {
        if !std::mem::take(&mut self.appended) {
            return Ok(None);
        }
        let fail = std::mem::take(&mut self.fail);
        Ok(Some(crate::service::SyncJob::call(move || {
            let result = match fail {
                true => Err(std::io::Error::other("the disk is gone")),
                false => Ok(()),
            };
            crate::service::SyncDone::new(vec![(1, result)])
        })))
    }

    fn sync(&mut self) -> std::io::Result<()> {
        crate::service::sync_inline(self)
    }
}

/// A sync through a job ends in the step that began it and releases the step's held
/// messages. If its job fails, none leaves, and the service stops.
#[test]
fn a_sync_through_a_job_ends_in_its_step_and_a_failed_one_stops_the_service() {
    let network = SimNetwork::new(SimConfig::default());
    network.add_service(NodeId(1), JobSync::default(), Duration::from_millis(10));
    let client = network.endpoint(NodeId(2));
    let ping = |token| {
        client.send(
            NodeId(1),
            encode_frame(token, client.id(), &Message::Ping { token }),
        );
        client
            .recv(Duration::from_millis(100))
            .map(|(_, frame)| decode_frame(&frame).unwrap().message)
    };
    assert_eq!(ping(1), Some(Message::Pong { token: 1 }));
    // Each round trip is two 1 ms hops: the sync took no simulated time.
    assert_eq!(network.now(), at(2));
    assert_eq!(ping(0), None);
    assert_eq!(ping(2), None);
    assert!(!network.stop(NodeId(1)));
}

/// A network like the default one, whose syncs each take `ms` of simulated time.
fn timed_syncs(ms: u64) -> SimConfig {
    SimConfig {
        min_sync: Duration::from_millis(ms),
        max_sync: Duration::from_millis(ms),
        ..SimConfig::default()
    }
}

/// Sends a ping of each token from `client` to node 1.
fn send_pings(client: &SimEndpoint, tokens: &[u64]) {
    for &token in tokens {
        client.send(
            NodeId(1),
            encode_frame(token, client.id(), &Message::Ping { token }),
        );
    }
}

/// The token of the next pong `client` gets within `ms`, and when it arrived.
fn next_pong(network: &SimNetwork, client: &SimEndpoint, ms: u64) -> Option<(u64, Time)> {
    let (_, frame) = client.recv(Duration::from_millis(ms))?;
    match decode_frame(&frame).unwrap().message {
        Message::Pong { token } => Some((token, network.now())),
        other => panic!("unexpected {other:?}"),
    }
}

/// With syncs that take time, a sync's held messages leave when it ends, and a frame
/// handled meanwhile waits for the next sync, which begins as the first ends. With
/// nothing appended since the sync in flight began, one waits only for that sync.
#[test]
fn a_sync_that_takes_time_holds_its_messages_until_it_ends() {
    let network = SimNetwork::new(timed_syncs(10));
    network.add_service(NodeId(1), JobSync::default(), Duration::from_millis(10));
    let client = network.endpoint(NodeId(2));
    // Both arrive at 1 ms. The first one's sync runs from 1 to 11 ms; the second is
    // handled during it and its sync runs from 11 to 21 ms. Each pong takes 1 ms.
    send_pings(&client, &[1, 2]);
    assert_eq!(next_pong(&network, &client, 100), Some((1, at(12))));
    assert_eq!(next_pong(&network, &client, 100), Some((2, at(22))));
    // Its sync runs from 23 to 33 ms. Sent at 25 ms, 1004 appends nothing, and is
    // handled with nothing appended since that sync began, so leaves as it ends.
    send_pings(&client, &[3]);
    assert_eq!(next_pong(&network, &client, 3), None);
    send_pings(&client, &[1004]);
    assert_eq!(next_pong(&network, &client, 100), Some((3, at(34))));
    assert_eq!(next_pong(&network, &client, 100), Some((1004, at(34))));
}

/// A failed sync that took time drops the held messages it covers, and those of the
/// frames handled during it too, and stops the service.
#[test]
fn a_failed_sync_that_takes_time_drops_what_was_handled_during_it() {
    let network = SimNetwork::new(timed_syncs(10));
    network.add_service(NodeId(1), JobSync::default(), Duration::from_millis(10));
    let client = network.endpoint(NodeId(2));
    send_pings(&client, &[1]);
    assert_eq!(next_pong(&network, &client, 100), Some((1, at(12))));
    // The sync after 0 fails, from 13 to 23 ms. Sent at 15 ms, 1005 appends nothing and
    // waits for that sync alone, as 1004 does above; 5 waits for the next.
    send_pings(&client, &[0]);
    assert_eq!(next_pong(&network, &client, 3), None);
    send_pings(&client, &[1005, 5]);
    assert_eq!(next_pong(&network, &client, 100), None);
    assert!(!network.stop(NodeId(1)));
}

/// Syncs whose lengths are drawn from the seed still give the same run for the same
/// seed, on a faulty network.
#[test]
fn the_same_seed_gives_the_same_run_with_syncs_that_take_time() {
    let trace = |seed| {
        let network = SimNetwork::new(SimConfig {
            min_sync: Duration::ZERO,
            max_sync: Duration::from_millis(8),
            ..SimConfig::faulty(seed)
        });
        network.add_service(NodeId(1), JobSync::default(), Duration::from_millis(10));
        let client = network.endpoint(NodeId(2));
        send_pings(&client, &(1..=40).collect::<Vec<_>>());
        let mut pongs = Vec::new();
        while let Some(pong) = next_pong(&network, &client, 50) {
            pongs.push(pong);
        }
        (pongs, network.stats())
    };
    let (pongs, stats) = trace(11);
    assert!(pongs.len() > 30, "{pongs:?}");
    assert_eq!(trace(11), (pongs, stats));
}

#[test]
fn a_reliable_network_answers_every_ping_once() {
    let network = SimNetwork::new(SimConfig::default());
    network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
    let (now, stale) = ping_until_answered(&network, 50);
    assert_eq!(stale, 0);
    // Each round trip takes two 1 ms hops.
    assert_eq!(now, at(100));
    assert_eq!(network.stats().dropped, 0);
    assert_eq!(network.stats().delivered, 100);
}

#[test]
fn a_faulty_network_still_gets_every_ping_answered() {
    let network = SimNetwork::new(SimConfig::faulty(7));
    network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
    ping_until_answered(&network, 300);
    let stats = network.stats();
    assert!(stats.dropped > 0, "{stats:?}");
    assert!(stats.duplicated > 0, "{stats:?}");
}

#[test]
fn the_same_seed_gives_the_same_run() {
    let run = |seed| {
        let network = SimNetwork::new(SimConfig::faulty(seed));
        network.add_service(NodeId(1), Echo::default(), Duration::from_millis(3));
        let result = ping_until_answered(&network, 100);
        (result, network.stats())
    };
    assert_eq!(run(11), run(11));
    assert_ne!(run(11), run(12));
}

/// Runs recorded before hosted threads existed. A network with no hosted thread
/// must keep running exactly as it did, frame for frame, so that seeds keep their
/// meaning.
#[test]
fn runs_match_the_recorded_baseline() {
    let run = |seed| {
        let network = SimNetwork::new(SimConfig::faulty(seed));
        network.add_service(NodeId(1), Echo::default(), Duration::from_millis(3));
        let (now, stale) = ping_until_answered(&network, 100);
        let s = network.stats();
        (
            now.0 - START.0,
            stale,
            s.sent,
            s.dropped,
            s.duplicated,
            s.delivered,
        )
    };
    assert_eq!(run(11), (965, 11, 213, 7, 11, 217));
    assert_eq!(run(12), (763, 4, 204, 2, 4, 206));
}

#[test]
fn a_stopped_service_answers_nothing() {
    let network = SimNetwork::new(SimConfig::default());
    network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
    assert!(network.stop(NodeId(1)));
    let client = network.endpoint(NodeId(2));
    client.send(
        NodeId(1),
        encode_frame(0, client.id(), &Message::Ping { token: 0 }),
    );
    assert_eq!(client.recv(Duration::from_millis(50)), None);
    assert_eq!(network.now(), at(50));

    network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
    client.send(
        NodeId(1),
        encode_frame(1, client.id(), &Message::Ping { token: 1 }),
    );
    assert!(client.recv(Duration::from_millis(50)).is_some());
}

#[test]
fn link_delays_reorder_frames_between_nodes() {
    let network = SimNetwork::new(SimConfig::default());
    let a = network.endpoint(NodeId(1));
    let b = network.endpoint(NodeId(2));
    let c = network.endpoint(NodeId(3));
    network.set_link_delay(NodeId(1), NodeId(3), Duration::from_millis(10));
    a.send(c.id(), vec![1]);
    b.send(c.id(), vec![2]);
    assert_eq!(c.recv(Duration::from_secs(1)), Some((NodeId(2), vec![2])));
    assert_eq!(c.recv(Duration::from_secs(1)), Some((NodeId(1), vec![1])));
}

/// Pings `server` from `endpoint` `n` times, resending each until its pong
/// arrives, and returns the time each pong arrived.
fn ping_from(endpoint: &SimEndpoint, server: NodeId, n: u64) -> Vec<Time> {
    let mut times = Vec::new();
    for token in 0..n {
        'resend: loop {
            endpoint.send(
                server,
                encode_frame(token, endpoint.id(), &Message::Ping { token }),
            );
            while let Some((_, frame)) = endpoint.recv(Duration::from_millis(40)) {
                let frame = decode_frame(&frame).unwrap();
                if frame.request_id == token {
                    times.push(endpoint.now());
                    break 'resend;
                }
            }
            if endpoint.is_closed() {
                return times;
            }
        }
    }
    times
}

/// Runs the network until every thread in `ids` has finished.
fn run_until_finished(network: &SimNetwork, ids: &[NodeId]) {
    for _ in 0..10_000 {
        if ids.iter().all(|&id| network.thread_finished(id)) {
            return;
        }
        network.run_for(Duration::from_millis(10));
    }
    panic!("the threads never finished");
}

#[test]
fn a_hosted_thread_exchanges_pings_with_a_service() {
    let network = SimNetwork::new(SimConfig::default());
    network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
    let times = Arc::new(Mutex::new(Vec::new()));
    let out = times.clone();
    let id = network.start_thread(move |a, _b| {
        *out.lock().unwrap() = ping_from(&a, NodeId(1), 20);
    });
    assert!(id.0 >= FIRST_HOSTED_ADDRESS);
    run_until_finished(&network, &[id]);
    let times = times.lock().unwrap().clone();
    // Each round trip takes two 1 ms hops, and the thread started at 0.
    assert_eq!(times, (1..=20).map(|n| at(2 * n)).collect::<Vec<_>>());
    network.shutdown();
}

/// The pong times of three hosted threads and of the test's own thread, pinging two
/// services at once on a faulty network, and the network's counts.
type Interleaved = (Vec<Vec<Time>>, Vec<Time>, SimStats);

fn interleaved_run(seed: u64) -> Interleaved {
    let network = SimNetwork::new(SimConfig::faulty(seed));
    network.add_service(NodeId(1), Echo::default(), Duration::from_millis(3));
    network.add_service(NodeId(2), Echo::default(), Duration::from_millis(5));
    let results: Vec<Arc<Mutex<Vec<Time>>>> = (0..3).map(|_| Arc::default()).collect();
    let ids: Vec<NodeId> = results
        .iter()
        .enumerate()
        .map(|(n, out)| {
            let out = out.clone();
            network.start_thread(move |a, b| {
                let server = NodeId(1 + n as u64 % 2);
                let mut times = ping_from(&a, server, 30);
                times.extend(ping_from(&b, NodeId(1), 10));
                *out.lock().unwrap() = times;
            })
        })
        .collect();
    let main = network.endpoint(NodeId(50));
    let mine = ping_from(&main, NodeId(2), 40);
    run_until_finished(&network, &ids);
    let stats = network.stats();
    network.shutdown();
    let threads = results.iter().map(|r| r.lock().unwrap().clone()).collect();
    (threads, mine, stats)
}

#[test]
fn the_same_seed_gives_the_same_run_with_hosted_threads() {
    let first = interleaved_run(3);
    assert!(first.0.iter().all(|times| times.len() == 40));
    assert_eq!(first.1.len(), 40);
    assert_eq!(first, interleaved_run(3));
    assert_ne!(first, interleaved_run(4));
    // The threads ran at the same time: each started before every other ended.
    let ends: Vec<Time> = first.0.iter().map(|t| *t.last().unwrap()).collect();
    let starts: Vec<Time> = first.0.iter().map(|t| t[0]).collect();
    assert!(starts.iter().all(|s| ends.iter().all(|e| s < e)));
}

#[test]
fn a_thread_stopped_while_waiting_returns_at_once() {
    let network = SimNetwork::new(SimConfig::default());
    let waits = Arc::new(Mutex::new(0u32));
    let out = waits.clone();
    let id = network.start_thread(move |a, b| {
        while !a.is_closed() {
            assert_eq!(a.recv(Duration::from_secs(3600)), None);
            *out.lock().unwrap() += 1;
        }
        // Closed endpoints answer at once and send nothing.
        assert_eq!(b.recv(Duration::from_secs(3600)), None);
        assert!(b.is_closed());
        b.send(NodeId(1), vec![1]);
    });
    network.run_for(Duration::from_millis(5));
    assert!(!network.thread_finished(id));
    let before = network.now();
    network.stop_thread(id);
    assert!(network.thread_finished(id));
    assert_eq!(network.now(), before, "a stop takes no simulated time");
    assert_eq!(*waits.lock().unwrap(), 1);
    assert_eq!(network.stats().sent, 0);
    network.shutdown();
}

/// A stopped thread sees every endpoint closed, not only its own two: a wait on
/// another endpoint ends at once too, and sends from it are dropped. Others still
/// use that endpoint.
#[test]
fn a_thread_stopped_while_waiting_on_another_endpoint_returns_at_once() {
    let network = SimNetwork::new(SimConfig::default());
    let other = network.endpoint(NodeId(7));
    let outside = network.endpoint(NodeId(7));
    let seen = Arc::new(Mutex::new(None));
    let out = seen.clone();
    let id = network.start_thread(move |_, _| {
        let got = other.recv(Duration::from_secs(3600));
        let closed = other.is_closed();
        other.send(NodeId(1), vec![1]);
        *out.lock().unwrap() = Some((got.is_none(), closed));
    });
    network.run_for(Duration::from_millis(5));
    let before = network.now();
    network.stop_thread(id);
    assert!(network.thread_finished(id));
    assert_eq!(network.now(), before, "a stop takes no simulated time");
    assert_eq!(*seen.lock().unwrap(), Some((true, true)));
    assert_eq!(network.stats().sent, 0);
    assert!(!outside.is_closed());
    outside.send(NodeId(7), vec![2]);
    assert_eq!(
        outside.recv(Duration::from_secs(1)),
        Some((NodeId(7), vec![2]))
    );
    network.shutdown();
}

/// A thread that stops itself is not left waiting for itself to finish: it sees
/// its endpoints closed, and finishes when its body returns. A `run_for` it calls
/// once stopped returns at once and does not move the clock.
#[test]
fn a_thread_can_stop_itself() {
    let network = SimNetwork::new(SimConfig::default());
    let inner = network.clone();
    let closed = Arc::new(Mutex::new(false));
    let out = closed.clone();
    let id = network.start_thread(move |a, _| {
        inner.stop_thread(a.id());
        inner.run_for(Duration::from_secs(3600));
        *out.lock().unwrap() = a.is_closed();
    });
    network.run_for(Duration::from_millis(10));
    assert!(network.thread_finished(id));
    assert!(*closed.lock().unwrap());
    assert_eq!(network.now(), at(10));
    network.shutdown();
}

#[test]
#[should_panic(expected = "a bug in a hosted thread")]
fn a_panic_in_a_hosted_thread_fails_the_test() {
    let network = SimNetwork::new(SimConfig::default());
    network.start_thread(|a, _| {
        a.recv(Duration::from_millis(3));
        panic!("a bug in a hosted thread");
    });
    network.run_for(Duration::from_secs(1));
}

/// A hosted thread blocked outside the simulator while it holds the turn fails
/// the test with a report, where it would hang: here it waits for a lock that the
/// test's thread holds.
#[test]
#[should_panic(expected = "the simulation has stalled: thread 1 at")]
fn a_thread_blocked_outside_the_simulator_fails_the_test() {
    let network = SimNetwork::new(SimConfig::default());
    network.set_stall_limit(Duration::from_millis(200));
    let gate = Arc::new(Mutex::new(()));
    let held = gate.lock().unwrap();
    let blocked = gate.clone();
    network.start_thread(move |_, _| drop(blocked.lock()));
    network.run_for(Duration::from_secs(1));
    drop(held);
}

/// Looks at the simulation, when dropped, as a thread waiting for the turn does once a
/// suspected thread has called nothing for long enough to count as blocked.
struct LastLook(SimNetwork);

impl Drop for LastLook {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        if state.stood_still(STALL_LOOKS + 1) {
            state.wake();
        }
    }
}

/// A stopped thread in a loop that only simulated time ends, which no longer
/// passes for it, fails the test with a report and its stack, where it would hang.
/// That report is the one raised, however long the thread takes to panic with it.
#[test]
#[should_panic(expected = "it loops, calling the simulator without waiting")]
fn a_stopped_thread_that_loops_fails_the_test() {
    let network = SimNetwork::new(SimConfig::default());
    network.set_stall_limit(Duration::from_millis(200));
    // A busy machine can keep the thread from making its calls for longer than a quarter
    // of that, and it is not blocked.
    network.lock().blocked_limit = STALL_LIMIT;
    let last_look = LastLook(network.clone());
    let id = network.start_thread(move |a, _| {
        let _last_look = last_look;
        let until = a.now().after(Duration::from_secs(3600));
        while a.now() < until {
            a.recv(Duration::from_secs(1));
        }
    });
    network.run_for(Duration::from_millis(5));
    network.stop_thread(id);
}

/// A suspected thread that waits again was only slow: the suspicion is dropped,
/// and its later calls are not counted.
#[test]
fn a_suspected_thread_that_waits_again_has_not_stalled() {
    let network = SimNetwork::new(SimConfig::default());
    network.lock().suspect = Some((MAIN, 0));
    // Calls that do not wait, fewer than a loop would make.
    for _ in 0..10 {
        network.now();
    }
    assert_eq!(network.lock().suspect, Some((MAIN, 10)));
    network.run_for(Duration::from_millis(1));
    assert_eq!(network.lock().suspect, None);
    for _ in 0..2 * SPIN_CALLS {
        network.now();
    }
}

/// Starts a thread on its first tick that pings it, and stops the thread when the
/// tenth ping arrives. With `panic_after_stop`, its next tick panics.
struct Starter {
    host: SimHost,
    thread: Option<NodeId>,
    pings: u64,
    stopped: bool,
    panic_after_stop: bool,
}

impl Starter {
    fn new(network: &SimNetwork, panic_after_stop: bool) -> Self {
        Self {
            host: network.host(),
            thread: None,
            pings: 0,
            stopped: false,
            panic_after_stop,
        }
    }
}

impl Service for Starter {
    fn handle(&mut self, envelope: crate::service::Envelope, _now: Time, out: &mut Outbox) {
        if let Message::Ping { token } = envelope.message {
            self.pings += 1;
            out.reply(&envelope, Message::Pong { token });
            if self.pings == 10
                && let Some(id) = self.thread
            {
                self.host.stop(id);
                self.stopped = true;
            }
        }
    }

    fn tick(&mut self, _now: Time, _out: &mut Outbox) {
        if self.stopped && self.panic_after_stop {
            panic!("a bug in a service");
        }
        if self.thread.is_none() {
            let body: ThreadBody = Box::new(|a, _| {
                let mut token = 0;
                while !a.is_closed() {
                    let ping = Message::Ping { token };
                    a.send(NodeId(1), encode_frame(token, a.id(), &ping));
                    a.recv(Duration::from_millis(40));
                    token += 1;
                }
            });
            self.thread = Some(self.host.start(body));
        }
    }
}

#[test]
fn a_service_starts_and_stops_a_thread_without_waiting() {
    let network = SimNetwork::new(SimConfig::default());
    network.add_service(
        NodeId(1),
        Starter::new(&network, false),
        Duration::from_millis(10),
    );
    network.run_for(Duration::from_secs(1));
    let id = NodeId(FIRST_HOSTED_ADDRESS);
    assert!(network.thread_finished(id));
    // Ten pings and nine pongs: the tenth pong went to a closed endpoint.
    assert_eq!(network.stats().sent, 20);
    assert_eq!(network.stats().delivered, 19);
    network.shutdown();
}

/// The service stops its thread, and panics on its next tick, which the stopped
/// thread runs as it hands the turn on. The panic fails the test instead of hanging
/// it. The run is on a thread of its own, so a hang fails the test too.
#[test]
fn a_service_panicking_while_a_finished_thread_steps_is_raised_on_the_tests_thread() {
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let result = panic::catch_unwind(|| {
            let network = SimNetwork::new(SimConfig::default());
            network.add_service(
                NodeId(1),
                Starter::new(&network, true),
                Duration::from_millis(10),
            );
            network.run_for(Duration::from_secs(1));
        });
        let message = result
            .err()
            .and_then(|payload| payload.downcast_ref::<&str>().map(|s| s.to_string()));
        let _ = sender.send(message);
    });
    let message = receiver
        .recv_timeout(Duration::from_secs(20))
        .expect("the run ends");
    assert_eq!(message.as_deref(), Some("a bug in a service"));
}
