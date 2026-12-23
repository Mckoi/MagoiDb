//! The store: how a table's rows are kept. The handle and the merge reach rows through
//! [`Shape`] alone (get, put, remove and scan a row, over `Snapshot` and `Edit`), so a
//! second layout changes neither. One layout is built, [`Layout::Rows`]: the rows in row
//! id order, each entry as `value.rs` encodes it and ended by `0xFF`, in records of
//! about a leaf, *chunks* (`docs/chunked-rows-plan.md`).
//!
//! **Chunks.** A chunk is the record at [`chunk_key`]`(table, last)`, where `last` is a
//! fence: the highest row id the chunk may hold, which no change of its rows changes. It
//! holds the rows above the fence of the chunk before it, up to its own, so the chunk that
//! holds a row, or would, is the first record at or after the key of the row's id, and one
//! walk of the tree finds it. The last chunk's fence is `u64::MAX`. No chunk is empty; if
//! the last goes, the next row past every fence makes it again. Nothing relies on where the
//! cuts are, but on the fences alone.
//!
//! A chunk is read whole, and searched in memory. One over [`CHUNK_MAX`] bytes is cut, unless
//! it is one row: before a new row that is its last, so that rows arriving in order leave
//! full chunks; after a new row among others, so that the run of ids it belongs to goes on
//! in a chunk of its own; and about the middle for a row that grew. The part above keeps the
//! key, and the part below has the highest fence it can. A removal that leaves a chunk below
//! half the limit puts its rows in front of the next one's, where the two fit.
//!
//! **Large values.** A TEXT or BLOB value over [`INLINE_MAX`] bytes is always stored
//! large, at [`large_key`]`(table, column id, row id)`, a record that holds the value's
//! bytes and nothing else. If the row's entry is still over [`MAX_ROW`], its longest
//! inline TEXT and BLOB values (by their escaped length, the first column of the
//! longest first) are stored large too, until it fits; a row that does not fit with
//! every such value large is refused as [`Error::RowTooLong`]. An empty value is never
//! large, so a large value's record always exists. A value kept as it was, given as
//! [`Cell::Large`], stays large and its record is not touched.

use std::cmp::Ordering;
use std::fmt;
use std::io::Read;
use std::ops::Range;

use super::value::{
    Cell, ROW_ID_BYTES, Type, Value, decode_body, decode_body_of, decode_entry, decode_row_id,
    encode_body, encode_entry, escaped_len, row_id_bytes,
};
use super::{Error, INLINE_MAX, MAX_INDEXED, MAX_ROW, chunk_key, large_key, rows_keys};
use crate::engine::{self, BlockStore, Edit, Record, RecordKey, Snapshot};

/// The most bytes of a chunk that holds more than one row: the default leaf.
pub(crate) const CHUNK_MAX: usize = 4096;

/// The limit a [`Db`](super::Db) and a [`Tables`](super::Tables) begin with: [`CHUNK_MAX`],
/// and 64 in this crate's own tests, so that a table of a few rows has several chunks and
/// every test of tables crosses their cuts and joins.
pub(crate) const DEFAULT_CHUNK_MAX: usize = if cfg!(test) { 64 } else { CHUNK_MAX };

/// How a table's rows are stored: a property of the table, named in its schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    /// The rows in row id order, in chunks of about a leaf.
    Rows,
}

impl Layout {
    /// The layout's byte in a schema.
    pub(crate) fn code(self) -> u8 {
        match self {
            Layout::Rows => 0,
        }
    }

    pub(crate) fn from_code(code: u8) -> Option<Self> {
        (code == 0).then_some(Layout::Rows)
    }
}

/// A row as the store holds it: its version, and a cell for each slot, in slot order,
/// dropped columns' included; a slot the stored row lacks holds the column's fill
/// value, or NULL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stored {
    pub(crate) version: u32,
    pub(crate) cells: Vec<Cell>,
}

/// What the store needs of a table: its id, its layout, and its slots' column ids,
/// types and fill values, in slot order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shape {
    table: u32,
    layout: Layout,
    ids: Vec<u16>,
    types: Vec<Type>,
    /// Each slot's fill value: what a row written with fewer slots reads there.
    fills: Vec<Option<Value>>,
    /// The longest large value [`load`](Self::load) reads.
    most: u64,
    /// The most bytes of a chunk with more than one row.
    chunk_max: usize,
}

