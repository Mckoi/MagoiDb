//! The write set: a list of [`Change`]s, one for each record a commit changed, in the
//! encoding every model that declares record changes shares.

use super::Change;
use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError, RecordKey};
use crate::engine::{Connector, EditKind, Error, Tx};

impl Change {
    /// The kind byte and the value of an encoded entry.
    fn encoded(self) -> (u8, u64) {
        match self {
            Change::Replaced => (0, 0),
            Change::Appended { from } => (1, from),
            Change::Compacted { upto } => (2, upto),
        }
    }

    fn decoded(kind: u8, value: u64) -> Option<Self> {
        match kind {
            0 if value == 0 => Some(Change::Replaced),
            1 => Some(Change::Appended { from: value }),
            2 => Some(Change::Compacted { upto: value }),
            _ => None,
        }
    }
}

/// Bytes in one entry of a write set.
pub const WRITE_SET_ENTRY_BYTES: usize = 25;

/// A write set: one entry for each record, sorted by key, `[key u128][kind u8][value
/// u64]` little-endian, 25 bytes. Kind 0 is [`Change::Replaced`] with a value of 0,
/// kind 1 [`Change::Appended`] with `from`, and kind 2 [`Change::Compacted`] with
/// `upto`. A key given twice is written once: as given if both are the same, and as
/// `Replaced` if they differ, which merges only when the head did not change the
/// record.
pub fn encode_write_set(changes: &[(RecordKey, Change)]) -> Vec<u8> {
    let mut sorted = changes.to_vec();
    sorted.sort_by_key(|&(key, _)| key);
    let mut entries: Vec<(RecordKey, Change)> = Vec::with_capacity(sorted.len());
    for (key, change) in sorted {
        match entries.last_mut() {
            Some((last, kept)) if *last == key => {
                if *kept != change {
                    *kept = Change::Replaced;
                }
            }
            _ => entries.push((key, change)),
        }
    }
    let mut out = Vec::with_capacity(entries.len() * WRITE_SET_ENTRY_BYTES);
    for (key, change) in entries {
        let (kind, value) = change.encoded();
        out.extend_from_slice(&key.as_u128().to_le_bytes());
        out.push(kind);
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// Decodes a write set. `None` unless it is whole entries with keys in rising order,
/// each of a known kind, and a value of 0 for kind 0.
pub fn decode_write_set(bytes: &[u8]) -> Option<Vec<(RecordKey, Change)>> {
    let (chunks, rest) = bytes.as_chunks::<WRITE_SET_ENTRY_BYTES>();
    if !rest.is_empty() {
        return None;
    }
    let entries = chunks
        .iter()
        .map(|c| {
            let key = RecordKey::from_u128(u128::from_le_bytes(c[..16].try_into().unwrap()));
            let value = u64::from_le_bytes(c[17..].try_into().unwrap());
            Some((key, Change::decoded(c[16], value)?))
        })
        .collect::<Option<Vec<_>>>()?;
    entries
        .windows(2)
        .all(|w| w[0].0 < w[1].0)
        .then_some(entries)
}

/// Writes a write set into record `key` of a bare tree, replacing the one there: for
/// the tests and the load tool, which build proposals by hand. A model writes its own
/// through [`Edit::put`](crate::engine::Edit::put).
pub fn write_write_set<S: BlockStore>(
    tree: &mut BTree<S>,
    key: RecordKey,
    changes: &[(RecordKey, Change)],
) -> Result<(), BTreeError> {
    let len = tree.record_len(key)?;
    tree.replace(key, 0, len, &encode_write_set(changes))
}

/// The record changes of a transaction's edit log ([`Tx::edits`]), as a write set
/// declares them: [`Change::Replaced`] for a record changed in any way, and
/// [`Change::Appended`] or [`Change::Compacted`] with the record's length in the base,
/// which the edits did not need, read here: one walk each.
pub fn changes<C: Connector>(tx: &Tx<C>) -> Result<Vec<(RecordKey, Change)>, Error> {
    tx.edits()
        .map(|(key, kind)| {
            let change = match kind {
                EditKind::Changed => Change::Replaced,
                EditKind::Appended => Change::Appended {
                    from: tx.base_len(key)?,
                },
                EditKind::Compacted => Change::Compacted {
                    upto: tx.base_len(key)?,
                },
            };
            Ok((key, change))
        })
        .collect()
}
