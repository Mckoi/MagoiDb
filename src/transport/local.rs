//! A network of threads in one process, joined by channels.

use std::cell::Cell;
use std::collections::HashMap;
use std::io;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::Endpoint;
use crate::service::{self, RunSettings, Service};
use crate::wire::{NodeId, Time};

type Inbox = Sender<(NodeId, Vec<u8>)>;

#[derive(Debug)]
struct Shared {
    start: Instant,
    inboxes: Mutex<HashMap<NodeId, Inbox>>,
}

/// Connects endpoints in one process. Each endpoint's inbox is a channel, and the
/// network holds the table from address to sender. Cloning shares the network.
#[derive(Debug, Clone)]
pub struct LocalNetwork(Arc<Shared>);

impl LocalNetwork {
    pub fn new() -> Self {
        Self(Arc::new(Shared {
            start: Instant::now(),
            inboxes: Mutex::new(HashMap::new()),
        }))
    }

    /// Milliseconds since the network was created.
    pub fn now(&self) -> Time {
        Time(u64::try_from(self.0.start.elapsed().as_millis()).unwrap_or(u64::MAX))
    }

    /// Connects a node at `id`. An endpoint already at `id` is closed.
    pub fn endpoint(&self, id: NodeId) -> LocalEndpoint {
        let (sender, receiver) = channel();
        self.inboxes().insert(id, sender);
        LocalEndpoint {
            id,
            network: self.clone(),
            inbox: receiver,
            closed: Cell::new(false),
        }
    }

    /// Closes the endpoint at `id`. Frames already in its inbox are still delivered,
    /// then it reports that it is closed.
    pub fn close(&self, id: NodeId) {
        self.inboxes().remove(&id);
    }

    /// Runs `service` at `id` on a new thread until [`close`](Self::close) is called
    /// for `id`, ticking every `tick_interval`, with the runner's other settings at
    /// their defaults. The thread returns the service, and the error of a failed sync
    /// if one stopped it.
    pub fn spawn<S: Service + Send + 'static>(
        &self,
        id: NodeId,
        service: S,
        tick_interval: Duration,
    ) -> JoinHandle<(S, io::Result<()>)> {
        self.spawn_with(id, service, RunSettings::new(tick_interval))
    }

    /// [`spawn`](Self::spawn), with the runner's settings given.
    pub fn spawn_with<S: Service + Send + 'static>(
        &self,
        id: NodeId,
        mut service: S,
        settings: RunSettings,
    ) -> JoinHandle<(S, io::Result<()>)> {
        let endpoint = self.endpoint(id);
        std::thread::spawn(move || {
            let result = service::run(&mut service, &endpoint, &settings);
            (service, result)
        })
    }

    fn inboxes(&self) -> MutexGuard<'_, HashMap<NodeId, Inbox>> {
        // The table is valid even if a thread panicked while holding the lock.
        self.0.inboxes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Default for LocalNetwork {
    fn default() -> Self {
        Self::new()
    }
}

/// One node on a [`LocalNetwork`].
#[derive(Debug)]
pub struct LocalEndpoint {
    id: NodeId,
    network: LocalNetwork,
    inbox: Receiver<(NodeId, Vec<u8>)>,
    closed: Cell<bool>,
}

impl Endpoint for LocalEndpoint {
    fn id(&self) -> NodeId {
        self.id
    }

    fn now(&self) -> Time {
        self.network.now()
    }

    fn send(&self, to: NodeId, frame: Vec<u8>) {
        if let Some(inbox) = self.network.inboxes().get(&to) {
            // A receiver that has gone away is a node that has stopped: the frame is
            // lost, as it would be on a network.
            let _ = inbox.send((self.id, frame));
        }
    }

    fn recv(&self, timeout: Duration) -> Option<(NodeId, Vec<u8>)> {
        match self.inbox.recv_timeout(timeout) {
            Ok(frame) => Some(frame),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                self.closed.set(true);
                None
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.get()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::service::tests::Echo;
    use crate::service::{Envelope, Outbox, RunCounters, RunStats};
    use crate::wire::{Message, Time, decode_frame, encode_frame};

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
    /// 99 makes the next sync fail, and one of 98 makes the next sync wait until `gate`
    /// says to go on.
    struct Gated {
        gate: mpsc::Receiver<()>,
        fail_next: bool,
        wait_next: bool,
    }

    impl Gated {
        fn new(gate: mpsc::Receiver<()>) -> Self {
            Self {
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
        let (_go, gate) = mpsc::channel();
        let handle = network.spawn(server, Gated::new(gate), Duration::from_millis(5));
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
        let (go, gate) = mpsc::channel();
        let settings = RunSettings {
            stats: Some(stats.clone()),
            ..settings
        };
        let handle = network.spawn_with(server, Gated::new(gate), settings);
        let client = network.endpoint(NodeId(2));
        ping(&client, server, 98);
        // Long enough for the batch of 98 to reach its sync before the others come.
        std::thread::sleep(Duration::from_millis(50));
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
}
