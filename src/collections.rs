//! Collections, each stored in one record of a partition, built on the public calls of
//! [`engine`](crate::engine) and on nothing below them (`docs/collections-plan.md`).

mod codec;
mod delimited;
mod error;
mod fixed_list;
mod queue;
mod sorted;
mod strings;

#[cfg(test)]
mod tests;

pub use codec::{FixedWidth, SevenBitKey};
pub use delimited::{DEFAULT_MAX_ENTRY_LEN, DelimitedList, Entries, EntrySearch};
pub use error::Error;
pub use fixed_list::{FixedIter, FixedList, Search};
pub use queue::{AppendLog, Queue, Sequence};
pub use sorted::{SortedList, SortedMap, SortedSet};
pub use strings::{
    AsciiCaseInsensitive, Bytewise, CollatedStringList, CollatedStringSet, Collation,
    FixedKeyStringMap, StringEntries, StringStringMap,
};
