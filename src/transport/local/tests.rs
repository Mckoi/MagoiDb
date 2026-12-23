//! Tests of the network of threads, and of the runner on it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::ThreadId;

use super::*;
use crate::service::tests::Echo;
use crate::service::{Envelope, Outbox, RunCounters, RunStats, SyncDone, SyncJob};
use crate::wire::{Message, Time, decode_frame, encode_frame};

#[test]
fn the_clock_starts_from_the_computer_s_and_a_clock_far_ahead_goes_on_from_a_bound() {
    let before = read_clock(SystemTime::now());
    let network = LocalNetwork::new();
    let now = network.now().0;
    assert!(before <= now && now <= read_clock(SystemTime::now()) + 1000);

    let after = |secs| UNIX_EPOCH + Duration::from_secs(secs);
    assert_eq!(read_clock(UNIX_EPOCH - Duration::from_secs(5)), 0);
    assert_eq!(read_clock(after(1)), 1000);
    // The year 2600.
    assert_eq!(read_clock(after(19_880_000_000)), LATEST_CLOCK);
    // A stamp and a request id of a time 250 years past the bound still fit.
    let latest = LATEST_CLOCK + 250 * 366 * 86_400_000;
    assert!(latest.checked_mul(1 << 16).is_some());
    assert!(latest < 1 << (64 - 20));
}

fn ping(client: &LocalEndpoint, server: NodeId, token: u64) {
    client.send(
        server,
        encode_frame(token, client.id(), &Message::Ping { token }),
    );
}

