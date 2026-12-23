//! Running an aggregate query and a `SELECT DISTINCT` (`docs/sql-aggregates-plan.md`,
//! section 12). Every row the `WHERE` keeps is read, in row id order whatever the
//! access, since the planner asks an index for `Ids::Sorted`; nothing of the tail
//! stops the read, but `LIMIT 0`, which reads nothing. A grouping read in its keys' order
//! (below), one read by hops and one answered from an index (`docs/sql-new-reads-plan.md`,
//! sections 9 and 10) are read otherwise.
//!
//! **An aggregate query**: for each row kept, each key and then each aggregate's
//! argument is evaluated, from left to right, and the row's group found by its keys, in
//! an ordered map, by comparison (there is no hashing); a group made by the row keeps
//! it whole as its shown row, and in a query with one `min` or `max` a row whose value
//! becomes the group's least or greatest takes that place. When the read ends, each
//! group in the order of its keys gives its group row, its shown row's columns and then
//! its aggregates' results (an INTEGER `sum` outside `i64` failing there); the
//! `HAVING` is evaluated for each; then the sort keys for each kept, the rows sorted
//! and cut to the window, and the outputs made for the window's rows alone. With no
//! `GROUP BY` there is one group, there even when no row is, its columns all NULL.
//!
//! **`SELECT DISTINCT`** puts a stage after the `WHERE` of a plain query, or after the
//! `HAVING`: the outputs of each row (or group row), and for a result row not met
//! before its sort keys, from that row; one equal to a row met before is dropped. The
//! result rows held, in the order of their columns, are then sorted and cut.
//!
//! **A grouping read in its keys' order** (`docs/sql-ordered-reads-plan.md`, section 12):
//! its rows come in the order of its keys, a group's in row id order, so a group ends at
//! the first row whose keys differ, by [`Ordered`]'s comparison; its `HAVING` is then
//! evaluated, and the read stops once the window's end is reached. No map is held. Past
//! its budget, rows read before the filter, it gives up and reads its fallback, the
//! cheapest read sorted, grouped by the map from the start. **The groups read backwards**
//! (`Group::backward`) are the map's, last to first.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::ControlFlow;

use super::join::held_bytes;
use super::memory::{Charge, Handed};
use super::order::{Held, key_values};
use super::{Factor, Input, Limits, bounds, by_id, get, input_rows, keeps, no_entry, outputs};
use crate::engine::Connector;
use crate::model::tables::{Table, Tx, Value};
use crate::sql::Error;
use crate::sql::expr::Bound;
use crate::sql::expr::aggregate::{Ordered, State};
use crate::sql::expr::eval::{Env, eval};
use crate::sql::plan::{
    Access, Answered, FromIndex, Group, Hopped, Hops, Ids, Key, Node, Output, Source, Then, Window,
};

/// Runs `node`, a [`Node::Query`] or a [`Node::Join`] with a grouping or a `DISTINCT`,
/// whose rows `input` gives (`docs/sql-joins-plan.md`, section 13: a join's group row is
/// the joined row's columns, then the aggregates), in `env`: each result row given to
/// `each`, which can stop them, once every row is read.
pub(super) fn query<C: Connector>(
    tx: &Tx<C>,
    node: &Node,
    input: Input<'_>,
    env: &Env<'_>,
    limits: Limits,
    mut each: impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    let (output, order, window, group, distinct) = match node {
        Node::Query {
            output,
            order,
            window,
            group,
            distinct,
            ..
        }
        | Node::Join {
            output,
            order,
            window,
            group,
            distinct,
            ..
        } => (output, order, window, group, distinct),
        _ => unreachable!("a query plans as a query"),
    };
    if window.is_some_and(|w| w.count == 0) {
        return Ok(());
    }
    let mut tail = match distinct {
        Some(by) => Tail::Distinct {
            by,
            found: BTreeMap::new(),
            charge: Charge::new(env),
        },
        None => Tail::Sort(Held::new(order, env, *window)),
    };
    let stage = Stage { output, order, env };
    match group {
        Some(group) => {
            for row in grouped(tx, input, env, limits, group, *window, true)? {
                tail.take(&stage, row)?;
            }
        }
        None => input_rows(tx, input, env, limits, |row| {
            tail.take(&stage, row)?;
            Ok(ControlFlow::Continue(()))
        })?,
    }
    for row in Handed::new(tail.finish(&stage, *window)?, env) {
        if each(row)?.is_break() {
            break;
        }
    }
    Ok(())
}

