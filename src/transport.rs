//! Moving frames between services.
//!
//! An [`Endpoint`] is one node's connection to the network. [`LocalNetwork`] connects
//! threads of one process through channels. The tests also have `SimNetwork`, which
//! runs every service on the calling thread under a seeded schedule that can drop,
//! delay, duplicate and reorder frames.

use std::sync::Arc;
use std::time::Duration;

use crate::wire::{NodeId, Time};

mod local;
#[cfg(test)]
pub(crate) mod sim;

pub use local::{LocalEndpoint, LocalNetwork};

/// One node's connection to the network.
pub trait Endpoint {
    /// This node's address.
    fn id(&self) -> NodeId;

    /// The network's current time.
    fn now(&self) -> Time;

    /// Sends a frame. It never blocks and never reports whether the frame arrived: a
    /// sender learns that only from a reply.
    fn send(&self, to: NodeId, frame: Vec<u8>);

    /// Waits up to `timeout` for a frame, and returns it with the node that sent it.
    fn recv(&self, timeout: Duration) -> Option<(NodeId, Vec<u8>)>;

    /// Whether the endpoint has been closed, so nothing more will arrive.
    fn is_closed(&self) -> bool;

    /// A handle another thread can use to make a [`recv`](Self::recv) that waits on
    /// this endpoint return `None` before its timeout, as the runner's sync thread
    /// does when a job is done. A `recv` with a zero timeout is not woken. The default
    /// does nothing.
    fn waker(&self) -> Waker {
        Waker::none()
    }
}

/// Wakes a `recv` that waits on one endpoint, from any thread. See
/// [`Endpoint::waker`].
#[derive(Clone)]
pub struct Waker(Option<Arc<dyn Fn() + Send + Sync>>);

impl Waker {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(wake)))
    }

    /// A waker that does nothing.
    pub fn none() -> Self {
        Self(None)
    }

    pub fn wake(&self) {
        if let Some(wake) = &self.0 {
            wake();
        }
    }
}

impl std::fmt::Debug for Waker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "Waker"
        } else {
            "Waker(none)"
        })
    }
}