impl Shape {
    /// The shape of slots of these ids and types, with no fill values.
    pub(crate) fn new(table: u32, layout: Layout, columns: &[(u16, Type)]) -> Self {
        Self {
            table,
            layout,
            ids: columns.iter().map(|&(id, _)| id).collect(),
            types: columns.iter().map(|&(_, ty)| ty).collect(),
            fills: Vec::new(),
            most: u64::MAX,
            chunk_max: DEFAULT_CHUNK_MAX,
        }
    }

    /// The same shape, whose writes cut a chunk of more than `chunk_max` bytes. Only a write
    /// looks at it.
    pub(crate) fn cutting_at(self, chunk_max: usize) -> Self {
        Self { chunk_max, ..self }
    }

    /// The same shape, which loads no value longer than `most` ([`Error::ValueTooLong`]).
    pub(crate) fn loading(self, most: u64) -> Self {
        Self { most, ..self }
    }

    /// The same shape with a fill value, or none, for each slot.
    pub(crate) fn with_fills(self, fills: Vec<Option<Value>>) -> Self {
        debug_assert_eq!(fills.len(), self.types.len());
        Self { fills, ..self }
    }

    pub(crate) fn table(&self) -> u32 {
        self.table
    }

    /// The row's stored form, or `None` if the table has no such row.
    pub(crate) fn get<S: Snapshot>(
        &self,
        s: &S,
        row: u64,
    ) -> Result<Option<Stored>, engine::Error> {
        match self.layout {
            Layout::Rows => match self.find(s, row)? {
                Some((chunk, at)) => Ok(Some(self.decode(&chunk, at, row)?)),
                None => Ok(None),
            },
        }
    }

    /// The row's version and the cells of the slots `chosen`, in the order chosen, or `None`
    /// if the table has no such row: a cell not chosen is passed over
    /// (`docs/sql-new-reads-plan.md`, section 13).
    pub(crate) fn get_of<S: Snapshot>(
        &self,
        s: &S,
        row: u64,
        chosen: &[usize],
    ) -> Result<Option<Stored>, engine::Error> {
        match self.layout {
            Layout::Rows => match self.find(s, row)? {
                Some((chunk, at)) => match self.decode_any(&chunk, at, Some(chosen))? {
                    (id, stored) if id == row => Ok(Some(stored)),
                    _ => Err(Error::malformed(chunk.key, BAD_ENTRY)),
                },
                None => Ok(None),
            },
        }
    }

    /// The row's values, one for each slot, each large value read whole from its
    /// record, or `None` if the table has no such row. For the tests: the handle shows
    /// the live columns alone.
    #[cfg(test)]
    pub(crate) fn values<S: Snapshot>(
        &self,
        s: &S,
        row: u64,
    ) -> Result<Option<Vec<Value>>, engine::Error> {
        let Some(stored) = self.get(s, row)? else {
            return Ok(None);
        };
        Ok(Some(self.load_all(s, row, stored)?))
    }

    /// `stored`'s values, one for each slot, each large value read whole from its
    /// record. For the tests.
    #[cfg(test)]
    pub(crate) fn load_all<S: Snapshot>(
        &self,
        s: &S,
        row: u64,
        stored: Stored,
    ) -> Result<Vec<Value>, engine::Error> {
        stored
            .cells
            .into_iter()
            .enumerate()
            .map(|(i, cell)| match cell {
                Cell::Value(value) => Ok(value),
                Cell::Large => self.load(s, row, i),
            })
            .collect()
    }

    /// The large value of the column at `position` in `row`, read whole, for whoever asked for
    /// the row.
    pub(crate) fn load<S: Snapshot>(
        &self,
        s: &S,
        row: u64,
        position: usize,
    ) -> Result<Value, engine::Error> {
        let limit = self.most;
        self.load_within(s, row, position, limit, |len| Error::ValueTooLong {
            len,
            limit,
        })
    }

