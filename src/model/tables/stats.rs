//! Statistics (`docs/sql-statistics-plan.md`, sections 3 and 4): what an analysis kept
//! of a table, the codec of its record, and the analysis.
//!
//! **What is kept**: the table's rows, and for each index how many values its first
//! column had, its first two columns together, and so on. Two keys are one value where
//! the index's order makes them equal: TEXT by the column's collation, a NULL equal to
//! a NULL. Each number is at least the one before it and at most the rows; all are 0
//! for an empty table.
//!
//! **The record**, at [`stats_key`]`(table)`: the rows, seven bits to a byte; then for
//! each index the analysis saw, in id order, `[index id u16][columns u8]`, big-endian,
//! and a number a column, seven bits to a byte. A record that does not read so, or
//! whose numbers break the rule above, is [`Error::Malformed`]. An entry whose index
//! the schema no longer has is skipped when read: index ids are never used again.
//!
//! **Who writes it**: [`Tx::analyze`](super::Tx::analyze) alone. No insert, update or
//! delete touches it, so it is as the last analysis left it until the next: statistics
//! are a guess that ages.

use std::ops::Bound;

use super::index::Ix;
use super::schema::Collations;
use super::store::Shape;
use super::value::{Cell, get_varint, put_varint};
use super::{Error, Table, Value, stats_key};
use crate::btree::RecordKey;
use crate::engine::{self, Snapshot};

/// What an analysis found of a table, as it was then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statistics {
    rows: u64,
    /// Each index the analysis saw that the table's schema still has, in id order, by
    /// name, with its numbers.
    indexes: Vec<(String, Vec<u64>)>,
}

impl Statistics {
    /// The table's rows.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// For the index named `index`, how many values its first column had, its first
    /// two columns together, and so on, one number a column; `None` for an index the
    /// analysis did not see.
    pub fn values(&self, index: &str) -> Option<&[u64]> {
        self.indexes
            .iter()
            .find(|(name, _)| name == index)
            .map(|(_, values)| values.as_slice())
    }

    /// Statistics as a test gives them to the SQL planner: the rows, and each index's
    /// numbers by name.
    #[cfg(test)]
    pub(crate) fn given(rows: u64, indexes: &[(&str, &[u64])]) -> Self {
        Self {
            rows,
            indexes: (indexes.iter())
                .map(|(name, values)| (name.to_string(), values.to_vec()))
                .collect(),
        }
    }

    /// The statistics of `table` from what its record holds: the entries of indexes
    /// the schema no longer has left out. An entry of an index the schema has, with
    /// another number of columns, is [`Error::Malformed`].
    fn of(table: &Table, kept: Kept) -> Result<Self, engine::Error> {
        let mut indexes = Vec::new();
        for (id, values) in kept.indexes {
            let Some(index) = table.schema.indexes.iter().find(|i| i.id == id) else {
                continue;
            };
            if index.positions.len() != values.len() {
                return Err(Error::malformed(
                    stats_key(table.id),
                    "an index's statistics of another number of columns",
                ));
            }
            indexes.push((index.def.name().to_string(), values));
        }
        Ok(Self {
            rows: kept.rows,
            indexes,
        })
    }
}

/// What a statistics record holds: the rows, and each index's numbers by id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kept {
    pub(crate) rows: u64,
    pub(crate) indexes: Vec<(u16, Vec<u64>)>,
}

impl Kept {
    /// The record's bytes.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put_varint(self.rows, &mut out);
        for (id, values) in &self.indexes {
            out.extend_from_slice(&id.to_be_bytes());
            out.push(u8::try_from(values.len()).expect("an index has at most 255 columns"));
            for &n in values {
                put_varint(n, &mut out);
            }
        }
        out
    }

    /// What `bytes`, the record at `key`, holds. [`Error::Malformed`] where they do not
    /// read as [`encode`](Self::encode) writes them: an entry cut short, ids not in
    /// ascending order, an entry of no columns, or numbers that fall or pass the rows.
    pub(crate) fn decode(key: RecordKey, mut bytes: &[u8]) -> Result<Self, engine::Error> {
        let bad = |why| Error::malformed(key, why);
        let rows = get_varint(&mut bytes).ok_or_else(|| bad("statistics without their rows"))?;
        let mut indexes: Vec<(u16, Vec<u64>)> = Vec::new();
        while !bytes.is_empty() {
            let [a, b, columns, ..] = *bytes else {
                return Err(bad("an index's statistics cut short"));
            };
            bytes = &bytes[3..];
            let id = u16::from_be_bytes([a, b]);
            if indexes.last().is_some_and(|&(last, _)| last >= id) {
                return Err(bad("statistics of indexes out of order"));
            }
            if columns == 0 {
                return Err(bad("an index's statistics of no columns"));
            }
            let mut values = Vec::with_capacity(usize::from(columns));
            for _ in 0..columns {
                let n =
                    get_varint(&mut bytes).ok_or_else(|| bad("an index's statistics cut short"))?;
                if n > rows || values.last().is_some_and(|&last| n < last) {
                    return Err(bad("an index's values that fall or pass the rows"));
                }
                values.push(n);
            }
            indexes.push((id, values));
        }
        Ok(Self { rows, indexes })
    }
}

