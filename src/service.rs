//! Services and the loop that runs one.
//!
//! A [`Service`] owns its state and sees the world only through messages: it is given
//! one message and the current time, changes its state, and leaves the messages it
//! wants sent in an [`Outbox`]. It never waits for another service and never reads a
//! clock. Work that spans several messages is kept as state, and timeouts are noticed
//! in [`tick`](Service::tick). So the same service code runs on its own thread over a
//! [`LocalNetwork`](crate::transport::LocalNetwork) and inside a single-threaded,
//! seeded simulation in the tests.
//!
//! # Batches and sync points
//!
//! The runner hands a service the frames that are waiting as one *batch*, and ticks
//! it if a tick is due. At the end of the batch, the *sync point*, it calls
//! [`sync`](Service::sync), which makes every append the batch made durable. Most
//! messages are *held*: they leave only after the sync point, so nothing is answered
//! or announced before the files it depends on are on disk. A message sent with
//! [`Outbox::reply_now`] is *immediate*: it leaves as soon as the handler that made it
//! returns. Only reads of data already durable are immediate.

use std::io;
use std::time::{Duration, Instant};

use crate::transport::Endpoint;
use crate::wire::{Message, NodeId, Time, decode_frame, encode_frame};

mod stats;

pub use stats::{Histogram, RunCounters, RunStats};

/// A message as a service receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub from: NodeId,
    /// The sender's id for this request. A reply repeats it.
    pub request_id: u64,
    pub message: Message,
}

/// A message a service wants sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub to: NodeId,
    pub request_id: u64,
    pub message: Message,
}

/// The messages a service wants sent, in the order it produced them, each held or
/// immediate.
#[derive(Debug, Default)]
pub struct Outbox {
    /// Each message, and whether it is immediate.
    messages: Vec<(bool, Outgoing)>,
}

impl Outbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sends a request, held until the sync point. The service chooses `request_id`
    /// and matches replies by it.
    pub fn send(&mut self, to: NodeId, request_id: u64, message: Message) {
        self.push(false, to, request_id, message);
    }

    /// Answers `request`, held until the sync point.
    pub fn reply(&mut self, request: &Envelope, message: Message) {
        self.send(request.from, request.request_id, message);
    }

    /// Answers `request` at once, before the sync point. Only for a read whose answer
    /// depends on nothing that is not yet durable.
    pub fn reply_now(&mut self, request: &Envelope, message: Message) {
        self.push(true, request.from, request.request_id, message);
    }

    /// Sends a request at once, before the sync point. Only for a step of a read of
    /// durable data, such as a block server's job for one of its read workers.
    pub fn send_now(&mut self, to: NodeId, request_id: u64, message: Message) {
        self.push(true, to, request_id, message);
    }

    fn push(&mut self, immediate: bool, to: NodeId, request_id: u64, message: Message) {
        let message = Outgoing {
            to,
            request_id,
            message,
        };
        self.messages.push((immediate, message));
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Takes every message, held and immediate, in order, leaving the outbox empty.
    pub fn take(&mut self) -> Vec<Outgoing> {
        std::mem::take(&mut self.messages)
            .into_iter()
            .map(|(_, m)| m)
            .collect()
    }

    /// Takes the immediate messages, in order, and leaves the held ones.
    pub fn take_immediate(&mut self) -> Vec<Outgoing> {
        let (immediate, held) = std::mem::take(&mut self.messages)
            .into_iter()
            .partition(|(immediate, _)| *immediate);
        self.messages = held;
        immediate.into_iter().map(|(_, m)| m).collect()
    }
}

/// A service: a state machine driven by messages and the passing of time.
pub trait Service {
    /// Handles one message that arrived at `now`.
    fn handle(&mut self, envelope: Envelope, now: Time, out: &mut Outbox);

    /// Called every tick interval, so the service can notice timeouts.
    fn tick(&mut self, now: Time, out: &mut Outbox);