    /// [`load`](Self::load), for an index's key, however much the shape loads: nothing an index
    /// holds is longer than [`MAX_INDEXED`].
    pub(crate) fn load_key<S: Snapshot>(
        &self,
        s: &S,
        row: u64,
        position: usize,
    ) -> Result<Value, engine::Error> {
        let refuse = |len| Error::TooLongToIndex { len };
        self.load_within(s, row, position, MAX_INDEXED, refuse)
    }

    /// The one place a large value is read whole. One longer than `most` is refused, as `refuse`
    /// says, from its length alone.
    fn load_within<S: Snapshot>(
        &self,
        s: &S,
        row: u64,
        position: usize,
        most: u64,
        refuse: impl FnOnce(u64) -> Error,
    ) -> Result<Value, engine::Error> {
        let key = large_key(self.table, self.ids[position], row);
        let mut record = s.record(key)?;
        let len = record.len();
        if len == 0 {
            return Err(Error::malformed(key, NO_LARGE));
        }
        if len > most {
            return Err(refuse(len).into());
        }
        #[cfg(test)]
        LOADED.set(LOADED.get() + 1);
        let mut bytes = Vec::new();
        record.read_to_end(&mut bytes)?;
        Value::from_bytes(self.types[position], bytes)
            .ok_or_else(|| Error::malformed(key, "a large TEXT value that is not UTF-8"))
    }

    /// The id of the column at `position`.
    pub(crate) fn id_of(&self, position: usize) -> u16 {
        self.ids[position]
    }

    /// The key of the large value of the column at `position` in `row`.
    pub(crate) fn large_key(&self, row: u64, position: usize) -> RecordKey {
        large_key(self.table, self.ids[position], row)
    }