/// The group rows of `group` its `HAVING` keeps, of `input`'s rows: where `indexes`, answered
/// from indexes or read by hops where the plan says ([`from_indexes`]); read in its keys' order
/// where the plan reads so, else, or past its budget, the map's
/// (`docs/sql-ordered-reads-plan.md`, section 12). Not inlined: a frame of its own, under a
/// subquery's run at every level, which hands the new reads on whole, so that it holds no slot
/// of theirs.
#[inline(never)]
fn grouped<C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    env: &Env<'_>,
    limits: Limits,
    group: &Group,
    window: Option<Window>,
    indexes: bool,
) -> Result<Vec<Vec<Value>>, Error> {
    if indexes && (group.from_index.is_some() || group.hops.is_some()) {
        return from_indexes(tx, input, env, limits, group, window);
    }
    let (Some(read), Some(window)) = (in_order(input), window) else {
        return mapped(tx, input, env, limits, group);
    };
    if let Some(kept) = groups_in_order(tx, read, env, limits, group, window)? {
        return Ok(kept);
    }
    let then = read.then;
    // An index read whole falls back on the scan, its rows in row id order as the ids sorted.
    let access = match super::join::is_whole(&then.ranges) {
        true => Access::Scan,
        false => Access::index(then.index.clone(), then.ranges.clone(), Ids::Sorted),
    };
    let input = Input::Table {
        source: read.source,
        access: &access,
        filter: then.filter.as_ref(),
    };
    mapped(tx, input, env, limits, group)
}

/// The group rows of `group` read from its indexes (`docs/sql-new-reads-plan.md`): its one
/// group answered (section 9), or its groups by hops (section 10), past their budget the read
/// the plan holds, as [`grouped`] reads it (stage 7's in its keys' order, or the map's). Not
/// inlined.
#[inline(never)]
fn from_indexes<C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    env: &Env<'_>,
    limits: Limits,
    group: &Group,
    window: Option<Window>,
) -> Result<Vec<Vec<Value>>, Error> {
    if let Some(answered) = &group.from_index {
        return answered_rows(tx, input, env, limits, group, answered);
    }
    if let Some(hops) = &group.hops
        && let Some(rows) = hopped(tx, input, env, group, hops)?
    {
        return Ok(rows);
    }
    grouped(tx, input, env, limits, group, window, false)
}

