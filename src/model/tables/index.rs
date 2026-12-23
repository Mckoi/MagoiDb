//! Indexes: one record each, at [`index_key`]`(table, index id)`, a `FixedList` of
//! slots, one for each row, in the order of the rows' values in the index's columns,
//! and then by row id, so every row has one place.
//!
//! **Slots.** Without a prefix a slot is the row id, a big-endian `u64`; with one it is
//! `[prefix: 8 bytes][row id u64]`. The prefix is of the index's first column:
//!
//! | Type | Prefix |
//! | --- | --- |
//! | INTEGER | the value, big-endian with the sign bit flipped |
//! | REAL | the value's bits, the sign bit flipped for a positive value and every bit for a negative one, so that byte order is `total_cmp`'s |
//! | BOOLEAN | 7 zero bytes, then 1 for false and 2 for true |
//! | BLOB | its first 8 bytes, padded with zeros |
//! | TEXT | what the column's collation's prefix function gives |
//! | NULL | all zeros |
//!
//! If one row's prefix is below another's as bytes, its value is below the other's in
//! the index's order; equal prefixes say nothing, and the rows decide. For INTEGER,
//! REAL and BOOLEAN the prefix is the whole value, so equal prefixes that are not all
//! zeros mean equal values: in an index of one such column the row ids then decide,
//! with no row read. All zeros is also a NULL's prefix (and the lowest INTEGER's), so
//! then the rows are read.
//!
//! **The comparator** compares a slot with what is searched for: the prefixes first,
//! where the index has them, then the values of the slot's row, read from the rows
//! record (a large value from its record), column by column: NULL first; INTEGER and
//! REAL as numbers (REAL by `total_cmp`); BOOLEAN false first; TEXT by the column's
//! collation; BLOB as bytes. Then the row ids. A slot of the row searched for compares
//! equal without a read, since a row has one place.
//!
//! **Edits** are written once over `Edit`, for the handle and the merge: a row's id is
//! taken out of an index while the row holds its old values, and put in once it holds
//! its new ones, so that the comparator reads each row as the index has it.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard};

use super::schema::{Collations, Order, PrefixFn, Schema, StoredIndex};
use super::store::Shape;
use super::value::Cell;
use super::{Error, Type, Value, index_key, stored};
use crate::btree::RecordKey;
use crate::collections::{self, FixedList, FixedWidth, Search};
use crate::engine::{self, Edit, Snapshot};

#[cfg(test)]
thread_local! {
    static COMPARED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The rows the comparator read since the last call, on this thread, whether the cache of
/// probed rows held them or not: for the tests of `Table::search_reads`.
#[cfg(test)]
pub(crate) fn compared_rows() -> u64 {
    COMPARED.replace(0)
}

/// A slot's form: a row id alone, or a prefix and a row id.
trait Form: FixedWidth + 'static {
    fn make(prefix: [u8; 8], row: u64) -> Self;
    fn parts(&self) -> (Option<[u8; 8]>, u64);
}

impl Form for u64 {
    fn make(_: [u8; 8], row: u64) -> Self {
        row
    }

    fn parts(&self) -> (Option<[u8; 8]>, u64) {
        (None, *self)
    }
}

type Prefixed = ([u8; 8], u64);

impl Form for Prefixed {
    fn make(prefix: [u8; 8], row: u64) -> Self {
        (prefix, row)
    }

    fn parts(&self) -> (Option<[u8; 8]>, u64) {
        (Some(self.0), self.1)
    }
}

/// A column of an index: its slot in the table, its type and, for TEXT, its
/// collation's order.
struct Col {
    position: usize,
    id: u16,
    ty: Type,
    order: Option<Order>,
}

/// What is searched for: the values of the first columns of the index, the prefix of
/// the first where the index has prefixes, and, to find one row's place, its id.
struct Target<'a> {
    values: &'a [Value],
    prefix: Option<[u8; 8]>,
    row: Option<u64>,
}