    /// Makes every append since the last call durable. Called at each sync point, after
    /// a batch and before its held messages are sent. An error stops the service: its
    /// memory has moved on past its files, and it recovers from them when it starts
    /// again. The default does nothing.
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Decodes a frame that `sender` sent and hands it to `service`. A frame that does not
/// decode, or whose header names a sender other than the one it came from, is dropped.
pub fn deliver<S: Service + ?Sized>(
    service: &mut S,
    sender: NodeId,
    frame: &[u8],
    now: Time,
    out: &mut Outbox,
) {
    let Ok(frame) = decode_frame(frame) else {
        return;
    };
    if frame.from != sender {
        return;
    }
    service.handle(
        Envelope {
            from: frame.from,
            request_id: frame.request_id,
            message: frame.message,
        },
        now,
        out,
    );
}

/// Encodes and sends `messages`.
pub fn send_all<E: Endpoint + ?Sized>(endpoint: &E, messages: Vec<Outgoing>) {
    for m in messages {
        endpoint.send(m.to, encode_frame(m.request_id, endpoint.id(), &m.message));
    }
}

/// How the runner runs a service.
#[derive(Debug, Clone)]
pub struct RunSettings {
    /// How often the service ticks: once at the start, then whenever this has passed
    /// since the last tick, whether or not messages are arriving.
    pub tick_interval: Duration,
    /// The most frames in one batch.
    pub max_batch: usize,
    /// The most bytes of frames in one batch. A batch always takes at least one frame,
    /// and a frame that would take a batch past this starts the next one.
    pub max_batch_bytes: usize,
    /// Where the runner adds up what it does, if anywhere.
    pub stats: Option<RunStats>,
}

impl RunSettings {
    /// Ticks every `tick_interval`, batches of up to 256 frames and 8 MiB, and no
    /// counters.
    pub fn new(tick_interval: Duration) -> Self {
        Self {
            tick_interval,
            max_batch: 256,
            max_batch_bytes: 8 << 20,
            stats: None,
        }
    }
}

/// Runs `service` on `endpoint` until the endpoint is closed, or until a sync fails,
/// which returns the error.
///
/// Each turn it waits for a frame or for the next tick, takes the frames already
/// waiting up to the batch's bounds, and hands them to the service one at a time,
/// sending each handler's immediate messages as it returns. If a tick is then due, it
/// first takes and handles the frames that arrived meanwhile, still within the bounds,
/// so that a service that was slow sees what is waiting for it before it notices the
/// time. Then it ticks, syncs, and sends the batch's held messages in the order they
/// were produced. A failed sync sends none of them.
pub fn run<S: Service + ?Sized, E: Endpoint + ?Sized>(
    service: &mut S,
    endpoint: &E,
    settings: &RunSettings,
) -> io::Result<()> {
    let uncounted = RunStats::new();
    let stats = settings.stats.as_ref().unwrap_or(&uncounted);
    let tick_interval = settings.tick_interval.max(Duration::from_millis(1));
    let mut out = Outbox::new();
    let mut batch = Batch::new(settings);
    // The batch's held messages, each with when its handler returned.
    let mut held: Vec<(Instant, Outgoing)> = Vec::new();
    let mut next_tick = endpoint.now();
    loop {
        if batch.carried.is_none() {
            let now = endpoint.now();
            let wait = if now < next_tick {
                next_tick.since(now)
            } else {
                Duration::ZERO
            };
            match endpoint.recv(wait) {
                Some(frame) => batch.carried = Some(frame),
                None if endpoint.is_closed() => return Ok(()),
                None => {}
            }
        }
        let started = Instant::now();
        batch.start();
        loop {
            let frames = batch.fill(endpoint);
            if frames.is_empty() {
                break;
            }
            for (sender, frame) in frames {
                let handling = Instant::now();
                deliver(service, sender, &frame, endpoint.now(), &mut out);
                let handled = handling.elapsed();
                let immediate = out.take_immediate();
                let sent = immediate.len();
                send_all(endpoint, immediate);
                let returned = Instant::now();
                held.extend(out.take().into_iter().map(|m| (returned, m)));
                // The kind byte follows the version byte in the header.
                stats.record_frame(frame.get(1).copied(), handled, sent);
            }
            if endpoint.now() < next_tick {
                break;
            }
        }
        let now = endpoint.now();
        if now >= next_tick {
            let ticking = Instant::now();
            service.tick(now, &mut out);
            let ticked = ticking.elapsed();
            let immediate = out.take_immediate();
            let sent = immediate.len();
            send_all(endpoint, immediate);
            let returned = Instant::now();
            held.extend(out.take().into_iter().map(|m| (returned, m)));
            stats.record_tick(ticked, sent);
            next_tick = now.after(tick_interval);
        }
        let syncing = Instant::now();
        // On failure the held messages are dropped with the error.
        service.sync()?;
        let synced = syncing.elapsed();
        let mut waits = Vec::with_capacity(held.len());
        for (returned, m) in held.drain(..) {
            waits.push(returned.elapsed());
            endpoint.send(m.to, encode_frame(m.request_id, endpoint.id(), &m.message));
        }
        stats.record_batch(batch.frames, synced, &waits, started.elapsed());
    }
}

/// The frames of one batch, taken within its bounds.
struct Batch {
    max_frames: usize,
    max_bytes: usize,
    /// A frame taken from the endpoint that did not fit in the batch it was taken
    /// for. It starts the next one.
    carried: Option<(NodeId, Vec<u8>)>,
    frames: usize,
    bytes: usize,
}

impl Batch {
    fn new(settings: &RunSettings) -> Self {
        Self {
            max_frames: settings.max_batch.max(1),
            max_bytes: settings.max_batch_bytes,
            carried: None,
            frames: 0,
            bytes: 0,
        }
    }

