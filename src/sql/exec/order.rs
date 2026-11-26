//! Running a statement's tail (`docs/sql-order-limit-plan.md`, sections 7 and 9): the
//! rows a query, an `UPDATE` or a `DELETE` with an `ORDER BY` or a `LIMIT` takes, in
//! order, before their outputs, assignments or ids are made.
//!
//! - **The sort path**: the rows the access reads (by id order, `Ids::Sorted`, where it
//!   is an index), each the filter keeps held with its keys, then sorted by a stable
//!   sort; with a `LIMIT`, at most `offset + count` rows are held at a time, in a heap
//!   ordered by the keys and then by the order the rows arrived, which gives what the
//!   stable sort followed by a cut would.
//! - **A `LIMIT` alone**: the rows come in the order of the read, row id order, and the
//!   read stops once the window is full.
//! - **The index path**: an index that holds the order, read in it (`InIndexOrder` or
//!   `InReverseOrder`), each row by its id, stopping once the window is full. Under a
//!   budget: past `n / factor` rows read by id, `n` the table's rows, it gives up and
//!   starts again on the sort path, the same ranges read as `Ids::Sorted`, or the scan
//!   for an index read whole.
//!
//! The sort itself, [`Held`], is apart from the read, so that an aggregate query and a
//! `SELECT DISTINCT` (`exec/group.rs`) sort the rows they make by it.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ops::{Bound as Edge, ControlFlow};

use super::{Input, Limits, Read, by_id, input_rows, keeps};
use crate::magoi::Connector;
use crate::model::tables::{Collations, Tx, Value};
use crate::sql::Error;
use crate::sql::expr::eval::eval;
use crate::sql::plan::{Access, Ids, Key, Range, Source, Window};

/// A row a statement takes: its id (`None` for a system table's) and its values.
pub(super) type Taken = (Option<u64>, Vec<Value>);

/// The rows `read` takes of `source`, a statement with a tail: the window of the rows
/// the filter keeps, in the order of the keys, or in row id order with none. `LIMIT 0`
/// reads nothing.
pub(super) fn rows<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
) -> Result<Vec<Taken>, Error> {
    if read.window.is_some_and(|w| w.count == 0) {
        return Ok(Vec::new());
    }
    if let (
        Source::Table(table),
        Access::Index {
            index,
            ranges,
            ids: Ids::InIndexOrder | Ids::InReverseOrder,
        },
        Some(window),
    ) = (source, read.access, read.window)
    {
        let rows = tx.index_len(table, index)?;
        if by_id(window.wanted(), rows, read.factor)
            && let Some(taken) = in_order(tx, source, read, window, rows)?
        {
            return Ok(taken);
        }
        // The sort path of the same ranges; of an index read whole, the scan.
        let whole = matches!(
            ranges.as_slice(),
            [Range {
                from: Edge::Unbounded,
                to: Edge::Unbounded
            }]
        );
        let access = if whole {
            Access::Scan
        } else {
            Access::Index {
                index: index.clone(),
                ranges: ranges.clone(),
                ids: Ids::Sorted,
            }
        };
        let read = Read {
            access: &access,
            ..*read
        };
        return sorted(tx, source, &read);
    }
    if read.order.is_empty() {
        let window = read.window.expect("a tail with no keys has a LIMIT");
        return first(tx, source, read, window);
    }
    sorted(tx, source, read)
}