/// One index of a table, ready to search and edit: its stored definition with the code
/// of its collations.
pub(crate) struct Ix {
    pub(crate) id: u16,
    pub(crate) name: String,
    key: RecordKey,
    unique: bool,
    prefixed: bool,
    cols: Vec<Col>,
    /// The prefix function of a TEXT first column, in an index with prefixes.
    text_prefix: Option<PrefixFn>,
    /// The cache of probed rows of the transaction or view, if it keeps one.
    probes: Option<Arc<Probes>>,
}

/// The probed rows, by table and row id: each the values read, by column position.
type ProbedRows = HashMap<(u32, u64), Vec<(usize, Value)>>;

/// The cache of probed rows (`docs/table-model-plan.md`, section 8): for one
/// transaction or view, the values of rows that index searches read, by table, row
/// and column position. Every search of an index probes the same slots first, so the
/// cache saves the reads those comparisons repeat. A transaction forgets a row when it
/// writes it, and a table when it drops it. Once it holds [`Probes::LIMIT`] rows it
/// starts again from empty.
#[derive(Debug, Default)]
pub(crate) struct Probes {
    rows: Mutex<ProbedRows>,
    #[cfg(test)]
    hits: std::sync::atomic::AtomicU64,
}

impl Probes {
    /// The most rows the cache holds.
    pub(crate) const LIMIT: usize = 4096;

    fn lock(&self) -> MutexGuard<'_, ProbedRows> {
        self.rows.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The row's values at `positions`, if the cache has every one.
    fn get(
        &self,
        table: u32,
        row: u64,
        positions: impl Iterator<Item = usize>,
    ) -> Option<Vec<Value>> {
        let rows = self.lock();
        let held = rows.get(&(table, row))?;
        let values = positions
            .map(|p| held.iter().find(|(q, _)| *q == p).map(|(_, v)| v.clone()))
            .collect::<Option<Vec<_>>>()?;
        #[cfg(test)]
        self.hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(values)
    }

    fn put(&self, table: u32, row: u64, values: impl Iterator<Item = (usize, Value)>) {
        let mut rows = self.lock();
        if rows.len() >= Self::LIMIT && !rows.contains_key(&(table, row)) {
            rows.clear();
        }
        let held = rows.entry((table, row)).or_default();
        for (p, v) in values {
            if !held.iter().any(|(q, _)| *q == p) {
                held.push((p, v));
            }
        }
    }

    /// Forgets a row the transaction wrote.
    pub(crate) fn forget_row(&self, table: u32, row: u64) {
        self.lock().remove(&(table, row));
    }

    /// Forgets every row of a table.
    pub(crate) fn forget_table(&self, table: u32) {
        self.lock().retain(|&(t, _), _| t != table);
    }

    /// How many probes the cache answered, for the tests.
    #[cfg(test)]
    pub(crate) fn hits(&self) -> u64 {
        self.hits.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl fmt::Debug for Ix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ix")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("prefixed", &self.prefixed)
            .finish_non_exhaustive()
    }
}

impl Ix {
    /// The index `stored` of table `table`. [`Error::NoCollation`] if `collations`
    /// lacks a collation it uses, or the prefix function of one.
    pub(crate) fn of(
        table: u32,
        schema: &Schema,
        stored: &StoredIndex,
        collations: &Collations,
    ) -> Result<Self, Error> {
        let mut cols = Vec::new();
        for &position in &stored.positions {
            let column = &schema.slots[position].column;
            let order = match column.collation() {
                Some(name) => Some(
                    collations
                        .get(name)
                        .ok_or_else(|| Error::NoCollation(name.to_string()))?
                        .clone(),
                ),
                None => None,
            };
            cols.push(Col {
                position,
                id: schema.id_of(position),
                ty: column.ty(),
                order,
            });
        }
        let prefixed = stored.prefixed();
        let first = &schema.slots[stored.positions[0]].column;
        let text_prefix = match (prefixed, first.collation()) {
            (true, Some(name)) => Some(
                collations
                    .prefix(name)
                    .ok_or_else(|| Error::NoCollation(name.to_string()))?
                    .clone(),
            ),
            _ => None,
        };
        Ok(Self {
            id: stored.id,
            name: stored.def.name().to_string(),
            key: index_key(table, stored.id),
            unique: stored.def.is_unique(),
            prefixed,
            cols,
            text_prefix,
            probes: None,
        })
    }

