//! The merge worker: a thread with a blocking loop, its own block client and its own
//! tree, that runs one partition's merge function for the log service.
//!
//! The two talk only by messages: [`Evaluate`](Message::Evaluate) and
//! [`Verdict`](Message::Verdict). The log service never waits for a worker, and a
//! worker never waits for the log service or for another worker. A worker's only
//! waits are its own block reads and writes, each bounded by the block client's
//! timeouts, and a job that runs past `evaluate_timeout` answers
//! [`Failed`](Outcome::Failed).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::merge::{Decision, MergeFunction, Proposal};
use crate::block_store::{BlockKey, BlockStore, ClientConfig, ClusterBlockStore};
use crate::btree::{BTree, BTreeConfig, Snapshot};
use crate::transport::{Endpoint, LocalEndpoint, LocalNetwork};
use crate::wire::{Message, NodeId, Outcome, decode_frame, encode_frame};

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

/// What a worker needs besides its endpoints.
pub(crate) struct WorkerSetup<S: BlockStore> {
    /// The lookup service, for the block client.
    pub(crate) lookup: NodeId,
    pub(crate) tree: BTreeConfig,
    pub(crate) client: ClientConfig,
    pub(crate) evaluate_timeout: Duration,
    pub(crate) function: Box<dyn MergeFunction<S>>,
}

/// The worker's loop: answers each `Evaluate` that arrives on `jobs`, until `jobs`
/// is closed. Its block client uses `blocks`, so a job can never be taken for the
/// reply to a block request.
pub(crate) fn run<E: Endpoint>(jobs: E, blocks: E, setup: WorkerSetup<ClusterBlockStore<E>>) {
    let store = ClusterBlockStore::new(blocks, setup.lookup, setup.client);
    let mut tree = BTree::open(store, None, setup.tree).ok();
    let mut function = setup.function;
    // The last job answered, which a repeated request is answered from.
    let mut last: Option<(u64, Outcome)> = None;
    loop {
        let Some((sender, frame)) = jobs.recv(Duration::from_secs(3600)) else {
            if jobs.is_closed() {
                return;
            }
            continue;
        };
        let Ok(frame) = decode_frame(&frame) else {
            continue;
        };
        let Message::Evaluate {
            job,
            base_index,
            base_root,
            head_index,
            head_root,
            proposal,
        } = frame.message
        else {
            continue;
        };
        if frame.from != sender {
            continue;
        }
        let outcome = match &last {
            Some((answered, outcome)) if *answered == job => outcome.clone(),
            _ => {
                let snapshot = |root: Option<u128>| Snapshot::at(root.map(BlockKey::from_u128));
                let job_proposal = Proposal {
                    base: (base_index, snapshot(base_root)),
                    head: (head_index, snapshot(head_root)),
                    proposal: snapshot(proposal),
                };
                let outcome = match &mut tree {
                    Some(tree) => evaluate(
                        &jobs,
                        tree,
                        function.as_mut(),
                        &job_proposal,
                        setup.evaluate_timeout,
                    ),
                    // The partition's caps make no valid tree.
                    None => Outcome::Failed,
                };
                if jobs.is_closed() {
                    return;
                }
                last = Some((job, outcome.clone()));
                outcome
            }
        };
        let verdict = Message::Verdict { job, outcome };
        jobs.send(sender, encode_frame(frame.request_id, jobs.id(), &verdict));
    }
}

/// Runs one job: reopens the tree at the head, asks the function, and flushes a merged
/// tree before answering, so that a log entry never names a root that cannot be read.
fn evaluate<E: Endpoint, S: BlockStore>(
    clock: &E,
    tree: &mut BTree<S>,
    function: &mut dyn MergeFunction<S>,
    job: &Proposal,
    timeout: Duration,
) -> Outcome {
    let started = clock.now();
    tree.reopen(job.head.1.root());
    let decision = function.evaluate(job, tree);
    let late = || clock.now() > started.after(timeout);
    let outcome = match decision {
        _ if late() => Outcome::Failed,
        Ok(Decision::Accept) if job.base_is_head() => Outcome::Accept,
        // Accepting a proposal built on an older entry would drop what was committed
        // since: a fault in the function.
        Ok(Decision::Accept) => Outcome::Failed,
        Ok(Decision::Merge) => match tree.flush() {
            Ok(_) if late() => Outcome::Failed,
            Ok(merged) => Outcome::Merged(merged.root().map(BlockKey::as_u128)),
            Err(_) => Outcome::Failed,
        },
        Ok(Decision::Reject(reason)) => Outcome::Reject(reason),
        Err(_) => Outcome::Failed,
    };
    tree.discard();
    outcome
}
