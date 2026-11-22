//! The entries between (`docs/schema-change-plan.md`, section 9): the roots of the
//! entries after a commit's base and before the head, which `Evaluate` carries to the
//! merge function, with no-op entries left out, after a change of primary, and over
//! the server's limit.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::support::{Session, cluster_setup, create, locate};
use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError};
use crate::partition::merge::{Decision, HeadOnly, MergeFunction, Proposal};
use crate::partition::{CommitError, Head};
use crate::transport::sim::SimConfig;

/// The roots of the entries between of each job, `None` where the job carried none.
type Seen = Arc<Mutex<Vec<Option<Vec<Option<u128>>>>>>;

/// A merge function that notes each job's roots between, and otherwise is
/// `HeadOnly`.
struct Recording(Seen);

impl<S: BlockStore> MergeFunction<S> for Recording {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        let roots = job.between.as_ref().map(|between| {
            between
                .iter()
                .map(|s| s.root().map(|r| r.as_u128()))
                .collect()
        });
        self.0.lock().unwrap().push(roots);
        HeadOnly.evaluate(job, tree)
    }
}

fn root(head: Head) -> Option<u128> {
    head.root.map(|r| r.as_u128())
}

/// A cluster of three members whose partitions of type "recording" note their jobs,
/// each `Evaluate` carrying up to `max_between` roots.
fn setup(name: &str, max_between: usize) -> (crate::test_support::SimCluster, Seen) {
    let seen: Seen = Arc::default();
    let noted = seen.clone();
    let c = cluster_setup(name, SimConfig::default(), 3, move |c| {
        c.partition_config.max_between = max_between;
        c.registry
            .register("recording", move || Box::new(Recording(noted.clone())));
    });
    (c, seen)
}

/// The last job's roots.
fn last(seen: &Seen) -> Option<Vec<Option<u128>>> {
    seen.lock().unwrap().last().cloned().expect("a job")
}

#[test]
fn a_job_carries_the_roots_between_its_base_and_the_head() {
    let (mut c, seen) = setup("between_roots", 64);
    create(&mut c, "db", "recording");
    let probe = c.endpoint();
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    let base = a.head;
    // On the head: no entries between.
    let c1 = a.commit(&[(1, b"one")]).unwrap();
    assert_eq!(last(&seen), Some(vec![]));
    // The primary stops: its successor begins its epoch with a no-op entry, which
    // repeats c1's root.
    let (_, _, primary) = locate(&probe, "db");
    let i = c
        .partition_servers
        .iter()
        .position(|&s| s == primary)
        .unwrap();
    c.stop_partition_server(i);
    c.network.run_for(Duration::from_secs(2));
    let (_, epoch, _) = locate(&probe, "db");
    assert_eq!(epoch, 2);
    let c2 = a.commit(&[(2, b"two")]).unwrap();
    assert_eq!(c2.index, c1.index + 2, "a no-op entry before it");
    let c3 = a.commit(&[(3, b"three")]).unwrap();
    // A commit from the first base: c1 and c2 between, the no-op left out, the head not
    // counted.
    b.head = base;
    b.tree.reopen(base.root);
    let stale = b.commit(&[(4, b"four")]);
    assert!(
        matches!(stale, Err(CommitError::Rejected { .. })),
        "{stale:?}"
    );
    assert_eq!(last(&seen), Some(vec![root(c1), root(c2)]));
    // From c1: only c2, since the no-op repeats c1's root.
    b.head = c1;
    b.tree.reopen(c1.root);
    b.commit(&[(5, b"five")]).unwrap_err();
    assert_eq!(last(&seen), Some(vec![root(c2)]));
    // From the no-op entry itself: c2.
    b.head = Head {
        index: c1.index + 1,
        root: c1.root,
    };
    b.commit(&[(6, b"six")]).unwrap_err();
    assert_eq!(last(&seen), Some(vec![root(c2)]));
    let _ = c3;
    c.start_partition_server(i);
}

#[test]
fn over_the_limit_a_job_carries_no_roots() {
    let (mut c, seen) = setup("between_limit", 2);
    create(&mut c, "db", "recording");
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    let base = a.head;
    let heads: Vec<Head> = (0..4).map(|k| a.commit(&[(k, b"x")]).unwrap()).collect();
    // Three entries between the base and the head: over the limit of two.
    b.head = base;
    b.tree.reopen(base.root);
    b.commit(&[(9, b"y")]).unwrap_err();
    assert_eq!(last(&seen), None);
    // Two: at the limit.
    b.head = heads[0];
    b.tree.reopen(heads[0].root);
    b.commit(&[(9, b"y")]).unwrap_err();
    assert_eq!(last(&seen), Some(vec![root(heads[1]), root(heads[2])]));
}

/// The most roots the settings allow fit in one frame, each 17 bytes, and one more is
/// refused.
#[test]
fn the_most_roots_between_fit_in_a_frame() {
    use crate::partition::PartitionServerConfig;
    use crate::wire::{MAX_FRAME, Message, NodeId, encode_frame};
    let mut config = PartitionServerConfig::default();
    assert_eq!(config.validate(), Ok(()));
    let most = (crate::wire::MAX_PAYLOAD - 128) / 17;
    config.max_between = most;
    assert_eq!(config.validate(), Ok(()));
    let evaluate = Message::Evaluate {
        job: u64::MAX,
        base_index: u64::MAX,
        base_root: Some(u128::MAX),
        head_index: u64::MAX,
        head_root: Some(u128::MAX),
        proposal: Some(u128::MAX),
        between: Some(vec![Some(u128::MAX); most]),
    };
    assert!(encode_frame(u64::MAX, NodeId(u64::MAX), &evaluate).len() <= MAX_FRAME);
    config.max_between = most + 1;
    assert!(config.validate().is_err());
}