    /// Every index of the table.
    pub(crate) fn all(
        table: u32,
        schema: &Schema,
        collations: &Collations,
    ) -> Result<Vec<Self>, Error> {
        schema
            .indexes
            .iter()
            .map(|stored| Self::of(table, schema, stored, collations))
            .collect()
    }

    /// The slots of the index's columns in the table.
    pub(crate) fn positions(&self) -> impl Iterator<Item = usize> + '_ {
        self.cols.iter().map(|c| c.position)
    }

    /// The index's values of a row, from the row's values for every slot.
    pub(crate) fn key_of(&self, row: &[Value]) -> Vec<Value> {
        self.cols.iter().map(|c| row[c.position].clone()).collect()
    }

    /// Refuses a key of more values than the index has columns, or a value of another
    /// type than its column's or whose bytes are not in memory.
    pub(crate) fn check_key(&self, key: &[Value]) -> Result<(), Error> {
        if key.len() > self.cols.len() {
            return Err(Error::ColumnCount {
                given: key.len(),
                expected: self.cols.len(),
            });
        }
        for (col, value) in self.cols.iter().zip(key) {
            if matches!(value, Value::Stored(_)) || value.type_of().is_some_and(|ty| ty != col.ty) {
                return Err(Error::WrongValue {
                    column: col.id,
                    expected: col.ty,
                });
            }
        }
        Ok(())
    }

    /// The index's record's key.
    pub(crate) fn key(&self) -> RecordKey {
        self.key
    }

    /// Whether the slots hold a prefix.
    pub(crate) fn prefixed(&self) -> bool {
        self.prefixed
    }

    /// Whether the index is unique.
    pub(crate) fn is_unique(&self) -> bool {
        self.unique
    }

    /// Two of `keys`, each a key of the index with a position in a batch, that are one
    /// key in the index's order, as their positions: the first position whose key an
    /// earlier one has, and the earliest of those. A key with a NULL in it is equal to
    /// no other.
    pub(crate) fn held_twice(&self, keys: &[(usize, &[Value])]) -> Option<(usize, usize)> {
        if keys.len() < 2 {
            return None;
        }
        let mut sorted: Vec<&(usize, &[Value])> = keys
            .iter()
            .filter(|(_, key)| !key.iter().any(Value::is_null))
            .collect();
        sorted.sort_by(|a, b| self.compare_values(a.1, b.1).then(a.0.cmp(&b.0)));
        let mut pair: Option<(usize, usize)> = None;
        for run in sorted.chunk_by(|a, b| self.compare_values(a.1, b.1) == Ordering::Equal) {
            if let [a, b, ..] = run
                && pair.is_none_or(|(_, second)| b.0 < second)
            {
                pair = Some((a.0, b.0));
            }
        }
        pair
    }

    /// The prefix of a value of the first column.
    pub(crate) fn prefix_of(&self, value: &Value) -> [u8; 8] {
        prefix(value, self.text_prefix.as_ref())
    }

    /// Whether equal prefixes `p` mean equal values of the first column.
    fn decisive(&self, p: &[u8; 8]) -> bool {
        matches!(self.cols[0].ty, Type::Integer | Type::Real | Type::Boolean) && *p != [0; 8]
    }

    /// Whether two values of the index's column `j` are one value in its order: TEXT
    /// by the column's collation, a NULL equal to a NULL. For the analysis.
    pub(crate) fn equal_in(&self, j: usize, a: &Value, b: &Value) -> bool {
        compare_value(self.cols[j].order.as_deref(), a, b) == Ordering::Equal
    }

    fn compare_values(&self, a: &[Value], b: &[Value]) -> Ordering {
        for ((col, a), b) in self.cols.iter().zip(a).zip(b) {
            let ord = compare_value(col.order.as_deref(), a, b);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    }

    /// The index's record for rows given in memory, each its key and id: the slots
    /// sorted as the index keeps them, as bytes. [`Error::Duplicate`] for a key a
    /// unique index has twice, naming the row of the first.
    pub(crate) fn record_of(&self, mut keys: Vec<(Vec<Value>, u64)>) -> Result<Vec<u8>, Error> {
        keys.sort_by(|a, b| self.compare_values(&a.0, &b.0).then(a.1.cmp(&b.1)));
        if self.unique {
            for pair in keys.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                if !b.0.iter().any(Value::is_null)
                    && self.compare_values(&a.0, &b.0) == Ordering::Equal
                {
                    return Err(Error::Duplicate {
                        index: self.name.clone(),
                        row: a.1,
                    });
                }
            }
        }
        let width = if self.prefixed { 16 } else { 8 };
        let mut out = Vec::with_capacity(keys.len() * width);
        for (key, row) in &keys {
            if self.prefixed {
                out.extend_from_slice(&self.prefix_of(&key[0]));
            }
            out.extend_from_slice(&row.to_be_bytes());
        }
        Ok(out)
    }

    /// The same index, keeping the rows its searches read in `probes`, if given.
    pub(crate) fn with_probes(self, probes: Option<Arc<Probes>>) -> Self {
        Self { probes, ..self }
    }

    /// The index's values of `row`, from the cache of probed rows if it has them, or
    /// read from its chunk of rows.
    fn row_key<S: Snapshot>(
        &self,
        s: &S,
        shape: &Shape,
        row: u64,
    ) -> Result<Vec<Value>, engine::Error> {
        let table = shape.table();
        if let Some(values) = self
            .probes
            .as_ref()
            .and_then(|p| p.get(table, row, self.positions()))
        {
            return Ok(values);
        }
        let Some(stored) = shape.get(s, row)? else {
            return Err(Error::malformed(
                self.key,
                "an index names a row the table does not have",
            ));
        };
        let values = self
            .cols
            .iter()
            .map(|c| match &stored.cells[c.position] {
                Cell::Value(value) => Ok(value.clone()),
                Cell::Large => shape.load_key(s, row, c.position),
            })
            .collect::<Result<Vec<_>, engine::Error>>()?;
        if let Some(probes) = &self.probes {
            probes.put(table, row, self.positions().zip(values.iter().cloned()));
        }
        Ok(values)
    }

    fn target<'a>(&self, values: &'a [Value], row: Option<u64>) -> Target<'a> {
        Target {
            values,
            prefix: (self.prefixed && !values.is_empty()).then(|| self.prefix_of(&values[0])),
            row,
        }
    }

    /// How the slot compares with `target`.
    fn compare<S: Snapshot, T: Form>(
        &self,
        s: &S,
        shape: &Shape,
        slot: &T,
        target: &Target<'_>,
    ) -> Result<Ordering, engine::Error> {
        let (prefix, row) = slot.parts();
        // A row has one place, and an empty key is equal to every row.
        if target.row == Some(row) || target.values.is_empty() {
            return Ok(Ordering::Equal);
        }
        let by_row = || match target.row {
            Some(target) => row.cmp(&target),
            None => Ordering::Equal,
        };
        if let (Some(p), Some(q)) = (prefix, target.prefix) {
            match p.cmp(&q) {
                Ordering::Equal => {}
                ord => return Ok(ord),
            }
            // The first values are equal: with nothing more to compare, the row ids
            // decide.
            if self.decisive(&q) && target.values.len() == 1 {
                return Ok(if self.cols.len() == 1 {
                    by_row()
                } else {
                    Ordering::Equal
                });
            }
        }
        #[cfg(test)]
        COMPARED.with(|n| n.set(n.get() + 1));
        let values = self.row_key(s, shape, row)?;
        let ord = self.compare_values(&values, target.values);
        if ord != Ordering::Equal || target.values.len() < self.cols.len() {
            return Ok(ord);
        }
        Ok(by_row())
    }

    fn list<T: Form>(&self) -> FixedList<T> {
        FixedList::at(self.key)
    }

    fn search<S: Snapshot, T: Form>(
        &self,
        s: &S,
        shape: &Shape,
        target: &Target<'_>,
        upper: bool,
    ) -> Result<Search, engine::Error> {
        let cmp = |slot: &T| {
            self.compare(s, shape, slot, target)
                .map_err(collections::Error::Engine)
        };
        let list = self.list::<T>();
        if upper {
            Ok(Search::Missing(
                list.upper_bound_by(s, cmp).map_err(stored)?,
            ))
        } else {
            list.search_by(s, cmp).map_err(stored)
        }
    }

    /// Puts `row`, whose values in the index's columns are `key`, in its place. The
    /// table's rows must hold the row's new values.
    pub(crate) fn put_in(
        &self,
        e: &mut impl Edit,
        shape: &Shape,
        row: u64,
        key: &[Value],
    ) -> Result<(), engine::Error> {
        if self.prefixed {
            self.put_in_as::<Prefixed>(e, shape, row, key)
        } else {
            self.put_in_as::<u64>(e, shape, row, key)
        }
    }

    fn put_in_as<T: Form>(
        &self,
        e: &mut impl Edit,
        shape: &Shape,
        row: u64,
        key: &[Value],
    ) -> Result<(), engine::Error> {
        let target = self.target(key, Some(row));
        let at = match self.search::<_, T>(&*e, shape, &target, false)? {
            Search::Found(_) => {
                return Err(Error::malformed(self.key, "an index holds the row twice"));
            }
            Search::Missing(at) => at,
        };
        let slot = T::make(self.prefix_of(&key[0]), row);
        self.list::<T>().insert_at(e, at, &slot).map_err(stored)
    }

    /// Takes `row`, whose values in the index's columns are `key`, out. The table's rows
    /// must still hold the row's old values.
    pub(crate) fn take_out(
        &self,
        e: &mut impl Edit,
        shape: &Shape,
        row: u64,
        key: &[Value],
    ) -> Result<(), engine::Error> {
        if self.prefixed {
            self.take_out_as::<Prefixed>(e, shape, row, key)
        } else {
            self.take_out_as::<u64>(e, shape, row, key)
        }
    }

    fn take_out_as<T: Form>(
        &self,
        e: &mut impl Edit,
        shape: &Shape,
        row: u64,
        key: &[Value],
    ) -> Result<(), engine::Error> {
        let target = self.target(key, Some(row));
        match self.search::<_, T>(&*e, shape, &target, false)? {
            Search::Found(at) => {
                self.list::<T>().remove_at(e, at).map_err(stored)?;
                Ok(())
            }
            Search::Missing(_) => Err(Error::malformed(
                self.key,
                "an index that does not hold the row",
            )),
        }
    }

    /// The position of `row`, whose values in the index's columns are `key`, in the
    /// index as `s` holds it, reading the rows of `s`: `None` if the index does not
    /// hold it there.
    pub(crate) fn position_of<S: Snapshot>(
        &self,
        s: &S,
        shape: &Shape,
        row: u64,
        key: &[Value],
    ) -> Result<Option<u64>, engine::Error> {
        let target = self.target(key, Some(row));
        let search = if self.prefixed {
            self.search::<_, Prefixed>(s, shape, &target, false)?
        } else {
            self.search::<_, u64>(s, shape, &target, false)?
        };
        Ok(match search {
            Search::Found(at) => Some(at),
            Search::Missing(_) => None,
        })
    }

    /// Removes the slot at `position`, reading no row.
    pub(crate) fn remove_at(&self, e: &mut impl Edit, position: u64) -> Result<(), engine::Error> {
        if self.prefixed {
            self.list::<Prefixed>()
                .remove_at(e, position)
                .map_err(stored)?;
        } else {
            self.list::<u64>().remove_at(e, position).map_err(stored)?;
        }
        Ok(())
    }

    /// The row other than `except` that holds `key` in a unique index, if there is
    /// one. A key with a NULL in it is equal to no other, so it is held by none.
    pub(crate) fn holder<S: Snapshot>(
        &self,
        s: &S,
        shape: &Shape,
        key: &[Value],
        except: Option<u64>,
    ) -> Result<Option<u64>, engine::Error> {
        if !self.unique || key.iter().any(Value::is_null) {
            return Ok(None);
        }
        if self.prefixed {
            self.holder_as::<_, Prefixed>(s, shape, key, except)
        } else {
            self.holder_as::<_, u64>(s, shape, key, except)
        }
    }

    fn holder_as<S: Snapshot, T: Form>(
        &self,
        s: &S,
        shape: &Shape,
        key: &[Value],
        except: Option<u64>,
    ) -> Result<Option<u64>, engine::Error> {
        let target = self.target(key, None);
        let Search::Found(at) = self.search::<_, T>(s, shape, &target, false)? else {
            return Ok(None);
        };
        // At most two rows hold the key: `except`, and one other.
        let list = self.list::<T>();
        for i in [at, at + 1] {
            let Some(slot) = list.get(s, i).map_err(stored)? else {
                break;
            };
            let row = slot.parts().1;
            if Some(row) == except {
                continue;
            }
            if self.compare(s, shape, &slot, &target)? == Ordering::Equal {
                return Ok(Some(row));
            }
            break;
        }
        Ok(None)
    }

    /// The number of rows the index holds.
    pub(crate) fn len<S: Snapshot>(&self, s: &S) -> Result<u64, engine::Error> {
        if self.prefixed {
            self.list::<Prefixed>().len(s).map_err(stored)
        } else {
            self.list::<u64>().len(s).map_err(stored)
        }
    }

    /// The row id at `position` in the index's order.
    pub(crate) fn at<S: Snapshot>(
        &self,
        s: &S,
        position: u64,
    ) -> Result<Option<u64>, engine::Error> {
        Ok(if self.prefixed {
            self.list::<Prefixed>()
                .get(s, position)
                .map_err(stored)?
                .map(|slot| slot.1)
        } else {
            self.list::<u64>().get(s, position).map_err(stored)?
        })
    }

    /// The row ids between `from` and `to`, in the index's order. A bound is a key of
    /// the index's first columns: `Included` from a key is from the first row that
    /// holds it, `Excluded` from the first row past it, and the same for `to`.
    pub(crate) fn range<'s, S: Snapshot>(
        &self,
        s: &'s S,
        shape: &Shape,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexRows<'s>, engine::Error>
    where
        S::Store: 's,
    {
        if self.prefixed {
            self.range_as::<_, Prefixed>(s, shape, from, to, false)
        } else {
            self.range_as::<_, u64>(s, shape, from, to, false)
        }
    }

    /// The row ids [`range`](Self::range) gives, last to first.
    pub(crate) fn range_rev<'s, S: Snapshot>(
        &self,
        s: &'s S,
        shape: &Shape,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<IndexRows<'s>, engine::Error>
    where
        S::Store: 's,
    {
        if self.prefixed {
            self.range_as::<_, Prefixed>(s, shape, from, to, true)
        } else {
            self.range_as::<_, u64>(s, shape, from, to, true)
        }
    }

    /// How many row ids [`range`](Self::range) gives for the same bounds: its two
    /// searches, and no slot read between them.
    pub(crate) fn count<S: Snapshot>(
        &self,
        s: &S,
        shape: &Shape,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<u64, engine::Error> {
        let (start, end) = if self.prefixed {
            self.positions_as::<_, Prefixed>(s, shape, from, to)?
        } else {
            self.positions_as::<_, u64>(s, shape, from, to)?
        };
        Ok(end.max(start) - start)
    }

    /// The positions where a range between `from` and `to` starts and ends: one search
    /// for each bound, none for an `Unbounded` one. The end may lie before the start,
    /// for bounds that cross.
    fn positions_as<S: Snapshot, T: Form>(
        &self,
        s: &S,
        shape: &Shape,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<(u64, u64), engine::Error> {
        let bound = |key: &[Value], upper: bool| -> Result<u64, engine::Error> {
            self.check_key(key)?;
            Ok(self
                .search::<_, T>(s, shape, &self.target(key, None), upper)?
                .index())
        };
        let start = match from {
            Bound::Included(key) => bound(key, false)?,
            Bound::Excluded(key) => bound(key, true)?,
            Bound::Unbounded => 0,
        };
        let end = match to {
            Bound::Included(key) => bound(key, true)?,
            Bound::Excluded(key) => bound(key, false)?,
            Bound::Unbounded => self.list::<T>().len(s).map_err(stored)?,
        };
        Ok((start, end))
    }

    fn range_as<'s, S: Snapshot, T: Form>(
        &self,
        s: &'s S,
        shape: &Shape,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
        backward: bool,
    ) -> Result<IndexRows<'s>, engine::Error>
    where
        S::Store: 's,
    {
        let slots = self.slots_as::<_, T>(s, shape, (from, to), backward)?;
        Ok(IndexRows {
            rows: Box::new(slots.map(|slot| slot.map(|(_, row)| row))),
        })
    }

    /// The slots between `from` and `to`, as [`range`](Self::range) reads them, each its
    /// prefix (where the index has them) and its row id; last to first where `backward`.
    fn slots_as<'s, S: Snapshot, T: Form>(
        &self,
        s: &'s S,
        shape: &Shape,
        (from, to): (Bound<&[Value]>, Bound<&[Value]>),
        backward: bool,
    ) -> Result<Slots<'s>, engine::Error>
    where
        S::Store: 's,
    {
        let (start, end) = self.positions_as::<_, T>(s, shape, from, to)?;
        let list = self.list::<T>();
        let slots = if backward {
            list.range_rev(s, start..end.max(start))
        } else {
            list.range(s, start..end.max(start))
        }
        .map_err(stored)?;
        Ok(Box::new(
            slots.map(|slot| slot.map(|s| s.parts()).map_err(stored)),
        ))
    }

    /// The row ids between `from` and `to`, as [`range`](Self::range) gives them (last to
    /// first where `backward`), each with the value of the index's first column its slot's
    /// prefix gives ([`value_of_prefix`]): `None` in an index without prefixes
    /// (`docs/sql-new-reads-plan.md`, section 13).
    pub(crate) fn entries<'s, S: Snapshot>(
        &self,
        s: &'s S,
        shape: &Shape,
        (from, to): (Bound<&[Value]>, Bound<&[Value]>),
        backward: bool,
    ) -> Result<IndexEntries<'s>, engine::Error>
    where
        S::Store: 's,
    {
        let slots = match self.prefixed {
            true => self.slots_as::<_, Prefixed>(s, shape, (from, to), backward)?,
            false => self.slots_as::<_, u64>(s, shape, (from, to), backward)?,
        };
        let ty = self.cols[0].ty;
        Ok(IndexEntries {
            entries: Box::new(slots.map(move |slot| {
                slot.map(|(prefix, row)| (row, prefix.and_then(|p| value_of_prefix(ty, p))))
            })),
        })
    }
}

