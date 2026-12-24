//! The sweeper of a system in one process: its threads on a [`LocalNetwork`].

use std::io;
use std::path::Path;
use std::thread::JoinHandle;
use std::time::Duration;

use super::collector::{self, CollectorSetup};
use super::marker::{self, MarkerSetup};
use super::{ReclaimConfig, Space};
use crate::block_store::ClientConfig;
use crate::partition::PartitionClientConfig;
use crate::service::names;
use crate::transport::{Endpoint, LocalNetwork};
use crate::wire::{Message, NodeId, Sweep, decode_frame, encode_frame};

/// A running sweeper. It stops when it is dropped, which must come before the services it
/// asks are stopped.
#[derive(Debug)]
pub struct Sweeper {
    network: LocalNetwork,
    collector: NodeId,
    /// The addresses of all its threads.
    ids: Vec<NodeId>,
    threads: Vec<JoinHandle<()>>,
}

impl Sweeper {
    /// Starts the markers and the collector that leads them. Their addresses start at
    /// `first`: one for the collector, and three for each marker. `dir` is the directory of
    /// their files, which is made if it is missing.
    ///
    /// `blocks` and `partitions` are the settings of each marker's clients.
    pub fn start(
        network: &LocalNetwork,
        first: NodeId,
        dir: &Path,
        config: &ReclaimConfig,
        blocks: &ClientConfig,
        partitions: &PartitionClientConfig,
    ) -> io::Result<Self> {
        names::create_dirs_synced(dir)?;
        let mut sweeper = Self {
            network: network.clone(),
            collector: first,
            ids: vec![first],
            threads: Vec::new(),
        };
        let mut markers = Vec::new();
        for i in 0..config.markers as u64 {
            let ids = [1, 2, 3].map(|n| NodeId(first.0 + 3 * i + n));
            let [jobs, to_blocks, to_partitions] = ids.map(|id| network.endpoint(id));
            let setup = MarkerSetup {
                lookup: NodeId::LOOKUP,
                dir: dir.to_path_buf(),
                memory: config.memory,
                blocks: blocks.clone(),
                partitions: PartitionClientConfig {
                    // A partition that does not answer waits for the next look.
                    commit_timeout: partitions.request_timeout,
                    ..partitions.clone()
                },
            };
            sweeper.ids.extend(ids);
            markers.push(jobs.id());
            sweeper.threads.push(std::thread::spawn(move || {
                marker::run(jobs, to_blocks, to_partitions, setup);
            }));
        }
        let setup = CollectorSetup {
            lookup: NodeId::LOOKUP,
            markers,
            dir: dir.to_path_buf(),
            config: config.clone(),
        };
        let endpoint = network.endpoint(first);
        sweeper.threads.push(std::thread::spawn(move || {
            collector::run(endpoint, setup);
        }));
        Ok(sweeper)
    }

    /// Where it takes requests for its reports, unless it has stopped by itself.
    pub fn address(&self) -> Option<NodeId> {
        let collector = self.threads.last()?;
        (!collector.is_finished()).then_some(self.collector)
    }

    /// Asks the sweeper from `endpoint` what the stored bytes are used for. With `fresh` it
    /// looks at everything again first, however long that takes.
    pub fn space(&self, endpoint: &impl Endpoint, fresh: bool) -> io::Result<Space> {
        match ask(endpoint, || self.address(), Sweep::GetSpace { fresh })? {
            Sweep::Space(space) => Ok(space),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

/// Sends `sweep` to the sweeper at `address` from `endpoint`, which has asked nothing before,
/// and waits for the answer as long as the sweeper runs. A [`Sweep::Failed`] is an error.
pub(crate) fn ask(
    endpoint: &impl Endpoint,
    address: impl Fn() -> Option<NodeId>,
    sweep: Sweep,
) -> io::Result<Sweep> {
    let stopped = || io::Error::new(io::ErrorKind::BrokenPipe, "the sweeper has stopped");
    let message = Message::Sweep(Box::new(sweep));
    let frame = encode_frame(1, endpoint.id(), &message);
    endpoint.send(address().ok_or_else(stopped)?, frame);
    loop {
        let received = endpoint.recv(Duration::from_secs(1));
        let frame = received.and_then(|(_, frame)| decode_frame(&frame).ok());
        if let Some(Message::Sweep(answer)) = frame.map(|f| f.message) {
            return match *answer {
                Sweep::Failed(why) => Err(io::Error::other(why)),
                answer => Ok(answer),
            };
        }
        if endpoint.is_closed() || address().is_none() {
            return Err(stopped());
        }
    }
}

impl Drop for Sweeper {
    fn drop(&mut self) {
        for &id in &self.ids {
            self.network.close(id);
        }
        for thread in self.threads.drain(..) {
            // A thread that panicked has already stopped.
            let _ = thread.join();
        }
    }
}
