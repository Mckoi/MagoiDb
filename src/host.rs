//! Starting and stopping worker threads for services.
//!
//! A service never blocks, so work that waits, such as a merge function or a large
//! file read, runs on a worker thread that the service talks to only by messages. A
//! service cannot create a thread itself, because that differs between networks, so
//! it asks a [`WorkerHost`]: [`LocalHost`] on a [`LocalNetwork`], and the simulator's
//! host in the tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::transport::{Endpoint, LocalEndpoint, LocalNetwork};
use crate::wire::NodeId;

/// Starts and stops worker threads for a service. A service cannot create a thread
/// itself, because that differs between networks.
///
/// The service calls the host from inside a handler, so neither call may wait.
pub trait WorkerHost {
    type Endpoint: Endpoint + Send + 'static;

    /// Starts a thread running `body`, which is given two fresh endpoints. Returns the
    /// address of the first. The second's is the next one.
    fn start(&self, body: Box<dyn FnOnce(Self::Endpoint, Self::Endpoint) + Send>) -> NodeId;

    /// Closes the worker's endpoints. Its waits then end at once and it returns. Does
    /// not wait for the thread to finish.
    fn stop(&self, worker: NodeId);
}

/// The first address a [`LocalHost`] gives out.
const FIRST_WORKER_ADDRESS: u64 = 1 << 32;

/// A [`WorkerHost`] that runs each worker on a thread of a [`LocalNetwork`].
#[derive(Debug, Clone)]
pub struct LocalHost {
    network: LocalNetwork,
    next: Arc<AtomicU64>,
}

impl LocalHost {
    /// A host for `network`. Hosts that share a network must share the counter of
    /// addresses: clone one host, or make each with [`with_counter`](Self::with_counter).
    pub fn new(network: LocalNetwork) -> Self {
        Self::with_counter(network, Arc::new(AtomicU64::new(FIRST_WORKER_ADDRESS)))
    }

    pub fn with_counter(network: LocalNetwork, next: Arc<AtomicU64>) -> Self {
        Self { network, next }
    }
}

impl WorkerHost for LocalHost {
    type Endpoint = LocalEndpoint;

    fn start(&self, body: Box<dyn FnOnce(LocalEndpoint, LocalEndpoint) + Send>) -> NodeId {
        let first = NodeId(self.next.fetch_add(2, Ordering::Relaxed));
        let a = self.network.endpoint(first);
        let b = self.network.endpoint(NodeId(first.0 + 1));
        std::thread::spawn(move || body(a, b));
        first
    }

    fn stop(&self, worker: NodeId) {
        self.network.close(worker);
        self.network.close(NodeId(worker.0 + 1));
    }
}