/// An index's slots, each its prefix (where it has one) and its row id.
type Slots<'s> = Box<dyn Iterator<Item = Result<(Option<[u8; 8]>, u64), engine::Error>> + 's>;

/// The value of a first column of type `ty` whose prefix is `p`, where the prefix is the
/// whole value ([`prefix`] inverted): INTEGER and REAL but for all zeros, which NULL shares
/// with the lowest INTEGER and with one REAL, a NaN; BOOLEAN, all zeros its NULL. `None`
/// for any other, and for a BOOLEAN prefix no value has.
pub(crate) fn value_of_prefix(ty: Type, p: [u8; 8]) -> Option<Value> {
    let bits = u64::from_be_bytes(p);
    match ty {
        _ if p == [0; 8] && ty == Type::Boolean => Some(Value::Null),
        _ if p == [0; 8] => None,
        Type::Integer => Some(Value::Integer((bits ^ (1 << 63)) as i64)),
        Type::Real => {
            let bits = match bits >> 63 == 1 {
                true => bits ^ (1 << 63),
                false => !bits,
            };
            Some(Value::Real(f64::from_bits(bits)))
        }
        Type::Boolean => match bits {
            1 => Some(Value::Boolean(false)),
            2 => Some(Value::Boolean(true)),
            _ => None,
        },
        Type::Text | Type::Blob => None,
    }
}

