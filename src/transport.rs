//! Moving frames between services.
//!
//! An [`Endpoint`] is one node's connection to the network. [`LocalNetwork`] connects
//! threads of one process through channels. The tests also have `SimNetwork`, which
//! runs every service on the calling thread under a seeded schedule that can drop,
//! delay, duplicate and reorder frames.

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
}