fn pong(client: &LocalEndpoint) -> Option<u64> {
    let (_, frame) = client.recv(Duration::from_secs(10))?;
    match decode_frame(&frame).unwrap().message {
        Message::Pong { token } => Some(token),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_service_on_a_thread_answers_and_ticks() {
    let network = LocalNetwork::new();
    let server = NodeId(1);
    let handle = network.spawn(server, Echo::default(), Duration::from_millis(1));
    let client = network.endpoint(NodeId(2));

    for token in 0..20 {
        client.send(
            server,
            encode_frame(token, client.id(), &Message::Ping { token }),
        );
        let (from, frame) = client.recv(Duration::from_secs(10)).expect("a reply");
        assert_eq!(from, server);
        let frame = decode_frame(&frame).unwrap();
        assert_eq!(frame.request_id, token);
        assert_eq!(frame.message, Message::Pong { token });
    }

    std::thread::sleep(Duration::from_millis(5));
    network.close(server);
    let (echo, result) = handle.join().unwrap();
    assert!(result.is_ok());
    assert_eq!(echo.pings, 20);
    assert!(echo.ticks >= 1);
}

#[test]
fn a_measured_runner_counts_frames_ticks_and_messages() {
    let network = LocalNetwork::new();
    let server = NodeId(1);
    let stats = RunStats::new();
    let settings = RunSettings {
        stats: Some(stats.clone()),
        ..RunSettings::new(Duration::from_millis(1))
    };
    let handle = network.spawn_with(server, Echo::default(), settings);
    let client = network.endpoint(NodeId(2));

    for token in 0..20 {
        ping(&client, server, token);
        assert_eq!(pong(&client), Some(token));
    }
    // A frame that does not decode is counted, under the kind in its header.
    client.send(server, vec![1, Message::Ping { token: 0 }.kind()]);
    ping(&client, server, 20);
    assert_eq!(pong(&client), Some(20));
    // The runner counts a batch after it sends the replies, so the counters are
    // read once it has stopped.
    network.close(server);
    assert_eq!(handle.join().unwrap().0.pings, 21);

    let counters = stats.take();
    let kind = Message::Ping { token: 0 }.kind();
    assert_eq!(counters.frames, 22);
    assert_eq!(counters.handle.len(), 1);
    assert_eq!(counters.handle[&kind].count(), 22);
    assert!(counters.ticks.count() >= 1);
    // Every pong is held until a sync point.
    assert_eq!((counters.immediate, counters.released), (0, 21));
    assert_eq!(counters.held_waits.count(), 21);
    assert!(counters.batches >= 1);
    assert_eq!(counters.syncs.count(), counters.batches);
    assert!(counters.busy >= counters.handle_all().total());
    assert_eq!(Message::kind_name(kind), "Ping");
    // Taking the counters starts them again.
    assert_eq!(stats.snapshot(), RunCounters::default());
}

/// Answers a ping of an odd token at once, and with a second, held pong of the
/// token plus 1000. Answers a ping of an even token after the sync point. A ping of
/// 99 makes the next sync fail, and one of 98 makes the next sync say so on `at_gate`
/// and wait until `gate` says to go on.
struct Gated {
    at_gate: mpsc::Sender<()>,
    gate: mpsc::Receiver<()>,
    fail_next: bool,
    wait_next: bool,
}

impl Gated {
    fn new(at_gate: mpsc::Sender<()>, gate: mpsc::Receiver<()>) -> Self {
        Self {
            at_gate,
            gate,
            fail_next: false,
            wait_next: false,
        }
    }
}

impl Service for Gated {
    fn handle(&mut self, envelope: Envelope, _now: Time, out: &mut Outbox) {
        let Message::Ping { token } = envelope.message else {
            return;
        };
        self.fail_next |= token == 99;
        self.wait_next |= token == 98;
        if token % 2 == 1 {
            out.reply_now(&envelope, Message::Pong { token });
            out.reply(
                &envelope,
                Message::Pong {
                    token: token + 1000,
                },
            );
        } else {
            out.reply(&envelope, Message::Pong { token });
        }
    }

    fn tick(&mut self, _now: Time, _out: &mut Outbox) {}

    fn sync(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.wait_next) {
            let _ = self.at_gate.send(());
            let _ = self.gate.recv_timeout(Duration::from_secs(10));
        }
        if std::mem::take(&mut self.fail_next) {
            return Err(io::Error::other("the disk is gone"));
        }
        Ok(())
    }
}

#[test]
fn immediate_messages_leave_at_once_and_a_failed_sync_drops_the_held_ones() {
    let network = LocalNetwork::new();
    let server = NodeId(1);
    let (at_gate, _) = mpsc::channel();
    let (_go, gate) = mpsc::channel();
    let service = Gated::new(at_gate, gate);
    let handle = network.spawn(server, service, Duration::from_millis(5));
    let client = network.endpoint(NodeId(2));

    ping(&client, server, 1);
    assert_eq!(pong(&client), Some(1));
    assert_eq!(pong(&client), Some(1001));
    ping(&client, server, 2);
    assert_eq!(pong(&client), Some(2));

    // The sync after 99 fails: its immediate pong has left, its held one has not,
    // and the service stops with the error.
    ping(&client, server, 99);
    assert_eq!(pong(&client), Some(99));
    let (_, result) = handle.join().unwrap();
    assert_eq!(result.unwrap_err().to_string(), "the disk is gone");
    assert_eq!(client.recv(Duration::from_millis(50)), None);
}

/// Runs `Gated` with `settings`, holds it in a sync while 20 more pings arrive,
/// and returns its counters once it has answered them all.
fn batched(settings: RunSettings) -> RunCounters {
    let network = LocalNetwork::new();
    let server = NodeId(1);
    let stats = RunStats::new();
    let (at_gate, held) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    let settings = RunSettings {
        stats: Some(stats.clone()),
        ..settings
    };
    let handle = network.spawn_with(server, Gated::new(at_gate, gate), settings);
    let client = network.endpoint(NodeId(2));
    ping(&client, server, 98);
    // The batch of 98 is in its sync before the others come, so it holds none of them.
    held.recv_timeout(Duration::from_secs(10))
        .expect("the sync after 98 begins");
    for token in 0..20 {
        ping(&client, server, 2 * token);
    }
    go.send(()).unwrap();
    let mut tokens: Vec<u64> = (0..21).map(|_| pong(&client).unwrap()).collect();
    tokens.sort_unstable();
    let mut want: Vec<u64> = (0..20).map(|t| 2 * t).collect();
    want.push(98);
    want.sort_unstable();
    assert_eq!(tokens, want);
    network.close(server);
    handle.join().unwrap().1.unwrap();
    stats.take()
}

#[test]
fn frames_waiting_are_handled_in_batches_within_their_bounds() {
    // A tick interval long enough that no tick tops a batch up.
    let tick = Duration::from_secs(60);
    let counters = batched(RunSettings {
        max_batch: 8,
        ..RunSettings::new(tick)
    });
    assert_eq!(counters.frames, 21);
    assert_eq!(counters.largest_batch, 8);
    assert!(counters.batches >= 4, "{counters:?}");

    // A ping's frame is 32 bytes, so 100 bytes take three, and the fourth starts
    // the next batch.
    let counters = batched(RunSettings {
        max_batch_bytes: 100,
        ..RunSettings::new(tick)
    });
    assert_eq!(counters.frames, 21);
    assert_eq!(counters.largest_batch, 3);
}

/// Records the order of what it is given. The handler of token 0 waits for `gate`,
/// then for longer than the tick interval.
struct Ordered {
    gate: mpsc::Receiver<()>,
    seen: Arc<Mutex<Vec<Option<u64>>>>,
}

impl Service for Ordered {
    fn handle(&mut self, envelope: Envelope, _now: Time, _out: &mut Outbox) {
        let Message::Ping { token } = envelope.message else {
            return;
        };
        if token == 0 {
            let _ = self.gate.recv_timeout(Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(30));
        }
        self.seen.lock().unwrap().push(Some(token));
    }

    fn tick(&mut self, _now: Time, _out: &mut Outbox) {
        self.seen.lock().unwrap().push(None);
    }
}

/// A service that was slow handles the frames that arrived meanwhile before it
/// ticks. So the lookup service, for one, sees the heartbeats waiting for it before
/// it looks for servers it has not heard from.
#[test]
fn a_tick_that_is_due_waits_for_the_frames_already_waiting() {
    let network = LocalNetwork::new();
    let server = NodeId(1);
    let (go, gate) = mpsc::channel();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let service = Ordered {
        gate,
        seen: seen.clone(),
    };
    let handle = network.spawn(server, service, Duration::from_millis(10));
    let client = network.endpoint(NodeId(2));
    ping(&client, server, 0);
    std::thread::sleep(Duration::from_millis(20));
    // These arrive while the handler of 0 waits.
    for token in 1..=5 {
        ping(&client, server, token);
    }
    go.send(()).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    network.close(server);
    handle.join().unwrap().1.unwrap();

    let seen = seen.lock().unwrap();
    let first = seen.iter().position(|s| *s == Some(0)).unwrap();
    assert_eq!(
        seen[first..first + 6],
        [Some(0), Some(1), Some(2), Some(3), Some(4), Some(5)],
        "{seen:?}"
    );
}

#[test]
fn frames_to_a_missing_node_are_lost() {
    let network = LocalNetwork::new();
    let a = network.endpoint(NodeId(1));
    a.send(NodeId(99), vec![1, 2, 3]);
    assert_eq!(a.recv(Duration::from_millis(1)), None);
    assert!(!a.is_closed());
    network.close(NodeId(1));
    assert_eq!(a.recv(Duration::from_millis(1)), None);
    assert!(a.is_closed());
}

#[test]
fn a_waker_ends_a_wait_and_is_passed_over_by_a_recv_that_does_not_wait() {
    let network = LocalNetwork::new();
    let a = network.endpoint(NodeId(1));
    let waker = a.waker();
    waker.wake();
    let started = std::time::Instant::now();
    assert_eq!(a.recv(Duration::from_secs(10)), None);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!a.is_closed());
    // A marker ahead of a frame is passed over when nothing waits.
    waker.wake();
    a.send(NodeId(1), vec![7]);
    assert_eq!(a.recv(Duration::ZERO), Some((NodeId(1), vec![7])));
    assert_eq!(a.recv(Duration::ZERO), None);
    // The waker holds no sender: closing still closes.
    network.close(NodeId(1));
    waker.wake();
    assert_eq!(a.recv(Duration::from_millis(1)), None);
    assert!(a.is_closed());
}