    /// A read-only handle on the record of the large value of column `column` (an id)
    /// in `row`. It reads as empty if the value is not large.
    pub(crate) fn large<'s, S: Snapshot>(
        &self,
        s: &'s S,
        row: u64,
        column: u16,
    ) -> Result<Record<'s, S::Store>, engine::Error> {
        s.record(large_key(self.table, column, row))
    }

    /// Writes `row` with `version` and `cells`: [`place`](Self::place), then
    /// [`put_placed`](Self::put_placed), so everything is checked before anything is
    /// edited. The handle places a row before its other edits; the tests call this.
    #[cfg(test)]
    pub(crate) fn put(
        &self,
        e: &mut impl Edit,
        row: u64,
        version: u32,
        cells: &[Cell],
        old: Option<&Stored>,
    ) -> Result<Vec<u16>, engine::Error> {
        let placed = self.place(version, cells)?;
        self.put_placed(e, row, cells, &placed, old)
    }

    /// Writes `row` as `stored`, which [`place`](Self::place) gave for `cells`, one for
    /// each column, over `old`, the row as it is stored now (`None` for a row the table
    /// does not have). A [`Cell::Large`] keeps the large value `old` has in that column,
    /// which must be large there; any other cell is a new value. Returns the ids of the
    /// columns whose large value's record was written or removed, in column order.
    pub(crate) fn put_placed(
        &self,
        e: &mut impl Edit,
        row: u64,
        cells: &[Cell],
        stored: &Stored,
        old: Option<&Stored>,
    ) -> Result<Vec<u16>, engine::Error> {
        debug_assert_eq!(cells.len(), stored.cells.len());
        let was_large = |i: usize| old.is_some_and(|old| old.cells[i].is_large());
        if cfg!(debug_assertions) {
            for (i, cell) in cells.iter().enumerate() {
                if cell.is_large() {
                    assert!(was_large(i), "a kept large value that was not");
                }
            }
        }
        // The large values' records, then the row.
        let mut touched = Vec::new();
        for (i, (given, placed)) in cells.iter().zip(&stored.cells).enumerate() {
            let key = large_key(self.table, self.ids[i], row);
            match (given, placed) {
                // The caller points the record at its upload: an `Edit` cannot.
                (Cell::Value(Value::Stored(_)), Cell::Large) => touched.push(self.ids[i]),
                (Cell::Value(value), Cell::Large) => {
                    e.put(key, value.string_bytes().expect("only strings go large"))?;
                    touched.push(self.ids[i]);
                }
                (Cell::Value(_), Cell::Value(_)) if was_large(i) => {
                    e.put(key, &[])?;
                    touched.push(self.ids[i]);
                }
                _ => {}
            }
        }
        self.write(e, row, stored)?;
        Ok(touched)
    }

    /// The row as it will be stored, with no edit: which values go large, as the
    /// module's documentation says. Refuses a value of another type than its column's
    /// ([`Error::WrongValue`]), the wrong number of cells ([`Error::ColumnCount`]) and
    /// a row that does not fit ([`Error::RowTooLong`]).
    pub(crate) fn place(&self, version: u32, cells: &[Cell]) -> Result<Stored, engine::Error> {
        if cells.len() != self.types.len() {
            return Err(Error::ColumnCount {
                given: cells.len(),
                expected: self.types.len(),
            }
            .into());
        }
        for (i, cell) in cells.iter().enumerate() {
            if let Cell::Value(value) = cell
                && value.type_of().is_some_and(|ty| ty != self.types[i])
            {
                return Err(Error::WrongValue {
                    column: self.ids[i],
                    expected: self.types[i],
                }
                .into());
            }
        }

        let mut placed: Vec<Cell> = cells
            .iter()
            .map(|cell| match cell {
                Cell::Value(Value::Stored(_)) => Cell::Large,
                Cell::Value(value)
                    if value.string_bytes().is_some_and(|b| b.len() > INLINE_MAX) =>
                {
                    Cell::Large
                }
                cell => cell.clone(),
            })
            .collect();
        loop {
            let len = self.entry_len(version, &placed)?;
            if len <= MAX_ROW {
                return Ok(Stored {
                    version,
                    cells: placed,
                });
            }
            // The longest inline string, by its escaped length; the first on a tie.
            let longest = placed
                .iter()
                .enumerate()
                .filter_map(|(i, cell)| match cell {
                    Cell::Value(value) => value
                        .string_bytes()
                        .filter(|b| !b.is_empty())
                        .map(|b| (escaped_len(b), i)),
                    Cell::Large => None,
                })
                .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            let Some((_, i)) = longest else {
                return Err(Error::RowTooLong {
                    len,
                    limit: MAX_ROW,
                }
                .into());
            };
            placed[i] = Cell::Large;
        }
    }

    /// A new row's entry, with version 1, as [`put_placed`](Self::put_placed) would store it, its
    /// `0xFF` included, and the positions of its values that go large, whose records
    /// the caller writes. For a load that appends rows in row id order to a table with
    /// none, so that it makes no search. The caller has checked the values' types.
    pub(crate) fn new_entry(
        &self,
        row: u64,
        values: &[Value],
    ) -> Result<(Vec<u8>, Vec<usize>), engine::Error> {
        let cells: Vec<Cell> = values.iter().cloned().map(Cell::Value).collect();
        let stored = self.place(1, &cells)?;
        match self.layout {
            Layout::Rows => {
                let body = encode_body(1, &stored.cells, &self.types, &self.ids)?;
                let mut entry = encode_entry(row, &body);
                entry.push(END);
                let large = (0..cells.len())
                    .filter(|&i| stored.cells[i].is_large())
                    .collect();
                Ok((entry, large))
            }
        }
    }

    /// The length of the row's entry, without its `0xFF`.
    fn entry_len(&self, version: u32, cells: &[Cell]) -> Result<usize, Error> {
        match self.layout {
            Layout::Rows => {
                let body = encode_body(version, cells, &self.types, &self.ids)?;
                Ok(ROW_ID_BYTES + escaped_len(&body))
            }
        }
    }

    /// Removes `row` and the records of its large values. Returns the row as it was,
    /// and the ids of the columns whose large value's record was removed, or `None` if
    /// the table has no such row.
    pub(crate) fn remove(
        &self,
        e: &mut impl Edit,
        row: u64,
    ) -> Result<Option<(Stored, Vec<u16>)>, engine::Error> {
        let Some(stored) = self.erase(e, row)? else {
            return Ok(None);
        };
        let mut touched = Vec::new();
        for (i, cell) in stored.cells.iter().enumerate() {
            if cell.is_large() {
                e.put(large_key(self.table, self.ids[i], row), &[])?;
                touched.push(self.ids[i]);
            }
        }
        Ok(Some((stored, touched)))
    }

    /// Writes `row` as `stored`, in place of the row there if there is one. Large
    /// values' records are not touched. For the merge, which copies a row from the
    /// proposal and takes its large values' records itself.
    pub(crate) fn write(
        &self,
        e: &mut impl Edit,
        row: u64,
        stored: &Stored,
    ) -> Result<(), engine::Error> {
        match self.layout {
            Layout::Rows => {
                let body = encode_body(stored.version, &stored.cells, &self.types, &self.ids)?;
                let mut entry = encode_entry(row, &body);
                if entry.len() > MAX_ROW {
                    return Err(Error::RowTooLong {
                        len: entry.len(),
                        limit: MAX_ROW,
                    }
                    .into());
                }
                entry.push(END);
                // Past every fence, the last chunk is made.
                let mut chunk = self.chunk(&*e, row)?.unwrap_or_else(|| Chunk {
                    key: chunk_key(self.table, u64::MAX),
                    bytes: Vec::new(),
                });
                let old = chunk.place(row)?;
                let new = old.start..old.start + entry.len();
                chunk.bytes.splice(old.clone(), entry.iter().copied());
                let cuts = self.cuts(&chunk, &old, &new);
                if !cuts.is_empty() {
                    return self.cut(e, &chunk, &cuts);
                }
                let at = old.start as u64;
                if old.len() == entry.len() {
                    return e.overwrite(chunk.key, at, &entry);
                }
                if !old.is_empty() {
                    e.delete(chunk.key, at, old.len() as u64)?;
                }
                e.insert(chunk.key, at, &entry)
            }
        }
    }

    /// Removes `row` alone, and returns it as it was, or `None` if the table has no
    /// such row. Large values' records are not touched.
    pub(crate) fn erase(
        &self,
        e: &mut impl Edit,
        row: u64,
    ) -> Result<Option<Stored>, engine::Error> {
        match self.layout {
            Layout::Rows => {
                let Some((mut chunk, at)) = self.find(&*e, row)? else {
                    return Ok(None);
                };
                let stored = self.decode(&chunk, at.clone(), row)?;
                chunk.bytes.drain(at.clone());
                match self.joined(&*e, &chunk)? {
                    Some(next) => {
                        e.insert(next, 0, &chunk.bytes)?;
                        e.put(chunk.key, &[])?;
                    }
                    None => e.delete(chunk.key, at.start as u64, at.len() as u64)?,
                }
                Ok(Some(stored))
            }
        }
    }

    /// The rows from row id `from` on, in row id order, each with its id.
    pub(crate) fn scan<'s, S: Snapshot>(
        &self,
        s: &'s S,
        from: u64,
    ) -> Result<Rows<'s, S::Store>, engine::Error> {
        self.scan_of(s, from, None)
    }

    /// [`scan`](Self::scan), each row the cells of the slots `chosen` alone, in the order
    /// chosen, where given.
    pub(crate) fn scan_of<'s, S: Snapshot>(
        &self,
        s: &'s S,
        from: u64,
        chosen: Option<Vec<usize>>,
    ) -> Result<Rows<'s, S::Store>, engine::Error> {
        match self.layout {
            Layout::Rows => {
                let mut rows = Rows {
                    record: self.record_of(s, from)?,
                    chunk: Chunk {
                        key: chunk_key(self.table, from),
                        bytes: Vec::new(),
                    },
                    at: 0,
                    shape: self.clone(),
                    chosen,
                    failed: false,
                };
                rows.read_chunk()?;
                rows.at = rows.chunk.place(from)?.start;
                Ok(rows)
            }
        }
    }

    /// The record of the chunk that holds `row`, or would, which goes on to the table's
    /// chunks alone: `None` past every fence.
    fn record_of<'s, S: Snapshot>(
        &self,
        s: &'s S,
        row: u64,
    ) -> Result<Option<Record<'s, S::Store>>, engine::Error> {
        let last = *rows_keys(self.table).end();
        let found = s.record_from(chunk_key(self.table, row))?;
        Ok(found
            .filter(|record| record.key() <= last)
            .map(|record| record.ending_at(last)))
    }

    /// The chunk that holds `row`, or would, read whole.
    fn chunk<S: Snapshot>(&self, s: &S, row: u64) -> Result<Option<Chunk>, engine::Error> {
        let Some(mut record) = self.record_of(s, row)? else {
            return Ok(None);
        };
        let mut chunk = Chunk {
            key: record.key(),
            bytes: Vec::new(),
        };
        chunk.read(&mut record)?;
        Ok(Some(chunk))
    }

    /// The key of the chunk that holds `row`, or would: the last chunk's past every fence,
    /// where a write would make it.
    pub(crate) fn chunk_of<S: Snapshot>(
        &self,
        s: &S,
        row: u64,
    ) -> Result<RecordKey, engine::Error> {
        let found = self.record_of(s, row)?;
        Ok(found.map_or(chunk_key(self.table, u64::MAX), |record| record.key()))
    }

    /// The chunk that holds `row`, and where, or `None` if the table has no such row.
    fn find<S: Snapshot>(
        &self,
        s: &S,
        row: u64,
    ) -> Result<Option<(Chunk, Range<usize>)>, engine::Error> {
        let Some(chunk) = self.chunk(s, row)? else {
            return Ok(None);
        };
        let at = chunk.place(row)?;
        Ok((!at.is_empty()).then_some((chunk, at)))
    }

    /// Where to cut `chunk`, in which a write has just put `new` in place of `old` (empty for
    /// a new row), from the first cut to the last: none if it is no longer than a chunk may
    /// be, or is one row.
    fn cuts(&self, chunk: &Chunk, old: &Range<usize>, new: &Range<usize>) -> Vec<usize> {
        let whole = 0..chunk.bytes.len();
        let mut cuts = Vec::new();
        if whole.len() <= self.chunk_max {
            return cuts;
        }
        let first = if !old.is_empty() {
            chunk.middle(&whole)
        } else if new.end == whole.end {
            Some(new.start).filter(|&at| at > 0)
        } else {
            Some(new.end)
        };
        if let Some(at) = first {
            self.halve(chunk, 0..at, &mut cuts);
            cuts.push(at);
            self.halve(chunk, at..whole.end, &mut cuts);
        }
        cuts
    }

    /// Adds the cuts of `part` of `chunk` to `cuts`, each about the middle, until every part
    /// is no longer than a chunk may be, or is one row.
    fn halve(&self, chunk: &Chunk, part: Range<usize>, cuts: &mut Vec<usize>) {
        if part.len() <= self.chunk_max {
            return;
        }
        if let Some(at) = chunk.middle(&part) {
            self.halve(chunk, part.start..at, cuts);
            cuts.push(at);
            self.halve(chunk, at..part.end, cuts);
        }
    }

    /// Writes `chunk` as the parts between `cuts`. The last keeps its key, and each before it
    /// has the highest fence it can, the id before the next part's first, so that the ids
    /// still to come of a run fall there.
    fn cut(&self, e: &mut impl Edit, chunk: &Chunk, cuts: &[usize]) -> Result<(), engine::Error> {
        let mut from = 0;
        for &at in cuts {
            let fence = decode_row_id(&chunk.bytes[at..])
                .and_then(|next| next.checked_sub(1))
                .ok_or_else(|| Error::malformed(chunk.key, BAD_ENTRY))?;
            e.put(chunk_key(self.table, fence), &chunk.bytes[from..at])?;
            from = at;
        }
        e.put(chunk.key, &chunk.bytes[from..])
    }

    /// The key of the chunk after `chunk`, if `chunk`, which a removal has just made shorter,
    /// is below half of what one may be, and the two fit in one.
    fn joined<S: Snapshot>(
        &self,
        s: &S,
        chunk: &Chunk,
    ) -> Result<Option<RecordKey>, engine::Error> {
        let len = chunk.bytes.len();
        let last = *rows_keys(self.table).end();
        if len == 0 || 2 * len >= self.chunk_max || chunk.key == last {
            return Ok(None);
        }
        let after = RecordKey::from_u128(chunk.key.as_u128() + 1);
        let next = s.record_from(after)?.filter(|next| next.key() <= last);
        Ok(next
            .filter(|next| len as u64 + next.len() <= self.chunk_max as u64)
            .map(|next| next.key()))
    }

    /// The chunks of a table's first rows, for a load.
    pub(crate) fn new_chunks(&self) -> Chunks {
        Chunks {
            chunk_max: self.chunk_max,
            bytes: Vec::new(),
            from: 0,
            ends: Vec::new(),
        }
    }

    /// The entry of `row` at `at` in `chunk`, its `0xFF` included, decoded.
    fn decode(&self, chunk: &Chunk, at: Range<usize>, row: u64) -> Result<Stored, engine::Error> {
        match self.decode_any(chunk, at, None)? {
            (id, stored) if id == row => Ok(stored),
            _ => Err(Error::malformed(chunk.key, BAD_ENTRY)),
        }
    }

    /// The entry at `at` in `chunk`, its `0xFF` included, decoded, with its row id, its cells
    /// those of the slots `chosen`, where given.
    fn decode_any(
        &self,
        chunk: &Chunk,
        at: Range<usize>,
        chosen: Option<&[usize]>,
    ) -> Result<(u64, Stored), engine::Error> {
        let bad = || Error::malformed(chunk.key, BAD_ENTRY);
        let (row, body) = decode_entry(&chunk.bytes[at.start..at.end - 1]).ok_or_else(bad)?;
        let (version, cells) = match chosen {
            None => decode_body(&body, &self.types, &self.fills),
            Some(chosen) => decode_body_of(&body, &self.types, &self.fills, chosen),
        }
        .ok_or_else(bad)?;
        Ok((row, Stored { version, cells }))
    }
}