/// The group row of `group`, `answered` from indexes (`docs/sql-new-reads-plan.md`, section
/// 9), where its `HAVING` keeps it: a count of each range's entries; an end the first or last
/// entry past the column's NULLs, its row read by id, a `max` that shows its row (or whose
/// value is not exact) its value's run's first entry's row, the tied row of the lowest id, as
/// the map's; with no value, NULL, and for the row shown the first of the NULL point's where the
/// `WHERE`'s range admits the column's NULLs, else none. With a
/// filter left, each of those the first entry whose row the filter keeps, within the end's
/// budget, and past it every row read and grouped ([`mapped`]). The group row is the row
/// shown's columns, NULLs where none is, then the aggregates. Not inlined.
#[inline(never)]
fn answered_rows<C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    env: &Env<'_>,
    limits: Limits,
    group: &Group,
    answered: &Answered,
) -> Result<Vec<Vec<Value>>, Error> {
    use std::ops::Bound::Included;
    let Input::Table {
        source: Source::Table(table, _),
        filter,
        ..
    } = input
    else {
        unreachable!("a grouping answered from an index reads a table");
    };
    let mut shown: Option<Vec<Value>> = None;
    let mut values = Vec::with_capacity(answered.aggregates.len());
    for part in &answered.aggregates {
        values.push(match part {
            FromIndex::Count { index, ranges } => {
                let mut n = 0u64;
                for range in ranges {
                    let (from, to) = bounds(range);
                    n += tx.index_count(table, index, from, to)?;
                }
                Value::Integer(n as i64)
            }
            FromIndex::End {
                index,
                prefix,
                range,
                column,
                max,
                shows,
                exact,
                budget,
                nulls,
            } => {
                // The entry's value, where nothing asks for the row (`docs/sql-new-reads-plan.md`,
                // section 14).
                let alone = (filter.is_none() && prefix.is_empty() && !*shows && *exact)
                    && first_place(table, index) == Some(*column)
                    && table.entry_value(index);
                if alone {
                    let (from, to) = bounds(range);
                    let entry = match max {
                        false => tx.index_entries(table, index, from, to)?.next(),
                        true => tx.index_entries_rev(table, index, from, to)?.next(),
                    };
                    match entry.transpose()? {
                        None => {
                            values.push(Value::Null);
                            continue;
                        }
                        Some((_, Some(value))) => {
                            values.push(value);
                            continue;
                        }
                        Some((_, None)) => {}
                    }
                }
                let mut walk = Kept::new(tx, table, index, filter, env, limits, *budget)?;
                let key_of = |value: Value| -> Vec<Value> {
                    prefix.iter().cloned().chain([value]).collect()
                };
                let (from, to) = bounds(range);
                let found = match max {
                    false => walk.first(tx.index_range(table, index, from, to)?)?,
                    true => walk.first(tx.index_range_rev(table, index, from, to)?)?,
                };
                match found {
                    Walked::GaveUp => return mapped(tx, input, env, limits, group),
                    Walked::Kept(id, mut row) => {
                        if *max && (*shows || !*exact) {
                            let key = key_of(row[*column].clone());
                            let ids =
                                tx.index_range(table, index, Included(&key), Included(&key))?;
                            row = match walk.first(ids)? {
                                Walked::Kept(_, row) => row,
                                Walked::GaveUp => return mapped(tx, input, env, limits, group),
                                Walked::None => return Err(no_entry(tx, table, id)),
                            };
                        }
                        let value = row[*column].clone();
                        if *shows {
                            shown = Some(row);
                        }
                        value
                    }
                    // The row shown with no value: the first of the NULL point's, where the
                    // range admits the column's NULLs; else no row.
                    Walked::None => {
                        if *shows && *nulls {
                            let key = key_of(Value::Null);
                            let ids =
                                tx.index_range(table, index, Included(&key), Included(&key))?;
                            match walk.first(ids)? {
                                Walked::Kept(_, row) => shown = Some(row),
                                Walked::GaveUp => return mapped(tx, input, env, limits, group),
                                Walked::None => {}
                            }
                        }
                        Value::Null
                    }
                }
            }
        });
    }
    let mut row = shown.unwrap_or_else(|| vec![Value::Null; input.width()]);
    row.extend(values);
    match keeps(group.having.as_ref(), &row, env)? {
        true => Ok(vec![row]),
        false => Ok(Vec::new()),
    }
}