/// Syncs through jobs, as a service that has moved does. A ping below 1000 appends,
/// and is answered once a sync covers it; one from 1000 to 1999 appends nothing and
/// is answered held; one from 2000 is a read, answered at once. Each job reports when
/// it starts, and then waits for the test to say how it ends: `None` panics. With
/// `tick_to`, each tick sends a held pong from 3001 up.
struct Synced {
    appended: u64,
    /// The appends the last sync begun covers.
    covered: u64,
    /// The appends the syncs ended so far made durable.
    durable: Arc<AtomicU64>,
    began: mpsc::Sender<(u64, ThreadId)>,
    gate: Arc<Mutex<mpsc::Receiver<Option<io::Result<()>>>>>,
    thread: Arc<Mutex<Option<ThreadId>>>,
    tick_to: Option<NodeId>,
    ticks: u64,
}

impl Service for Synced {
    fn handle(&mut self, envelope: Envelope, _now: Time, out: &mut Outbox) {
        *self.thread.lock().unwrap() = Some(std::thread::current().id());
        let Message::Ping { token } = envelope.message else {
            return;
        };
        match token {
            0..1000 => {
                self.appended += 1;
                out.reply(&envelope, Message::Pong { token });
            }
            1000..2000 => out.reply(&envelope, Message::Pong { token }),
            _ => out.reply_now(&envelope, Message::Pong { token }),
        }
    }

