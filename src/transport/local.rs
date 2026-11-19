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
mod tests;