/// The group rows of `group` read by `hops` along an index (`docs/sql-new-reads-plan.md`,
/// section 10), those its `HAVING` keeps, in the map's order (last to first where its groups
/// are read backwards): a hop the first entry past the last group's point (the last before it),
/// its row by id the group's keys; a count the point's entries; an end its first or last entry
/// past the column's NULLs, as section 9's; the row shown the extreme's, or the point's first,
/// the group's first by id. Read backwards with no stop, every group is read and the `HAVING`
/// evaluated first to last, as the map does. `None` past the budget of hops, nothing given. Not
/// inlined.
#[inline(never)]
fn hopped<C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    env: &Env<'_>,
    group: &Group,
    hops: &Hops,
) -> Result<Option<Vec<Vec<Value>>>, Error> {
    use std::ops::Bound::{Excluded, Included};
    let Input::Table {
        source: Source::Table(table, _),
        ..
    } = input
    else {
        unreachable!("a grouping read by hops reads a table");
    };
    let index = hops.index.as_str();
    let first = |from: std::ops::Bound<&[Value]>, to: std::ops::Bound<&[Value]>, last: bool| {
        let id = match last {
            false => tx.index_range(table, index, from, to)?.next(),
            true => tx.index_range_rev(table, index, from, to)?.next(),
        };
        Ok::<_, Error>(id.transpose()?)
    };
    let entry = |from: std::ops::Bound<&[Value]>, to: std::ops::Bound<&[Value]>, last: bool| {
        let entry = match last {
            false => tx.index_entries(table, index, from, to)?.next(),
            true => tx.index_entries_rev(table, index, from, to)?.next(),
        };
        Ok::<_, Error>(entry.transpose()?)
    };
    // A hop's key from its entry where the group's row is nothing but it
    // (`docs/sql-new-reads-plan.md`, section 14), as the plan decided it (`Hops::keyed_alone`):
    // one key, the index's first column, which its entries give, no row shown, and no other
    // column named.
    let keyed_alone = match hops.keys[..] {
        [p] if hops.keyed_alone => Some(p),
        _ => None,
    };
    debug_assert!(
        keyed_alone.is_none_or(|p| {
            hops.prefix.is_empty()
                && !hops.first
                && hops.shows.is_none()
                && first_place(table, index) == Some(p)
                && table.entry_value(index)
        }),
        "a hop keyed alone reads its key from the index's first column"
    );
    let (mut from, mut to) = (hops.range.from.clone(), hops.range.to.clone());
    let mut kept: Vec<Vec<Value>> = Vec::new();
    let mut charge = Charge::new(env);
    let budget = hops.budget;
    // Under the tests' one-row budget, a grouping of more than one group gives up.
    #[cfg(test)]
    let budget = match super::order::budget::one_row() {
        true => Some(1),
        false => budget,
    };
    let in_map_order = group.backward && hops.stop.is_none();
    let mut hopped = 0u64;
    loop {
        let (lower, upper) = (
            from.as_ref().map(Vec::as_slice),
            to.as_ref().map(Vec::as_slice),
        );
        let Some((id, given)) = entry(lower, upper, group.backward)? else {
            break;
        };
        // The budget is of groups: the hop that finds none past the last is free.
        if budget.is_some_and(|budget| hopped >= budget) {
            return Ok(None);
        }
        hopped += 1;
        let mut row = match (keyed_alone, given) {
            (Some(p), Some(value)) => {
                let mut row = vec![Value::Null; table.columns().len()];
                row[p] = value;
                row
            }
            _ => get(tx, table, id)?,
        };
        let point: Vec<Value> = (hops.prefix.iter().cloned())
            .chain(hops.keys.iter().map(|&p| row[p].clone()))
            .collect();
        // Read backwards, the hop's entry is the point's last: where the plan says, its first by
        // id is read for the row the group shows.
        if hops.first {
            let id = first(Included(&point), Included(&point), false)?
                .ok_or_else(|| no_entry(tx, table, id))?;
            row = get(tx, table, id)?;
        }
        let mut shown: Option<Vec<Value>> = None;
        let mut values = Vec::with_capacity(hops.aggregates.len());
        for (i, aggregate) in hops.aggregates.iter().enumerate() {
            values.push(match aggregate {
                Hopped::Count => {
                    let n = tx.index_count(table, index, Included(&point), Included(&point))?;
                    Value::Integer(n as i64)
                }
                Hopped::End { column, max, exact } => {
                    let shows = hops.shows == Some(i);
                    let nulls: Vec<Value> = point.iter().cloned().chain([Value::Null]).collect();
                    match first(Excluded(&nulls), Included(&point), *max)? {
                        Some(id) => {
                            let mut end = get(tx, table, id)?;
                            if *max && (shows || !*exact) {
                                let key: Vec<Value> = point
                                    .iter()
                                    .cloned()
                                    .chain([end[*column].clone()])
                                    .collect();
                                let id = first(Included(&key), Included(&key), false)?
                                    .ok_or_else(|| no_entry(tx, table, id))?;
                                end = get(tx, table, id)?;
                            }
                            let value = end[*column].clone();
                            if shows {
                                shown = Some(end);
                            }
                            value
                        }
                        None => {
                            if shows
                                && let Some(id) = first(Included(&nulls), Included(&nulls), false)?
                            {
                                shown = Some(get(tx, table, id)?);
                            }
                            Value::Null
                        }
                    }
                }
            });
        }
        let mut grouped = shown.unwrap_or(row);
        grouped.extend(values);
        if in_map_order {
            charge.take_row(&grouped);
            kept.push(grouped);
        } else if keeps(group.having.as_ref(), &grouped, env)? {
            charge.take_row(&grouped);
            kept.push(grouped);
            if hops.stop.is_some_and(|stop| kept.len() as u64 >= stop) {
                break;
            }
        }
        match group.backward {
            false => from = Excluded(point),
            true => to = Excluded(point),
        }
    }
    // Read backwards with no stop, the `HAVING` in the map's order, first to last, so that a
    // failure is the one the sort meets (`docs/sql-ordered-reads-plan.md`, section 15).
    if in_map_order {
        let mut having = Vec::with_capacity(kept.len());
        for row in kept.into_iter().rev() {
            if keeps(group.having.as_ref(), &row, env)? {
                having.push(row);
            }
        }
        having.reverse();
        kept = having;
    }
    Ok(Some(kept))
}