    fn tick(&mut self, _now: Time, out: &mut Outbox) {
        if let Some(to) = self.tick_to {
            self.ticks += 1;
            let token = 3000 + self.ticks;
            out.send(to, token, Message::Pong { token });
        }
    }

    fn unsynced(&self) -> bool {
        self.appended > self.covered
    }

    fn begin_sync(&mut self) -> io::Result<Option<SyncJob>> {
        if !self.unsynced() {
            return Ok(None);
        }
        self.covered = self.appended;
        let (covered, began, gate) = (self.covered, self.began.clone(), self.gate.clone());
        Ok(Some(SyncJob::call(move || {
            let _ = began.send((covered, std::thread::current().id()));
            let end = gate
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or(Some(Ok(())));
            let Some(result) = end else {
                panic!("the job panics, as the test asked");
            };
            SyncDone::new(vec![(covered, result)])
        })))
    }

    fn end_sync(&mut self, done: SyncDone) -> io::Result<()> {
        for (covered, result) in done.into_results() {
            result?;
            self.durable.store(covered, Ordering::SeqCst);
        }
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        crate::service::sync_inline(self)
    }
}

/// `Synced` running on a thread, and the test's side of it.
struct SyncedRun {
    network: LocalNetwork,
    server: NodeId,
    client: LocalEndpoint,
    began: mpsc::Receiver<(u64, ThreadId)>,
    gate: mpsc::Sender<Option<io::Result<()>>>,
    durable: Arc<AtomicU64>,
    thread: Arc<Mutex<Option<ThreadId>>>,
    stats: RunStats,
    handle: JoinHandle<(Synced, io::Result<()>)>,
}

impl SyncedRun {
    /// With a sync thread, and a tick interval long enough that no tick runs after the
    /// first.
    fn start(settings: impl FnOnce(RunSettings) -> RunSettings) -> Self {
        Self::start_with(settings, false)
    }

    /// `start`, with the service's ticks sending held pongs to the client if `ticks`.
    fn start_with(settings: impl FnOnce(RunSettings) -> RunSettings, ticks: bool) -> Self {
        let network = LocalNetwork::new();
        let server = NodeId(1);
        let stats = RunStats::new();
        let (began_tx, began) = mpsc::channel();
        let (gate, gate_rx) = mpsc::channel();
        let durable = Arc::new(AtomicU64::new(0));
        let thread = Arc::new(Mutex::new(None));
        let client_id = NodeId(2);
        let service = Synced {
            appended: 0,
            covered: 0,
            durable: durable.clone(),
            began: began_tx,
            gate: Arc::new(Mutex::new(gate_rx)),
            thread: thread.clone(),
            tick_to: ticks.then_some(client_id),
            ticks: 0,
        };
        let settings = settings(RunSettings {
            stats: Some(stats.clone()),
            sync_thread: true,
            ..RunSettings::new(Duration::from_secs(60))
        });
        let handle = network.spawn_with(server, service, settings);
        let client = network.endpoint(client_id);
        Self {
            network,
            server,
            client,
            began,
            gate,
            durable,
            thread,
            stats,
            handle,
        }
    }

    fn ping(&self, token: u64) {
        ping(&self.client, self.server, token);
    }

    fn pong(&self) -> Option<u64> {
        pong(&self.client)
    }

    fn no_pong(&self) {
        assert_eq!(self.client.recv(Duration::from_millis(50)), None);
    }

    /// Waits for a job to start, and returns the appends it covers and whether it
    /// runs on the service's thread.
    fn began(&self) -> (u64, bool) {
        let (covered, on) = self
            .began
            .recv_timeout(Duration::from_secs(10))
            .expect("a sync begins");
        (covered, Some(on) == *self.thread.lock().unwrap())
    }

