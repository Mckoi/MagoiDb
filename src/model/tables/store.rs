//! The store: how a table's rows are kept. The handle and the merge reach rows through
//! [`Shape`] alone (get, put, remove and scan a row, over `Snapshot` and `Edit`), so a
//! second layout changes neither. One layout is built, [`Layout::Rows`]: every row of
//! a table in one `DelimitedList`, in row id order, each entry as `value.rs` encodes
//! it.
//!
//! **Large values.** A TEXT or BLOB value over [`INLINE_MAX`] bytes is always stored
//! large, at [`large_key`]`(table, column id, row id)`, a record that holds the value's
//! bytes and nothing else. If the row's entry is still over [`MAX_ROW`], its longest
//! inline TEXT and BLOB values (by their escaped length, the first column of the
//! longest first) are stored large too, until it fits; a row that does not fit with
//! every such value large is refused as [`Error::RowTooLong`]. An empty value is never
//! large, so a large value's record always exists. A value kept as it was, given as
//! [`Cell::Large`], stays large and its record is not touched.

use std::fmt;
use std::io::Read;

use super::value::{
    Cell, ROW_ID_BYTES, Type, Value, decode_body, decode_body_of, decode_entry, encode_body,
    encode_entry, escaped_len, row_id_bytes,
};
use super::{Error, INLINE_MAX, MAX_INDEXED, MAX_ROW, large_key, rows_key, stored};
use crate::collections::{self, DelimitedList, EntrySearch};
use crate::engine::{self, BlockStore, Edit, Record, RecordKey, Snapshot};

/// How a table's rows are stored: a property of the table, named in its schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    /// Every row in one record, in row id order.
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
        }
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
                EntrySearch::Found { entry, .. } => Ok(Some(self.decode(row, &entry)?)),
                EntrySearch::Missing { .. } => Ok(None),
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
                EntrySearch::Found { entry, .. } => match self.decode_of(&entry, chosen)? {
                    (id, stored) if id == row => Ok(Some(stored)),
                    _ => Err(Error::malformed(rows_key(self.table), BAD_ENTRY)),
                },
                EntrySearch::Missing { .. } => Ok(None),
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
                entry.push(0xFF);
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
                let entry = encode_entry(row, &body);
                let rows = self.rows();
                match self.find(&*e, row)? {
                    EntrySearch::Found { offset, .. } => {
                        rows.replace_at(e, offset, &entry).map_err(stored_error)?;
                    }
                    EntrySearch::Missing { offset } => {
                        rows.insert_at(e, offset, &entry).map_err(stored_error)?;
                    }
                }
                Ok(())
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
            Layout::Rows => match self.find(&*e, row)? {
                EntrySearch::Found { offset, entry } => {
                    let stored = self.decode(row, &entry)?;
                    self.rows().remove_at(e, offset).map_err(stored_error)?;
                    Ok(Some(stored))
                }
                EntrySearch::Missing { .. } => Ok(None),
            },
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
                let offset = self.find(s, from)?.offset();
                Ok(Rows {
                    entries: self.rows().iter_from(s, offset).map_err(stored)?,
                    shape: self.clone(),
                    chosen,
                    failed: false,
                })
            }
        }
    }

    /// The rows record.
    fn rows(&self) -> DelimitedList {
        DelimitedList::at(rows_key(self.table)).max_entry_len(MAX_ROW)
    }

    /// A search of the rows record for `row`.
    fn find<S: Snapshot>(&self, s: &S, row: u64) -> Result<EntrySearch, engine::Error> {
        let key = rows_key(self.table);
        let target = row_id_bytes(row);
        self.rows()
            .search_by(s, |entry| {
                let id = entry
                    .get(..ROW_ID_BYTES)
                    .ok_or(collections::Error::Malformed {
                        key,
                        why: SHORT_ENTRY,
                    })?;
                Ok(id.cmp(&target[..]))
            })
            .map_err(stored)
    }

    /// A row entry of `row`, decoded.
    fn decode(&self, row: u64, entry: &[u8]) -> Result<Stored, engine::Error> {
        match self.decode_any(entry)? {
            (id, stored) if id == row => Ok(stored),
            _ => Err(Error::malformed(rows_key(self.table), BAD_ENTRY)),
        }
    }

    /// A row entry, decoded, with its row id, its cells those of the slots `chosen`.
    fn decode_of(&self, entry: &[u8], chosen: &[usize]) -> Result<(u64, Stored), engine::Error> {
        let bad = || Error::malformed(rows_key(self.table), BAD_ENTRY);
        let (row, body) = decode_entry(entry).ok_or_else(bad)?;
        let (version, cells) =
            decode_body_of(&body, &self.types, &self.fills, chosen).ok_or_else(bad)?;
        Ok((row, Stored { version, cells }))
    }

    /// A row entry, decoded, with its row id.
    fn decode_any(&self, entry: &[u8]) -> Result<(u64, Stored), engine::Error> {
        let bad = || Error::malformed(rows_key(self.table), BAD_ENTRY);
        let (row, body) = decode_entry(entry).ok_or_else(bad)?;
        let (version, cells) = decode_body(&body, &self.types, &self.fills).ok_or_else(bad)?;
        Ok((row, Stored { version, cells }))
    }
}

pub(crate) const NO_LARGE: &str = "a large value's record is missing";
const SHORT_ENTRY: &str = "a row entry shorter than a row id";
const BAD_ENTRY: &str = "a row entry that does not decode";

/// A collection's error from an edit: [`Error::RowTooLong`] for an entry over the limit
/// (which [`Shape::put`] has already refused), any other as [`stored`] maps it.
fn stored_error(err: collections::Error) -> engine::Error {
    match err {
        collections::Error::EntryTooLong { len, limit } => Error::RowTooLong { len, limit }.into(),
        err => stored(err),
    }
}

/// The rows of a table, in row id order, each with its id. Each item is a `Result`;
/// after an error it ends.
pub(crate) struct Rows<'a, B: BlockStore> {
    entries: collections::Entries<'a, B>,
    shape: Shape,
    /// The slots chosen, where a row's cells are theirs alone.
    chosen: Option<Vec<usize>>,
    failed: bool,
}

impl<B: BlockStore> Iterator for Rows<'_, B> {
    type Item = Result<(u64, Stored), engine::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let item = match (self.entries.next()?, &self.chosen) {
            (Ok((_, entry)), None) => self.shape.decode_any(&entry),
            (Ok((_, entry)), Some(chosen)) => self.shape.decode_of(&entry, chosen),
            (Err(err), _) => Err(stored(err)),
        };
        self.failed = item.is_err();
        Some(item)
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