/// The place in `table` of the first column of its index `index`.
fn first_place(table: &Table, index: &str) -> Option<usize> {
    let ix = table.indexes().find(|ix| ix.name() == index)?;
    let name = ix.columns().first()?;
    table
        .columns()
        .iter()
        .position(|c| c.name() == name.as_str())
}

/// What [`Kept::first`] found.
enum Walked {
    /// The id and the row of the first entry the filter keeps.
    Kept(u64, Vec<Value>),
    /// No entry, or none the filter keeps.
    None,
    /// Past the budget: nothing found.
    GaveUp,
}

/// An end's walk of an index's entries (`docs/sql-new-reads-plan.md`, section 9): each
/// entry's row read by id and tried against the filter left, the rows read counted against a
/// budget, the plan's or, where it is less, the rows a walk of the table reads as cheaply.
struct Kept<'a, 'e, C: Connector> {
    tx: &'a Tx<C>,
    table: &'a Table,
    filter: Option<&'a Bound>,
    env: &'a Env<'e>,
    /// The rows read, and the most it reads; with no filter the first entry is taken.
    read: u64,
    most: Option<u64>,
}

impl<'a, 'e, C: Connector> Kept<'a, 'e, C> {
    fn new(
        tx: &'a Tx<C>,
        table: &'a Table,
        index: &str,
        filter: Option<&'a Bound>,
        env: &'a Env<'e>,
        limits: Limits,
        budget: Option<u64>,
    ) -> Result<Self, Error> {
        let most = match (budget, filter) {
            (Some(budget), Some(_)) => {
                let rows = tx.index_len(table, index)?;
                let factor = limits.factor.at(rows);
                let walk = rows / factor.max(1);
                #[cfg(test)]
                let budget = match super::order::budget::one_row() {
                    true => 1,
                    false => budget,
                };
                Some(budget.min(walk.max(1)))
            }
            _ => None,
        };
        Ok(Kept {
            tx,
            table,
            filter,
            env,
            read: 0,
            most,
        })
    }

    /// The row of the first of `ids` the filter keeps, each read by id, within the budget.
    fn first(
        &mut self,
        ids: impl Iterator<Item = Result<u64, crate::engine::Error>>,
    ) -> Result<Walked, Error> {
        for id in ids {
            if self.most.is_some_and(|most| self.read >= most) {
                return Ok(Walked::GaveUp);
            }
            self.read += 1;
            let id = id?;
            let row = get(self.tx, self.table, id)?;
            if self.most.is_none() || keeps(self.filter, &row, self.env)? {
                return Ok(Walked::Kept(id, row));
            }
        }
        Ok(Walked::None)
    }
}