    fn end_job(&self, result: io::Result<()>) {
        self.gate.send(Some(result)).unwrap();
    }

    /// Makes the job in flight panic.
    fn panic_job(&self) {
        self.gate.send(None).unwrap();
    }

    fn durable(&self) -> u64 {
        self.durable.load(Ordering::SeqCst)
    }

    /// Closes the endpoint and waits for the runner.
    fn stop(self) -> (io::Result<()>, RunCounters) {
        self.network.close(self.server);
        let (_, result) = self.handle.join().unwrap();
        (result, self.stats.take())
    }
}

#[test]
fn frames_that_arrive_during_a_sync_are_handled_before_it_ends() {
    let run = SyncedRun::start(|s| s);
    run.ping(1);
    assert_eq!(run.began(), (1, false), "the job runs on the sync thread");
    // Reads arrive while the sync is in flight, and are answered at once.
    for token in 2001..=2003 {
        run.ping(token);
        assert_eq!(run.pong(), Some(token));
    }
    assert_eq!(run.durable(), 0);
    run.end_job(Ok(()));
    assert_eq!(run.pong(), Some(1));
    assert_eq!(run.durable(), 1);
    let (result, counters) = run.stop();
    result.unwrap();
    assert_eq!(counters.frames_during_sync, 3);
    assert_eq!(counters.syncs.count(), 1);
    assert!(counters.syncing > Duration::ZERO);
}

/// The example of section 7 of `docs/sync-thread-plan.md`.
#[test]
fn a_held_message_leaves_with_the_sync_that_covers_it() {
    let run = SyncedRun::start(|s| s);
    run.ping(1);
    assert_eq!(run.began(), (1, false));
    // Nothing appended since sync 1 began: covered by it.
    run.ping(1002);
    // An append, and a ping after it: both wait for the next sync.
    run.ping(3);
    run.ping(1004);
    // Once the read is answered the others have been handled.
    run.ping(2005);
    assert_eq!(run.pong(), Some(2005));
    run.no_pong();
    run.end_job(Ok(()));
    assert_eq!(run.pong(), Some(1));
    assert_eq!(run.pong(), Some(1002));
    // Sync 2 begins once sync 1 has ended, since 3 is unsynced.
    assert_eq!(run.began(), (2, false));
    run.no_pong();
    run.end_job(Ok(()));
    assert_eq!(run.pong(), Some(3));
    assert_eq!(run.pong(), Some(1004));
    let (result, counters) = run.stop();
    result.unwrap();
    assert_eq!(counters.largest_release, 2);
    assert_eq!(counters.released, 4);
}

#[test]
fn a_failed_job_drops_every_held_message_and_stops_the_service() {
    let run = SyncedRun::start(|s| s);
    run.ping(1);
    run.began();
    run.ping(1002);
    run.ping(3);
    run.ping(2004);
    assert_eq!(run.pong(), Some(2004));
    run.end_job(Err(io::Error::other("the disk is gone")));
    let (_, result) = run.handle.join().unwrap();
    assert_eq!(result.unwrap_err().to_string(), "the disk is gone");
    // Neither the held pong the sync covered nor those after it.
    assert_eq!(run.client.recv(Duration::from_millis(50)), None);
}

#[test]
fn closing_the_endpoint_during_a_sync_ends_it_and_syncs_what_is_left() {
    let run = SyncedRun::start(|s| s);
    run.ping(1);
    run.began();
    run.ping(2);
    run.ping(2003);
    assert_eq!(run.pong(), Some(2003));
    run.network.close(run.server);
    run.end_job(Ok(()));
    // One more sync, on the service's own thread, for the append made during the
    // first.
    assert_eq!(run.began(), (2, true));
    run.end_job(Ok(()));
    let (_, result) = run.handle.join().unwrap();
    result.unwrap();
    assert_eq!(run.durable.load(Ordering::SeqCst), 2);
    assert_eq!(pong(&run.client), Some(1));
    assert_eq!(pong(&run.client), Some(2));
}

#[test]
fn the_byte_bound_stops_the_runner_taking_frames_until_the_sync_ends() {
    // A ping's frame is 32 bytes, so 100 bytes take three during a sync.
    let run = SyncedRun::start(|s| RunSettings {
        max_batch_bytes: 100,
        ..s
    });
    run.ping(1);
    run.began();
    for token in 2001..=2006 {
        run.ping(token);
    }
    for token in 2001..=2003 {
        assert_eq!(run.pong(), Some(token));
    }
    run.no_pong();
    run.end_job(Ok(()));
    for token in [1, 2004, 2005, 2006] {
        assert_eq!(run.pong(), Some(token));
    }
    let (result, counters) = run.stop();
    result.unwrap();
    assert_eq!(counters.frames_during_sync, 3);
    assert_eq!(counters.bound_waits.count(), 1);
}