    fn start(&mut self) {
        self.frames = 0;
        self.bytes = 0;
    }

    /// Takes the carried frame and then the frames already waiting, while they fit.
    /// The first frame of a batch always fits.
    fn fill<E: Endpoint + ?Sized>(&mut self, endpoint: &E) -> Vec<(NodeId, Vec<u8>)> {
        let mut taken = Vec::new();
        while self.frames < self.max_frames {
            let frame = match self.carried.take() {
                Some(frame) => frame,
                None => match endpoint.recv(Duration::ZERO) {
                    Some(frame) => frame,
                    None => break,
                },
            };
            if self.frames > 0 && self.bytes + frame.1.len() > self.max_bytes {
                self.carried = Some(frame);
                break;
            }
            self.frames += 1;
            self.bytes += frame.1.len();
            taken.push(frame);
        }
        taken
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Answers every ping and counts its ticks.
    #[derive(Debug, Default)]
    pub(crate) struct Echo {
        pub(crate) pings: u64,
        pub(crate) ticks: u64,
    }

    impl Service for Echo {
        fn handle(&mut self, envelope: Envelope, _now: Time, out: &mut Outbox) {
            if let Message::Ping { token } = envelope.message {
                self.pings += 1;
                out.reply(&envelope, Message::Pong { token });
            }
        }

        fn tick(&mut self, _now: Time, _out: &mut Outbox) {
            self.ticks += 1;
        }
    }

    #[test]
    fn deliver_drops_bad_frames_and_forged_senders() {
        let mut echo = Echo::default();
        let mut out = Outbox::new();
        let ping = encode_frame(5, NodeId(9), &Message::Ping { token: 1 });

        deliver(
            &mut echo,
            NodeId(9),
            &ping[..ping.len() - 1],
            Time(0),
            &mut out,
        );
        deliver(&mut echo, NodeId(8), &ping, Time(0), &mut out);
        assert!(out.is_empty());

        deliver(&mut echo, NodeId(9), &ping, Time(0), &mut out);
        assert_eq!(
            out.take(),
            vec![Outgoing {
                to: NodeId(9),
                request_id: 5,
                message: Message::Pong { token: 1 },
            }]
        );
    }
}