/// The group rows of `group` the map gives, every row `input` gives gathered, those its
/// `HAVING` keeps, evaluated for every group in the map's order before any sort key, and
/// last to first where its groups are read backwards (`docs/sql-ordered-reads-plan.md`,
/// section 12).
fn mapped<C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    env: &Env<'_>,
    limits: Limits,
    group: &Group,
) -> Result<Vec<Vec<Value>>, Error> {
    let rows = groups(tx, input, env, limits, group)?;
    let mut kept = Vec::with_capacity(rows.len());
    // The `HAVING` in the map's order, so that a failure is the one the sort meets.
    for row in rows {
        if keeps(group.having.as_ref(), &row, env)? {
            kept.push(row);
        }
    }
    if group.backward {
        kept.reverse();
    }
    Ok(kept)
}

/// A grouping's read in its keys' order, as the plan gives it: its source, a table's, the
/// access, its filter, and the budget and fallback of its `Then`.
#[derive(Clone, Copy)]
struct InOrder<'a> {
    source: &'a Source,
    table: &'a Table,
    access: &'a Access,
    index: &'a str,
    filter: Option<&'a Bound>,
    then: &'a Then,
}

/// `input`'s read in an index's order with a fallback, where it is one: a grouping read in
/// its keys' order (`docs/sql-ordered-reads-plan.md`, section 12).
fn in_order<'a>(input: Input<'a>) -> Option<InOrder<'a>> {
    match input {
        Input::Table {
            source: source @ Source::Table(table, _),
            access:
                access @ Access::Index {
                    index,
                    ids: Ids::InIndexOrder,
                    then: Some(then),
                    ..
                },
            filter,
        } => Some(InOrder {
            source,
            table,
            access,
            index,
            filter,
            then,
        }),
        _ => None,
    }
}

