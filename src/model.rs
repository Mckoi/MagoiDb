//! The model library: what every data model shares (`docs/data-model-plan.md`).
//!
//! A data model owns a partition type: it lays out the key space, gives its client an
//! API made for one kind of work, and supplies its type's merge function. The library
//! gives model code one interface on both sides of a commit. On the client it runs on
//! a transaction ([`engine::Tx`](crate::engine::Tx)); in the merge it runs on a
//! [`Merge`], which wraps the tree a merge function is given, and reads the base, the
//! head and the proposal through an [`At`]. Both sides are a
//! [`Snapshot`](crate::engine::Snapshot) and an [`Edit`](crate::engine::Edit), so a
//! constraint is written once and checked on each side.
//!
//! Beside that interface it has the record-level merge of a list of [`Change`]s
//! ([`Merge::check`] and [`Merge::apply`]) and its write set's encoding, and [`Stop`],
//! which turns what model code returns into a merge function's answer. It has the
//! operation log, a record of what a transaction did ([`Log`]), and the replay of it on
//! the head ([`replay`]). For a model that runs a commit loop it has the waits between
//! attempts ([`Backoff`]) and the test of whether to try again
//! ([`worth_another_attempt`]). The models in the library are [`named`], the reference
//! model, and [`tables`], tables of typed rows with indexes, merged row by row
//! (`docs/table-model-plan.md`).

mod log;
mod merge;
pub mod named;
mod retry;
pub mod tables;
mod write_set;

#[cfg(test)]
mod tests;

use std::ops::RangeInclusive;

pub use log::{Entry, EntryTooLong, Log, MAX_LOG_ENTRY, Replayed, read_log, replay};
pub use merge::{At, Change, Landed, Merge, Step, Stop};
pub use retry::{Backoff, worth_another_attempt};
pub use write_set::{
    WRITE_SET_ENTRY_BYTES, changes, decode_write_set, encode_write_set, write_write_set,
};

use crate::block_store::BlockStore;
use crate::btree::RecordKey;
use crate::partition::merge::{MergeFunction, Registry};

/// The record keys a model may reserve for its metadata: the top 65,536, whose upper
/// 112 bits are all ones. No layer below the models enforces it, so a model may lay
/// out its keys otherwise; it is a shared representation, so that tools reading
/// several types can tell data from metadata.
pub const SYSTEM_KEYS: RangeInclusive<u128> = (u128::MAX - 0xFFFF)..=u128::MAX;

/// Whether `key` is one of the [`SYSTEM_KEYS`].
pub fn is_system_key(key: RecordKey) -> bool {
    SYSTEM_KEYS.contains(&key.as_u128())
}

/// A data model, as the partition servers see it: a type string and a merge function.
/// Its handle, what its client uses, is the model's own.
pub trait Model {
    /// The partition type the model owns.
    const KIND: &'static str;

    /// The type's merge function.
    fn merge_function<S: BlockStore + 'static>() -> Box<dyn MergeFunction<S>>;
}

/// Registers `M`'s merge function under its type.
pub fn register<M: Model + 'static>(registry: &mut Registry<impl BlockStore + 'static>) {
    registry.register(M::KIND, M::merge_function);
}

/// A registry with every model of this crate: [`named`], and [`tables`] with the
/// library's collations.
pub fn registry<S: BlockStore + 'static>() -> Registry<S> {
    let mut registry = Registry::new();
    register::<named::Named>(&mut registry);
    register::<tables::Tables>(&mut registry);
    registry
}
