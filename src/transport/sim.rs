//! A simulated network for tests: every service runs on the calling thread, and a
//! seeded generator decides each frame's latency and whether it is dropped or
//! duplicated. The network owns the clock, which moves only when a node waits.
//!
//! A client's [`recv`](Endpoint::recv) steps the simulation, delivering frames and
//! running ticks in time order, until a frame for that client arrives or its timeout
//! passes. The same seed gives the same run.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use super::Endpoint;
use crate::service::{self, Outbox, Service};
use crate::test_support::Rng;
use crate::wire::{NodeId, Time, encode_frame, millis};

/// How the simulated network behaves.
#[derive(Debug, Clone)]
pub(crate) struct SimConfig {
    pub(crate) seed: u64,
    /// Each frame takes from `min_latency` to `max_latency`, chosen at random. Frames
    /// with different latencies arrive out of order.
    pub(crate) min_latency: Duration,
    pub(crate) max_latency: Duration,
    /// Drops a frame with odds of one in this many. 0 drops none.
    pub(crate) drop_one_in: u64,
    /// Delivers a frame twice with odds of one in this many. 0 duplicates none.
    pub(crate) duplicate_one_in: u64,
}

impl Default for SimConfig {
    /// A network that loses nothing, with 1 ms latency, so frames arrive in order.
    fn default() -> Self {
        Self {
            seed: 0,
            min_latency: Duration::from_millis(1),
            max_latency: Duration::from_millis(1),
            drop_one_in: 0,
            duplicate_one_in: 0,
        }
    }
}

impl SimConfig {
    /// A network that drops, duplicates, delays and reorders frames.
    pub(crate) fn faulty(seed: u64) -> Self {
        Self {
            seed,
            min_latency: Duration::from_millis(1),
            max_latency: Duration::from_millis(6),
            drop_one_in: 40,
            duplicate_one_in: 30,
        }
    }
}

struct Node {
    service: Box<dyn Service>,
    tick_interval: Duration,
    next_tick: Time,
}

struct Flight {
    at: Time,
    /// Breaks ties between frames due at the same time, in the order they were sent.
    seq: u64,
    from: NodeId,
    to: NodeId,
    frame: Vec<u8>,
}

struct State {
    config: SimConfig,
    rng: Rng,
    now: Time,
    services: BTreeMap<NodeId, Node>,
    inboxes: BTreeMap<NodeId, VecDeque<(NodeId, Vec<u8>)>>,
    flights: Vec<Flight>,
    next_seq: u64,
    link_delay: HashMap<(NodeId, NodeId), Duration>,
    stats: SimStats,
}

/// Counts of what happened to frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SimStats {
    pub(crate) sent: u64,
    pub(crate) dropped: u64,
    pub(crate) duplicated: u64,
    pub(crate) delivered: u64,
}

/// A simulated network. Cloning shares it.
#[derive(Clone)]
pub(crate) struct SimNetwork(Rc<RefCell<State>>);

impl SimNetwork {
    pub(crate) fn new(config: SimConfig) -> Self {
        Self(Rc::new(RefCell::new(State {
            rng: Rng::new(config.seed),
            config,
            now: Time(0),
            services: BTreeMap::new(),
            inboxes: BTreeMap::new(),
            flights: Vec::new(),
            next_seq: 0,
            link_delay: HashMap::new(),
            stats: SimStats::default(),
        })))
    }

    /// Starts `service` at `id`, replacing any service there. It ticks at once, then
    /// every `tick_interval`.
    pub(crate) fn add_service(
        &self,
        id: NodeId,
        service: impl Service + 'static,
        tick_interval: Duration,
    ) {
        let mut state = self.0.borrow_mut();
        let next_tick = state.now;
        state.services.insert(
            id,
            Node {
                service: Box::new(service),
                tick_interval: tick_interval.max(Duration::from_millis(1)),
                next_tick,
            },
        );
    }

    /// Stops the service at `id`. Frames that reach it while it is stopped are lost.
    pub(crate) fn stop(&self, id: NodeId) -> bool {
        self.0.borrow_mut().services.remove(&id).is_some()
    }

    /// Connects a client at `id`.
    pub(crate) fn endpoint(&self, id: NodeId) -> SimEndpoint {
        self.0.borrow_mut().inboxes.entry(id).or_default();
        SimEndpoint {
            id,
            network: self.clone(),
        }
    }

    pub(crate) fn now(&self) -> Time {
        self.0.borrow().now
    }

    pub(crate) fn stats(&self) -> SimStats {
        self.0.borrow().stats
    }

    /// Runs the network for `d`.
    pub(crate) fn run_for(&self, d: Duration) {
        let mut state = self.0.borrow_mut();
        let deadline = state.now.after(d);
        while state.next_event().is_some_and(|t| t <= deadline) {
            state.step();
        }
        state.now = deadline;
    }