#[test]
fn with_no_sync_thread_the_job_runs_on_the_services_thread() {
    let run = SyncedRun::start(|s| RunSettings {
        sync_thread: false,
        ..s
    });
    run.ping(1);
    assert_eq!(run.began(), (1, true));
    // The service's thread is in the job, so not even a read is answered.
    run.ping(2001);
    run.no_pong();
    run.end_job(Ok(()));
    assert_eq!(run.pong(), Some(1));
    assert_eq!(run.pong(), Some(2001));
    let (result, counters) = run.stop();
    result.unwrap();
    assert_eq!(counters.frames_during_sync, 0);
    assert_eq!(counters.syncs.count(), 1);
}

/// A panic on the sync thread stops the service at once, as a failed sync does, and
/// drops the held messages: the runner does not wait for a frame or a tick to see it.
#[test]
fn a_panic_on_the_sync_thread_stops_the_service_at_once() {
    let run = SyncedRun::start(|s| s);
    run.ping(1);
    run.began();
    run.panic_job();
    // No frame comes, and the next tick is a minute away.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !run.handle.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "the runner did not see the panic"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let (_, result) = run.handle.join().unwrap();
    assert_eq!(result.unwrap_err().to_string(), "the sync thread stopped");
    assert_eq!(run.client.recv(Duration::from_millis(50)), None);
}

/// The sync a closed endpoint makes on the service's own thread can fail too: the
/// service stops with its error, and drops what it held for it. What the sync before
/// it covered has left.
#[test]
fn a_sync_that_fails_as_the_endpoint_closes_returns_its_error() {
    let run = SyncedRun::start(|s| s);
    run.ping(1);
    run.began();
    run.ping(2);
    run.ping(2003);
    assert_eq!(run.pong(), Some(2003));
    run.network.close(run.server);
    run.end_job(Ok(()));
    assert_eq!(run.began(), (2, true));
    run.end_job(Err(io::Error::other("the disk is gone")));
    let (_, result) = run.handle.join().unwrap();
    assert_eq!(result.unwrap_err().to_string(), "the disk is gone");
    assert_eq!(run.durable.load(Ordering::SeqCst), 1);
    assert_eq!(pong(&run.client), Some(1));
    assert_eq!(run.client.recv(Duration::from_millis(50)), None);
}

/// A frame larger than the byte bound is taken as the first since a sync began, and
/// the next waits for that sync to end.
#[test]
fn a_frame_past_the_byte_bound_is_taken_alone_during_a_sync() {
    // A ping's frame is 32 bytes, more than the bound.
    let run = SyncedRun::start(|s| RunSettings {
        max_batch_bytes: 20,
        ..s
    });
    run.ping(1);
    run.began();
    run.ping(2001);
    assert_eq!(run.pong(), Some(2001));
    run.ping(2002);
    run.no_pong();
    run.end_job(Ok(()));
    assert_eq!(run.pong(), Some(1));
    assert_eq!(run.pong(), Some(2002));
    let (result, counters) = run.stop();
    result.unwrap();
    assert_eq!(counters.frames_during_sync, 1);
    assert_eq!(counters.bound_waits.count(), 1);
}

/// A tick during a sync holds its messages as a frame does: with nothing appended
/// since the sync began, they leave when it ends, after what it covers.
#[test]
fn a_ticks_held_messages_wait_for_the_sync_in_flight() {
    let run = SyncedRun::start_with(
        |s| RunSettings {
            tick_interval: Duration::from_millis(5),
            ..s
        },
        true,
    );
    run.ping(1);
    run.began();
    // What the ticks before the sync sent has arrived; those during it wait.
    while run.client.recv(Duration::ZERO).is_some() {}
    run.no_pong();
    run.end_job(Ok(()));
    assert_eq!(run.pong(), Some(1));
    let next = run.pong().expect("the ticks' pongs");
    assert!(next > 3000, "{next}");
    let (result, _) = run.stop();
    result.unwrap();
}
