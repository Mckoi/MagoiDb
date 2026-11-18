//! Services and the loop that runs one.
//!
//! A [`Service`] owns its state and sees the world only through messages: it is given
//! one message and the current time, changes its state, and leaves the messages it
//! wants sent in an [`Outbox`]. It never waits for another service and never reads a
//! clock. Work that spans several messages is kept as state, and timeouts are noticed
//! in [`tick`](Service::tick). So the same service code runs on its own thread over a
//! [`LocalNetwork`](crate::transport::LocalNetwork) and inside a single-threaded,
//! seeded simulation in the tests.

use std::time::Duration;

use crate::transport::Endpoint;
use crate::wire::{Message, NodeId, Time, decode_frame, encode_frame};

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

/// The messages one call of a service wants sent, in order.
#[derive(Debug, Default)]
pub struct Outbox {
    messages: Vec<Outgoing>,
}

impl Outbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sends a request. The service chooses `request_id` and matches replies by it.
    pub fn send(&mut self, to: NodeId, request_id: u64, message: Message) {
        self.messages.push(Outgoing {
            to,
            request_id,
            message,
        });
    }

    /// Answers `request`.
    pub fn reply(&mut self, request: &Envelope, message: Message) {
        self.send(request.from, request.request_id, message);
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Takes every message, leaving the outbox empty.
    pub fn take(&mut self) -> Vec<Outgoing> {
        std::mem::take(&mut self.messages)
    }
}

/// A service: a state machine driven by messages and the passing of time.
pub trait Service {
    /// Handles one message that arrived at `now`.
    fn handle(&mut self, envelope: Envelope, now: Time, out: &mut Outbox);

    /// Called every tick interval, so the service can notice timeouts.
    fn tick(&mut self, now: Time, out: &mut Outbox);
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

/// Encodes and sends everything in `out`.
pub fn send_all<E: Endpoint + ?Sized>(endpoint: &E, out: &mut Outbox) {
    for m in out.take() {
        endpoint.send(m.to, encode_frame(m.request_id, endpoint.id(), &m.message));
    }
}

/// Runs `service` on `endpoint` until the endpoint is closed.
///
/// It ticks once at the start and then whenever `tick_interval` has passed since the
/// last tick, whether or not messages are arriving.
pub fn run<S: Service + ?Sized, E: Endpoint + ?Sized>(
    service: &mut S,
    endpoint: &E,
    tick_interval: Duration,
) {
    let mut out = Outbox::new();
    let mut next_tick = endpoint.now();
    loop {
        let now = endpoint.now();
        if now >= next_tick {
            service.tick(now, &mut out);
            send_all(endpoint, &mut out);
            next_tick = now.after(tick_interval.max(Duration::from_millis(1)));
        }
        let wait = next_tick.since(endpoint.now());
        match endpoint.recv(wait) {
            Some((sender, frame)) => {
                deliver(service, sender, &frame, endpoint.now(), &mut out);
                send_all(endpoint, &mut out);
            }
            None if endpoint.is_closed() => return,
            None => {}
        }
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