/// The group rows of `group`, read in its keys' order (`docs/sql-ordered-reads-plan.md`,
/// section 12): a group ended at the first row of the next, or at the read's end, its
/// `HAVING` evaluated and, kept, the group row given, until `window`'s end is reached; or
/// `None`, nothing given, where the rows read reach the budget first: in a table of `rows`
/// rows, fewer than `rows / factor` by id, and no more than its `Then`'s budget under the
/// factor of the table's length.
#[inline(never)]
fn groups_in_order<'a, C: Connector>(
    tx: &Tx<C>,
    read: InOrder<'_>,
    env: &Env<'a>,
    limits: Limits,
    group: &'a Group,
    window: Window,
) -> Result<Option<Vec<Vec<Value>>>, Error> {
    let rows = tx.index_len(read.table, read.index)?;
    let factor = limits.factor.at(rows);
    let most = match limits.factor {
        Factor::Measured => Some(read.then.budget),
        _ => None,
    };
    #[cfg(test)]
    let most = match super::order::budget::one_row() {
        true => Some(1),
        false => most,
    };
    let wanted = window.wanted();
    if !by_id(wanted, rows, factor) {
        return Ok(None);
    }
    let collations = env.collations;
    let by: Vec<Option<String>> = group.keys.iter().map(|k| k.collation.clone()).collect();
    let mut current: Option<(Ordered<'_>, Gathered<'a>)> = None;
    let mut kept: Vec<Vec<Value>> = Vec::new();
    let mut charge = Charge::new(env);
    let (mut seen, mut gave_up, mut full) = (0u64, false, false);
    super::read(
        tx,
        read.source,
        read.access,
        env,
        limits.factor,
        |_id, row| {
            seen += 1;
            if keeps(read.filter, &row, env)? {
                let keys = Ordered::new(key_values(&group.keys, &row, env)?, &by, collations);
                // A group ends at the first row of the next.
                if current.as_ref().is_some_and(|(at, _)| *at != keys)
                    && let Some((_, ended)) = current.take()
                {
                    let ended = ended.ended()?;
                    if keeps(group.having.as_ref(), &ended, env)? {
                        charge.take_row(&ended);
                        kept.push(ended);
                        if kept.len() as u64 == wanted {
                            full = true;
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                }
                // The arguments of a row gathered alone, once (a slot of this frame, which
                // sits under a subquery's run at every level): the first row of a group past
                // the window is never gathered.
                let args = arguments(group, &row, env)?;
                match &mut current {
                    Some((_, gathered)) => gathered.take(group, &args, row, false),
                    None => {
                        let mut gathered = Gathered::begun(group, &keys.values, env);
                        gathered.take(group, &args, row, true);
                        current = Some((keys, gathered));
                    }
                }
            }
            if !by_id(seen + 1, rows, factor) || most.is_some_and(|most| seen >= most) {
                gave_up = true;
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        },
    )?;
    if gave_up {
        return Ok(None);
    }
    // The last group ends with the read.
    if !full && let Some((_, ended)) = current {
        let ended = ended.ended()?;
        if keeps(group.having.as_ref(), &ended, env)? {
            kept.push(ended);
        }
    }
    Ok(Some(kept))
}

/// What the stages after the groups read of the plan: the outputs, the sort keys, and
/// the environment.
struct Stage<'a> {
    output: &'a [Output],
    order: &'a [Key],
    env: &'a Env<'a>,
}

/// The rows a query gives once grouped, or once read for a plain `SELECT DISTINCT`.
enum Tail<'a> {
    /// Each row held with its sort keys' values; the outputs made for the window's
    /// rows alone.
    Sort(Held<'a, Vec<Value>>),
    /// Each result row that differs, by the collations of `by`, held in the order of
    /// its columns with the sort keys' values of the row kept, the first met.
    Distinct {
        by: &'a [Option<String>],
        found: BTreeMap<Ordered<'a>, Vec<Value>>,
        charge: Charge<'a>,
    },
}

impl<'a> Tail<'a> {
    /// Takes `row`, a source row or a group row.
    fn take(&mut self, stage: &Stage<'a>, row: Vec<Value>) -> Result<(), Error> {
        match self {
            Tail::Sort(held) => {
                // The groups are all made before the first is taken.
                if stage.env.subqueries.stopped() {
                    return super::stopped();
                }
                held.push(key_values(stage.order, &row, stage.env)?, row);
            }
            Tail::Distinct { by, found, charge } => {
                let made = outputs(stage.output, &row, stage.env)?;
                let collations = stage.env.collations;
                if let Entry::Vacant(slot) = found.entry(Ordered::new(made, by, collations)) {
                    let keys = key_values(stage.order, &row, stage.env)?;
                    charge.take_row(&slot.key().values);
                    charge.take_row(&keys);
                    slot.insert(keys);
                }
            }
        }
        Ok(())
    }

    /// The result rows: sorted by the keys, ties in the order taken (for a `DISTINCT`,
    /// the order of the result's columns), cut to `window`.
    fn finish(self, stage: &Stage<'a>, window: Option<Window>) -> Result<Vec<Vec<Value>>, Error> {
        match self {
            Tail::Sort(held) => {
                // Every result row is made before the first is given: each group row is let go
                // of as its own is made, and those made are counted.
                let mut charge = Charge::new(stage.env);
                (held.window_rows(stage.env)?.into_iter())
                    .map(|row| {
                        let made = outputs(stage.output, &row, stage.env)?;
                        charge.take_row(&made);
                        Ok(made)
                    })
                    .collect()
            }
            Tail::Distinct { found, charge, .. } => {
                // The sort counts each row as it takes it.
                drop(charge);
                let mut held = Held::new(stage.order, stage.env, window);
                for (result, keys) in found {
                    held.push(keys, result.values);
                }
                held.window_rows(stage.env)
            }
        }
    }
}

/// A group as the read gathers it: its shown row, and each aggregate's state.
struct Gathered<'a> {
    row: Vec<Value>,
    states: Vec<State<'a>>,
    /// The bytes of the group's keys, its row and its states, and of what those keep.
    charge: Charge<'a>,
}

impl<'a> Gathered<'a> {
    /// A group of `group` begun, of no row yet, its keys' values `keys`.
    fn begun(group: &'a Group, keys: &[Value], env: &Env<'a>) -> Self {
        let states: Vec<State<'a>> = (group.aggregates.iter())
            .map(|aggregate| State::new(aggregate, env.collations))
            .collect();
        let mut charge = Charge::new(env);
        charge.take(|| held_bytes(keys) + size_of_val(&states[..]) as u64);
        Gathered {
            row: Vec::new(),
            states,
            charge,
        }
    }

    /// Takes `row`, its aggregates' arguments `args`: each aggregate's state, and the row
    /// as the one the group shows where it is the group's `first`, or its value becomes the
    /// least or greatest of the one `min` or `max` whose row the group shows.
    fn take(&mut self, group: &Group, args: &[Option<Value>], row: Vec<Value>, first: bool) {
        let mut shown = first;
        for (i, (state, arg)) in self.states.iter_mut().zip(args).enumerate() {
            let extreme = match arg {
                Some(value) => {
                    let held = state.held();
                    let extreme = state.take(value);
                    if state.held() != held {
                        self.charge.give(|| held);
                        self.charge.take(|| state.held());
                    }
                    extreme
                }
                None => {
                    state.take_row();
                    false
                }
            };
            if extreme && group.shown == Some(i) {
                shown = true;
            }
        }
        if shown {
            self.charge.give(|| held_bytes(&self.row));
            self.charge.take_row(&row);
            self.row = row;
        }
    }

    /// The group row: the shown row's columns, then each aggregate's result, an INTEGER
    /// `sum` outside `i64` failing here.
    fn ended(self) -> Result<Vec<Value>, Error> {
        let mut row = self.row;
        for state in self.states {
            row.push(state.end().map_err(|e| *e)?);
        }
        Ok(row)
    }
}

/// The arguments of `group`'s aggregates for `row`, from left to right.
fn arguments(group: &Group, row: &[Value], env: &Env<'_>) -> Result<Vec<Option<Value>>, Error> {
    let mut args = Vec::with_capacity(group.aggregates.len());
    for aggregate in &group.aggregates {
        args.push(match &aggregate.arg {
            Some(arg) => Some(eval(arg, row, env).map_err(|e| *e)?.into_owned()),
            None => None,
        });
    }
    Ok(args)
}

/// The group rows of `group`, in the order of its keys: every row `input` gives,
/// gathered by its keys, and each group ended.
fn groups<'a, C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    env: &Env<'a>,
    limits: Limits,
    group: &'a Group,
) -> Result<Vec<Vec<Value>>, Error> {
    let collations = env.collations;
    let by: Vec<Option<String>> = group.keys.iter().map(|k| k.collation.clone()).collect();
    let mut found: BTreeMap<Ordered<'_>, Gathered<'a>> = BTreeMap::new();
    input_rows(tx, input, env, limits, |row| {
        let keys = key_values(&group.keys, &row, env)?;
        let args = arguments(group, &row, env)?;
        let (gathered, first) = match found.entry(Ordered::new(keys, &by, collations)) {
            Entry::Vacant(slot) => {
                let begun = Gathered::begun(group, &slot.key().values, env);
                (slot.insert(begun), true)
            }
            Entry::Occupied(slot) => (slot.into_mut(), false),
        };
        gathered.take(group, &args, row, first);
        Ok(ControlFlow::Continue(()))
    })?;
    if found.is_empty() && group.keys.is_empty() {
        // With no `GROUP BY`, one group even of no rows: it shows no row.
        let mut gathered = Gathered::begun(group, &[], env);
        gathered.row = vec![Value::Null; input.width()];
        found.insert(Ordered::new(Vec::new(), &by, collations), gathered);
    }
    let mut rows = Vec::with_capacity(found.len());
    for gathered in found.into_values() {
        rows.push(gathered.ended()?);
    }
    Ok(rows)
}