/// A chunk of rows, read whole: its key and its entries, each ended by its `0xFF`.
struct Chunk {
    key: RecordKey,
    bytes: Vec<u8>,
}

impl Chunk {
    /// Makes this the chunk `record` is on, which must end with an entry's end.
    fn read<B: BlockStore>(&mut self, record: &mut Record<'_, B>) -> Result<(), engine::Error> {
        self.key = record.key();
        self.bytes.clear();
        // Room for a row more, which a write may put in.
        self.bytes.reserve(record.len() as usize + 128);
        record.read_to_end(&mut self.bytes)?;
        if self.bytes.last() != Some(&END) {
            return Err(Error::malformed(self.key, NO_END));
        }
        Ok(())
    }

    /// Where `row`'s entry is, its `0xFF` included, by halving; or, empty, where it would go.
    fn place(&self, row: u64) -> Result<Range<usize>, engine::Error> {
        let target = row_id_bytes(row);
        let (mut low, mut high) = (0, self.bytes.len());
        while low < high {
            let middle = low + (high - low) / 2;
            let start = self.start_of(low, middle);
            let end = self.end_of(middle);
            let id = self.bytes[start..end - 1]
                .get(..ROW_ID_BYTES)
                .ok_or_else(|| Error::malformed(self.key, SHORT_ENTRY))?;
            match id.cmp(&target[..]) {
                Ordering::Less => low = end,
                Ordering::Greater => high = start,
                Ordering::Equal => return Ok(start..end),
            }
        }
        Ok(low..low)
    }

