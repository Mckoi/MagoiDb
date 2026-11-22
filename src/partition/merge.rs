//! Merge functions: the code that approves, merges or rejects a proposal. Each
//! partition's type selects one.
//!
//! A function works from three trees: the base the client built on, the head and the
//! proposal, and may read the entries between the base and the head, whose roots the
//! job carries up to the server's limit (`docs/schema-change-plan.md`, section 9). The
//! functions of the data models, and what they share, are in
//! [`model`](crate::model): this layer knows no type but [`HeadOnly`].

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError, Snapshot};
use crate::wire::CommitRejection;

/// One job: a proposal and the two trees it is judged against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// The entry the client built on: its index and its tree.
    pub base: (u64, Snapshot),
    /// The head: the last committed entry.
    pub head: (u64, Snapshot),
    /// The root the client asks to have added.
    pub proposal: Snapshot,
    /// The tree of each entry after the base and before the head, oldest first,
    /// leaving out an entry whose root is the root before it (a no-op entry is one), or
    /// `None` if there were more than the partition server sends
    /// ([`PartitionServerConfig::max_between`](crate::partition::PartitionServerConfig::max_between)).
    pub between: Option<Vec<Snapshot>>,
}

impl Proposal {
    /// Whether the base is the head: whether they have the same root. A no-op entry
    /// repeats the root before it, so a base just under one is still the head.
    pub fn base_is_head(&self) -> bool {
        self.base.1 == self.head.1
    }
}

/// A merge function's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Take the proposal's root as it is. Legal only when the base is the head:
    /// otherwise it would drop everything committed since the base, and the worker
    /// turns it into a failure.
    Accept,
    /// Take the tree the function has built on the head.
    Merge,
    Reject(CommitRejection),
}

/// The code a partition's type runs on every commit, on the primary's worker.
pub trait MergeFunction<S: BlockStore>: Send {
    /// `tree` is open at the head. The function reads any of the three snapshots
    /// through it with the `_at` calls, and edits it to build a merged tree.
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError>;
}

/// The default function: accepts a proposal built on the head, and rejects every
/// other as [`CommitRejection::Stale`]. It never merges, so it is safe for any type.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeadOnly;

impl<S: BlockStore> MergeFunction<S> for HeadOnly {
    fn evaluate(&mut self, job: &Proposal, _tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        Ok(if job.base_is_head() {
            Decision::Accept
        } else {
            Decision::Reject(CommitRejection::Stale)
        })
    }
}

/// Makes a merge function for a partition.
pub type Factory<S> = Arc<dyn Fn() -> Box<dyn MergeFunction<S>> + Send + Sync>;

/// The merge functions a partition server knows, by type. A type it has no function
/// for gets [`HeadOnly`].
pub struct Registry<S: BlockStore> {
    factories: BTreeMap<String, Factory<S>>,
}

impl<S: BlockStore + 'static> Registry<S> {
    /// A registry with no types: every partition gets [`HeadOnly`] until one is
    /// registered. [`model::registry`](crate::model::registry) gives one with every
    /// model of this crate.
    pub fn new() -> Self {
        Self {
            factories: BTreeMap::new(),
        }
    }

    /// Sets the function for `kind`.
    pub fn register(
        &mut self,
        kind: &str,
        factory: impl Fn() -> Box<dyn MergeFunction<S>> + Send + Sync + 'static,
    ) {
        self.factories.insert(kind.to_string(), Arc::new(factory));
    }

    /// The factory for `kind`.
    pub fn factory(&self, kind: &str) -> Factory<S> {
        self.factories
            .get(kind)
            .cloned()
            .unwrap_or_else(|| Arc::new(|| Box::new(HeadOnly)))
    }
}

impl<S: BlockStore> Clone for Registry<S> {
    fn clone(&self) -> Self {
        Self {
            factories: self.factories.clone(),
        }
    }
}

impl<S: BlockStore + 'static> Default for Registry<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: BlockStore> std::fmt::Debug for Registry<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("kinds", &self.factories.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[cfg(test)]
mod tests;