/// The statistics of `table` in `s`, `None` for a table never analysed. The handle has
/// been checked.
pub(crate) fn read<S: Snapshot>(s: &S, table: &Table) -> Result<Option<Statistics>, engine::Error> {
    let key = stats_key(table.id);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut s.record(key)?, &mut bytes)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    Statistics::of(table, Kept::decode(key, &bytes)?).map(Some)
}

/// The analysis of `table` in `s` (section 4): every row read once, keeping for each its
/// values in the columns any index names, a large value read whole; then each index the
/// set of collations can open walked slot by slot in its order, counting for each `k`
/// the slots whose first `k` values differ from the slot before's, by the index's
/// comparison. The rows are the count of the scan. An index whose collation `collations`
/// lacks gets no entry. The handle has been checked; `shape` is the table's.
pub(crate) fn analyze<S: Snapshot>(
    s: &S,
    table: &Table,
    shape: &Shape,
    collations: &Collations,
) -> Result<(Kept, Statistics), engine::Error> {
    let mut opened: Vec<Ix> = Vec::new();
    for stored in &table.schema.indexes {
        match Ix::of(table.id, &table.schema, stored, collations) {
            Ok(ix) => opened.push(ix),
            Err(Error::NoCollation(_)) => {}
            Err(err) => return Err(err.into()),
        }
    }
    // The slots any opened index names, in slot order, and each index's columns as
    // places in that list.
    let mut needed: Vec<usize> = opened.iter().flat_map(Ix::positions).collect();
    needed.sort_unstable();
    needed.dedup();
    let places: Vec<Vec<usize>> = opened
        .iter()
        .map(|ix| {
            ix.positions()
                .map(|p| needed.binary_search(&p).expect("listed above"))
                .collect()
        })
        .collect();
    // Every row's values in those slots, in row id order, as the scan gives them.
    let mut rows: Vec<(u64, Vec<Value>)> = Vec::new();
    let mut n = 0u64;
    for item in shape.scan(s, 0)? {
        let (row, stored) = item?;
        n += 1;
        if needed.is_empty() {
            continue;
        }
        let values = needed
            .iter()
            .map(|&p| match &stored.cells[p] {
                Cell::Value(value) => Ok(value.clone()),
                Cell::Large => shape.load_key(s, row, p),
            })
            .collect::<Result<Vec<_>, engine::Error>>()?;
        rows.push((row, values));
    }
    let mut indexes = Vec::new();
    for (ix, places) in opened.iter().zip(&places) {
        let mut values = vec![0u64; places.len()];
        let mut before: Option<&[Value]> = None;
        for id in ix.range(s, shape, Bound::Unbounded, Bound::Unbounded)? {
            let id = id?;
            let Ok(at) = rows.binary_search_by_key(&id, |(row, _)| *row) else {
                return Err(Error::malformed(
                    ix.key(),
                    "an index names a row the table lacks",
                ));
            };
            let here = rows[at].1.as_slice();
            // How many of the index's first columns this slot shares with the one
            // before: each `k` past them is a new value.
            let same = match before {
                None => 0,
                Some(before) => places
                    .iter()
                    .enumerate()
                    .take_while(|&(j, &place)| ix.equal_in(j, &before[place], &here[place]))
                    .count(),
            };
            for count in &mut values[same..] {
                *count += 1;
            }
            before = Some(here);
        }
        indexes.push((ix.id, values));
    }
    let kept = Kept { rows: n, indexes };
    let statistics = Statistics::of(table, kept.clone())?;
    Ok((kept, statistics))
}