    /// The first byte of the entry that `at` is in, not looking below `from`, where one
    /// begins.
    fn start_of(&self, from: usize, at: usize) -> usize {
        let before = self.bytes[from..at].iter().rposition(|&b| b == END);
        before.map_or(from, |before| from + before + 1)
    }

    /// The end of the entry that `at` is in, past its `0xFF`.
    fn end_of(&self, at: usize) -> usize {
        let end = self.bytes[at..].iter().position(|&b| b == END);
        at + end.expect("a chunk ends with an entry's end") + 1
    }

    /// Where to cut `part`, whole entries, about its middle: at the first entry's end past it,
    /// or before the last entry where that is the part's end. `None` if it is one entry.
    fn middle(&self, part: &Range<usize>) -> Option<usize> {
        let end = self.end_of(part.start + part.len() / 2);
        let cut = if end < part.end {
            end
        } else {
            self.start_of(part.start, part.end - 1)
        };
        (cut > part.start).then_some(cut)
    }
}

/// The chunks of a table being loaded: its entries, given in row id order, cut before the
/// first that does not fit, as inserting the rows one by one in order would cut them.
pub(crate) struct Chunks {
    chunk_max: usize,
    bytes: Vec<u8>,
    /// Where the chunk being filled begins.
    from: usize,
    /// The fence and the end of each chunk before it.
    ends: Vec<(u64, usize)>,
}