/// The index path: the rows read in the access's order until the window is full, or
/// `None` if the rows read by id reach the budget first, in a table of `rows` rows.
fn in_order<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
    window: Window,
    rows: u64,
) -> Result<Option<Vec<Taken>>, Error> {
    let collations = tx.db().collations();
    let wanted = window.wanted();
    let (mut kept, mut seen) = (0u64, 0u64);
    let mut taken = Vec::new();
    let mut gave_up = false;
    super::read(tx, source, read.access, read.factor, |id, row| {
        seen += 1;
        if keeps(read.filter, &row, collations)? {
            kept += 1;
            if kept > window.offset {
                taken.push((id, row));
            }
            if kept == wanted {
                return Ok(ControlFlow::Break(()));
            }
        }
        if !by_id(seen + 1, rows, read.factor) {
            gave_up = true;
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok((!gave_up).then_some(taken))
}

/// A `LIMIT` with no key: the rows the filter keeps in the order of the read, from the
/// offset on, the read stopped once the window is full.
fn first<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
    window: Window,
) -> Result<Vec<Taken>, Error> {
    let collations = tx.db().collations();
    let wanted = window.wanted();
    let mut kept = 0u64;
    let mut taken = Vec::new();
    super::read(tx, source, read.access, read.factor, |id, row| {
        if !keeps(read.filter, &row, collations)? {
            return Ok(ControlFlow::Continue(()));
        }
        kept += 1;
        if kept > window.offset {
            taken.push((id, row));
        }
        Ok(if kept == wanted {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })?;
    Ok(taken)
}

/// The sort path: every row the filter keeps, keyed, sorted, and cut to the window.
fn sorted<C: Connector>(tx: &Tx<C>, source: &Source, read: &Read<'_>) -> Result<Vec<Taken>, Error> {
    let collations = tx.db().collations();
    let mut held = Held::new(read.order, collations, read.window);
    super::read(tx, source, read.access, read.factor, |id, row| {
        if keeps(read.filter, &row, collations)? {
            held.push(key_values(read.order, &row, collations)?, (id, row));
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(held.into_window())
}

/// The rows of a join with no grouping and no `DISTINCT` (`docs/sql-joins-plan.md`,
/// section 13): with no tail every joined row in the loops' order; with a `LIMIT` alone
/// the first of the loops' order, the loops stopped once the window is full; with keys
/// every row held by the sort and cut to the window. `LIMIT 0` reads nothing.
pub(super) fn joined<C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    keys: &[Key],
    window: Option<Window>,
    limits: Limits,
) -> Result<Vec<Vec<Value>>, Error> {
    if window.is_some_and(|w| w.count == 0) {
        return Ok(Vec::new());
    }
    let collations = tx.db().collations();
    if keys.is_empty() {
        let mut taken = Vec::new();
        let mut kept = 0u64;
        input_rows(tx, input, limits, |row| {
            kept += 1;
            match window {
                Some(w) => {
                    if kept > w.offset {
                        taken.push(row);
                    }
                    Ok(if kept == w.wanted() {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                }
                None => {
                    taken.push(row);
                    Ok(ControlFlow::Continue(()))
                }
            }
        })?;
        return Ok(taken);
    }
    let mut held = Held::new(keys, collations, window);
    input_rows(tx, input, limits, |row| {
        held.push(key_values(keys, &row, collations)?, row);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(held.into_window())
}

/// The values of `keys` for `row`, from left to right.
pub(super) fn key_values(
    keys: &[Key],
    row: &[Value],
    collations: &Collations,
) -> Result<Vec<Value>, Error> {
    keys.iter()
        .map(|key| match eval(&key.value, row, collations) {
            Ok(value) => Ok(value.into_owned()),
            Err(err) => Err(*err),
        })
        .collect()
}

/// How two rows' keys compare: key by key, left to right, each by
/// `Collations::compare` in its collation, reversed for `DESC`.
#[derive(Clone, Copy)]
struct Order<'a> {
    keys: &'a [Key],
    collations: &'a Collations,
}

impl Order<'_> {
    fn compare(&self, a: &[Value], b: &[Value]) -> Ordering {
        for (key, (x, y)) in self.keys.iter().zip(a.iter().zip(b)) {
            let o = self
                .collations
                .compare(key.collation.as_deref(), x, y)
                .expect("a key's values are of its type, in a collation the handle has");
            let o = if key.descending { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    }
}

/// A row held for the sort: its keys' values, the order it arrived in, and the row.
struct Entry<'a, T> {
    keys: Vec<Value>,
    arrived: u64,
    row: T,
    order: Order<'a>,
}

impl<T> Ord for Entry<'_, T> {
    /// By the keys, then by the order of arrival: a total order, so that ties come as
    /// a stable sort leaves them.
    fn cmp(&self, other: &Self) -> Ordering {
        self.order
            .compare(&self.keys, &other.keys)
            .then(self.arrived.cmp(&other.arrived))
    }
}

impl<T> PartialOrd for Entry<'_, T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> PartialEq for Entry<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<T> Eq for Entry<'_, T> {}

/// The rows held for a sort by `keys`, each with its keys' values: every row with no
/// `LIMIT`; with one, at most the rows wanted, the last in the order dropped as each
/// row past them comes. What it gives is what a stable sort of every row, cut to the
/// window, gives.
pub(super) struct Held<'a, T> {
    order: Order<'a>,
    window: Option<Window>,
    heap: BinaryHeap<Entry<'a, T>>,
    arrived: u64,
}

impl<'a, T> Held<'a, T> {
    pub(super) fn new(keys: &'a [Key], collations: &'a Collations, window: Option<Window>) -> Self {
        Self {
            order: Order { keys, collations },
            window,
            heap: BinaryHeap::new(),
            arrived: 0,
        }
    }

    /// Holds `row`, whose keys' values are `keys`, after the rows pushed before it.
    pub(super) fn push(&mut self, keys: Vec<Value>, row: T) {
        let entry = Entry {
            keys,
            arrived: self.arrived,
            row,
            order: self.order,
        };
        self.arrived += 1;
        self.heap.push(entry);
        let most = self.window.map(Window::wanted);
        if most.is_some_and(|most| self.heap.len() as u64 > most) {
            // The greatest is last in the order: no row after it can be in the window.
            self.heap.pop();
        }
    }

    /// The rows of the window, in the order of the keys, ties in the order they
    /// arrived.
    pub(super) fn into_window(self) -> Vec<T> {
        let offset = self.window.map_or(0, |w| w.offset);
        let skip = usize::try_from(offset).unwrap_or(usize::MAX);
        self.heap
            .into_sorted_vec()
            .into_iter()
            .skip(skip)
            .map(|entry| entry.row)
            .collect()
    }
}
