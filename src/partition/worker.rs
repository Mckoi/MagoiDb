//! The merge worker: a thread with a blocking loop, its own block client and its own
//! tree, that runs one partition's merge function for the log service.
//!
//! The two talk only by messages: [`Evaluate`](Message::Evaluate) and
//! [`Verdict`](Message::Verdict). The log service never waits for a worker, and a
//! worker never waits for the log service or for another worker. A worker's only
//! waits are its own block reads and writes, each bounded by the block client's
//! timeouts, and a job that runs past `evaluate_timeout` answers
//! [`Failed`](Outcome::Failed).

use std::time::Duration;

use super::merge::{Decision, MergeFunction, Proposal};
use crate::block_store::{BlockKey, BlockStore, ClientConfig, ClusterBlockStore};
use crate::btree::{BTree, BTreeConfig, Snapshot};
use crate::transport::Endpoint;
use crate::wire::{Message, NodeId, Outcome, decode_frame, encode_frame};

/// What a worker needs besides its endpoints.
pub(crate) struct WorkerSetup<S: BlockStore> {
    /// The lookup service, for the block client.
    pub(crate) lookup: NodeId,
    /// The partition's group. Merged trees are written to its blocks.
    pub(crate) group: u32,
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
            between,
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
                    between: between.map(|roots| roots.into_iter().map(snapshot).collect()),
                };
                let outcome = match &mut tree {
                    Some(tree) => {
                        tree.store().begin_work(setup.group);
                        evaluate(
                            &jobs,
                            tree,
                            function.as_mut(),
                            &job_proposal,
                            setup.evaluate_timeout,
                        )
                    }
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
fn evaluate<E: Endpoint>(
    clock: &E,
    tree: &mut BTree<ClusterBlockStore<E>>,
    function: &mut dyn MergeFunction<ClusterBlockStore<E>>,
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
            Ok(merged) => Outcome::Merged {
                root: merged.root().map(BlockKey::as_u128),
                oldest: tree.store().written().oldest,
            },
            Err(_) => Outcome::Failed,
        },
        Ok(Decision::Reject(reason)) => Outcome::Reject(reason),
        Err(_) => Outcome::Failed,
    };
    tree.discard();
    outcome
}