impl Chunks {
    /// Adds the entry of `row`, its `0xFF` included, whose id is above every one before.
    pub(crate) fn push(&mut self, row: u64, entry: &[u8]) {
        let len = self.bytes.len() - self.from;
        if len > 0 && len + entry.len() > self.chunk_max {
            self.ends.push((row - 1, self.bytes.len()));
            self.from = self.bytes.len();
        }
        self.bytes.extend_from_slice(entry);
    }

    /// Writes the chunks as the rows of `table`, which has none.
    pub(crate) fn write(&self, e: &mut impl Edit, table: u32) -> Result<(), engine::Error> {
        let mut from = 0;
        for &(fence, end) in &self.ends {
            e.put(chunk_key(table, fence), &self.bytes[from..end])?;
            from = end;
        }
        if from < self.bytes.len() {
            e.put(chunk_key(table, u64::MAX), &self.bytes[from..])?;
        }
        Ok(())
    }
}

/// The byte that ends an entry, which the escape keeps out of it.
const END: u8 = 0xFF;

pub(crate) const NO_LARGE: &str = "a large value's record is missing";
const NO_END: &str = "a chunk of rows that does not end with a row's end";
const SHORT_ENTRY: &str = "a row entry shorter than a row id";
const BAD_ENTRY: &str = "a row entry that does not decode";