/// How two values of one column compare in an index: NULL first; INTEGER and REAL as
/// numbers, REAL by `total_cmp`; BOOLEAN false first; TEXT by `order`; BLOB as bytes.
pub(crate) fn compare_value(
    order: Option<&(dyn crate::collections::Collation + Send + Sync)>,
    a: &Value,
    b: &Value,
) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Real(a), Value::Real(b)) => a.total_cmp(b),
        (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
        (Value::Text(a), Value::Text(b)) => match order {
            Some(order) => order.compare(a, b),
            None => a.cmp(b),
        },
        (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
        // No index holds a value whose bytes are not in memory, and no expression compares one.
        (Value::Stored(a), Value::Stored(b)) => a.len().cmp(&b.len()),
        // A column holds one type, and keys are checked against it.
        (a, b) => a.type_of().cmp(&b.type_of()),
    }
}

/// A value's prefix, as the module's documentation gives it, `text` making TEXT's.
pub(crate) fn prefix(value: &Value, text: Option<&PrefixFn>) -> [u8; 8] {
    match value {
        Value::Null => [0; 8],
        Value::Integer(v) => ((*v as u64) ^ (1 << 63)).to_be_bytes(),
        Value::Real(v) => {
            let bits = v.to_bits();
            let ordered = if bits >> 63 == 1 {
                !bits
            } else {
                bits ^ (1 << 63)
            };
            ordered.to_be_bytes()
        }
        Value::Boolean(v) => {
            let mut out = [0; 8];
            out[7] = if *v { 2 } else { 1 };
            out
        }
        Value::Blob(bytes) => {
            let mut out = [0; 8];
            for (slot, &b) in out.iter_mut().zip(bytes) {
                *slot = b;
            }
            out
        }
        Value::Text(text_value) => text.map_or([0; 8], |f| f(text_value)),
        // No index holds one.
        Value::Stored(_) => [0; 8],
    }
}

/// Row ids in an index's order, each with the value of the index's first column its slot
/// gives, where it gives it ([`Tx::index_entries`](super::Tx::index_entries)). Each item is
/// a `Result`; after an error it ends.
pub struct IndexEntries<'s> {
    entries: Box<dyn Iterator<Item = Entry> + 's>,
}

/// An entry of [`IndexEntries`]: a row id and the first value its slot gives.
type Entry = Result<(u64, Option<Value>), engine::Error>;

impl Iterator for IndexEntries<'_> {
    type Item = Entry;

    fn next(&mut self) -> Option<Self::Item> {
        self.entries.next()
    }
}

impl fmt::Debug for IndexEntries<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexEntries").finish_non_exhaustive()
    }
}

/// Row ids in an index's order. Each item is a `Result`; after an error it ends.
pub struct IndexRows<'s> {
    rows: Box<dyn Iterator<Item = Result<u64, engine::Error>> + 's>,
}

impl Iterator for IndexRows<'_> {
    type Item = Result<u64, engine::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next()
    }
}

impl fmt::Debug for IndexRows<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexRows").finish_non_exhaustive()
    }
}