    /// Adds `extra` to the latency of every frame from `from` to `to`.
    pub(crate) fn set_link_delay(&self, from: NodeId, to: NodeId, extra: Duration) {
        self.0.borrow_mut().link_delay.insert((from, to), extra);
    }
}

impl State {
    fn latency(&mut self, from: NodeId, to: NodeId) -> u64 {
        let least = millis(self.config.min_latency);
        let most = millis(self.config.max_latency).max(least);
        let extra = self.link_delay.get(&(from, to)).map_or(0, |d| millis(*d));
        least + self.rng.upto(most - least) + extra
    }

    fn send(&mut self, from: NodeId, to: NodeId, frame: Vec<u8>) {
        self.stats.sent += 1;
        if self.rng.one_in(self.config.drop_one_in) {
            self.stats.dropped += 1;
            return;
        }
        if self.rng.one_in(self.config.duplicate_one_in) {
            self.stats.duplicated += 1;
            self.push_flight(from, to, frame.clone());
        }
        self.push_flight(from, to, frame);
    }

    fn push_flight(&mut self, from: NodeId, to: NodeId, frame: Vec<u8>) {
        let at = Time(self.now.0 + self.latency(from, to));
        let seq = self.next_seq;
        self.next_seq += 1;
        self.flights.push(Flight {
            at,
            seq,
            from,
            to,
            frame,
        });
    }

    fn send_outbox(&mut self, from: NodeId, out: &mut Outbox) {
        for m in out.take() {
            let frame = encode_frame(m.request_id, from, &m.message);
            self.send(from, m.to, frame);
        }
    }

    /// The earliest flight, as an index into `flights`.
    fn next_flight(&self) -> Option<usize> {
        (0..self.flights.len()).min_by_key(|&i| (self.flights[i].at, self.flights[i].seq))
    }

    /// The service that ticks next.
    fn next_tick(&self) -> Option<(NodeId, Time)> {
        self.services
            .iter()
            .map(|(id, node)| (*id, node.next_tick))
            .min_by_key(|&(id, t)| (t, id))
    }

    fn next_event(&self) -> Option<Time> {
        let flight = self.next_flight().map(|i| self.flights[i].at);
        let tick = self.next_tick().map(|(_, t)| t);
        match (flight, tick) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Delivers the earliest frame or runs the earliest tick, whichever is first.
    fn step(&mut self) {
        let flight = self.next_flight();
        let tick = self.next_tick();
        let deliver = match (flight, tick) {
            (Some(i), Some((_, t))) => self.flights[i].at <= t,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return,
        };
        let mut out = Outbox::new();
        if deliver {
            let flight = self.flights.swap_remove(flight.expect("checked above"));
            self.now = self.now.max(flight.at);
            if let Some(node) = self.services.get_mut(&flight.to) {
                self.stats.delivered += 1;
                service::deliver(
                    node.service.as_mut(),
                    flight.from,
                    &flight.frame,
                    self.now,
                    &mut out,
                );
                self.send_outbox(flight.to, &mut out);
            } else if let Some(inbox) = self.inboxes.get_mut(&flight.to) {
                self.stats.delivered += 1;
                inbox.push_back((flight.from, flight.frame));
            }
        } else {
            let (id, at) = tick.expect("checked above");
            self.now = self.now.max(at);
            let now = self.now;
            let node = self.services.get_mut(&id).expect("a ticking service");
            node.service.tick(now, &mut out);
            node.next_tick = now.after(node.tick_interval);
            self.send_outbox(id, &mut out);
        }
    }
}

/// A client's connection to a [`SimNetwork`].
#[derive(Clone)]
pub(crate) struct SimEndpoint {
    id: NodeId,
    network: SimNetwork,
}

impl Endpoint for SimEndpoint {
    fn id(&self) -> NodeId {
        self.id
    }

    fn now(&self) -> Time {
        self.network.now()
    }

    fn send(&self, to: NodeId, frame: Vec<u8>) {
        self.network.0.borrow_mut().send(self.id, to, frame);
    }

    fn recv(&self, timeout: Duration) -> Option<(NodeId, Vec<u8>)> {
        let mut state = self.network.0.borrow_mut();
        let deadline = state.now.after(timeout);
        loop {
            if let Some(frame) = state
                .inboxes
                .get_mut(&self.id)
                .and_then(VecDeque::pop_front)
            {
                return Some(frame);
            }
            match state.next_event() {
                Some(t) if t <= deadline => state.step(),
                _ => {
                    state.now = state.now.max(deadline);
                    return None;
                }
            }
        }
    }

    fn is_closed(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn a_reliable_network_answers_every_ping_once() {
        let network = SimNetwork::new(SimConfig::default());
        network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
        let (now, stale) = ping_until_answered(&network, 50);
        assert_eq!(stale, 0);
        // Each round trip takes two 1 ms hops.
        assert_eq!(now, Time(100));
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
        assert_eq!(network.now(), Time(50));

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
}