/// The rows of a table, in row id order, each with its id. Each item is a `Result`;
/// after an error it ends. It reads one chunk at a time, going on along its record's path
/// in the tree, so a scan reads each branch and leaf once.
pub(crate) struct Rows<'a, B: BlockStore> {
    /// The record of the chunk read last, `None` once there is no other.
    record: Option<Record<'a, B>>,
    /// That chunk, and where its next entry begins.
    chunk: Chunk,
    at: usize,
    shape: Shape,
    /// The slots chosen, where a row's cells are theirs alone.
    chosen: Option<Vec<usize>>,
    failed: bool,
}

impl<B: BlockStore> Rows<'_, B> {
    /// Reads the chunk the record is on: no bytes if there is none.
    fn read_chunk(&mut self) -> Result<(), engine::Error> {
        self.at = 0;
        match &mut self.record {
            Some(record) => self.chunk.read(record),
            None => {
                self.chunk.bytes.clear();
                Ok(())
            }
        }
    }

    fn step(&mut self) -> Result<Option<(u64, Stored)>, engine::Error> {
        while self.at == self.chunk.bytes.len() {
            let Some(record) = &mut self.record else {
                return Ok(None);
            };
            if !record.next_record()? {
                self.record = None;
            }
            self.read_chunk()?;
        }
        let at = self.at..self.chunk.end_of(self.at);
        self.at = at.end;
        let chosen = self.chosen.as_deref();
        self.shape.decode_any(&self.chunk, at, chosen).map(Some)
    }
}

impl<B: BlockStore> Iterator for Rows<'_, B> {
    type Item = Result<(u64, Stored), engine::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let item = self.step();
        self.failed = item.is_err();
        item.transpose()
    }
}

impl<B: BlockStore> fmt::Debug for Rows<'_, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rows")
            .field("table", &self.shape.table)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
thread_local! {
    static LOADED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many large values [`Shape::load`] read on this thread since the last call: for the
/// tests of `Tx::get_of` and `Tx::rows_of`.
#[cfg(test)]
pub(crate) fn loaded() -> u64 {
    LOADED.replace(0)
}

/// The keys of a table's large values that the store holds, for the tests.
#[cfg(test)]
pub(crate) fn large_keys<S: Snapshot>(s: &S, table: u32) -> Vec<crate::btree::RecordKey> {
    let first = large_key(table, 0, 0);
    let last = large_key(table, u16::MAX, u64::MAX);
    s.keys(first..=last).map(Result::unwrap).collect()
}
