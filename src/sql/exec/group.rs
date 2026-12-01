//! Running an aggregate query and a `SELECT DISTINCT` (`docs/sql-aggregates-plan.md`,
//! section 12). Every row the `WHERE` keeps is read, in row id order whatever the
//! access, since the planner asks an index for `Ids::Sorted`; nothing of the tail
//! stops the read, but `LIMIT 0`, which reads nothing.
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

use super::order::{Held, key_values};
use super::{Factor, Input, Limits, by_id, input_rows, keeps, outputs};
use crate::magoi::Connector;
use crate::model::tables::{Table, Tx, Value};
use crate::sql::Error;
use crate::sql::expr::Bound;
use crate::sql::expr::aggregate::{Ordered, State};
use crate::sql::expr::eval::{Env, eval};
use crate::sql::plan::{Access, Group, Ids, Key, Node, Output, Source, Then, Window};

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
        },
        None => Tail::Sort(Held::new(order, env.collations, *window)),
    };
    let stage = Stage { output, order, env };
    match group {
        Some(group) => {
            for row in grouped(tx, input, env, limits, group, *window)? {
                tail.take(&stage, row)?;
            }
        }
        None => input_rows(tx, input, env, limits, |row| {
            tail.take(&stage, row)?;
            Ok(ControlFlow::Continue(()))
        })?,
    }
    for row in tail.finish(&stage, *window)? {
        if each(row)?.is_break() {
            break;
        }
    }
    Ok(())
}

/// The group rows of `group` its `HAVING` keeps, of `input`'s rows: read in its keys' order
/// where the plan reads so, else, or past its budget, the map's
/// (`docs/sql-ordered-reads-plan.md`, section 12). Not inlined: a frame of its own, under a
/// subquery's run at every level.
#[inline(never)]
fn grouped<C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    env: &Env<'_>,
    limits: Limits,
    group: &Group,
    window: Option<Window>,
) -> Result<Vec<Vec<Value>>, Error> {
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
                        let mut gathered = Gathered::begun(group, collations);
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
    },
}

impl<'a> Tail<'a> {
    /// Takes `row`, a source row or a group row.
    fn take(&mut self, stage: &Stage<'a>, row: Vec<Value>) -> Result<(), Error> {
        match self {
            Tail::Sort(held) => held.push(key_values(stage.order, &row, stage.env)?, row),
            Tail::Distinct { by, found } => {
                let made = outputs(stage.output, &row, stage.env)?;
                let collations = stage.env.collations;
                if let Entry::Vacant(slot) = found.entry(Ordered::new(made, by, collations)) {
                    slot.insert(key_values(stage.order, &row, stage.env)?);
                }
            }
        }
        Ok(())
    }

    /// The result rows: sorted by the keys, ties in the order taken (for a `DISTINCT`,
    /// the order of the result's columns), cut to `window`.
    fn finish(self, stage: &Stage<'a>, window: Option<Window>) -> Result<Vec<Vec<Value>>, Error> {
        match self {
            Tail::Sort(held) => held
                .into_window()
                .iter()
                .map(|row| outputs(stage.output, row, stage.env))
                .collect(),
            Tail::Distinct { found, .. } => {
                let mut held = Held::new(stage.order, stage.env.collations, window);
                for (result, keys) in found {
                    held.push(keys, result.values);
                }
                Ok(held.into_window())
            }
        }
    }
}

/// A group as the read gathers it: its shown row, and each aggregate's state.
struct Gathered<'a> {
    row: Vec<Value>,
    states: Vec<State<'a>>,
}

impl<'a> Gathered<'a> {
    /// A group of `group` begun, of no row yet.
    fn begun(group: &'a Group, collations: &'a crate::model::tables::Collations) -> Self {
        Gathered {
            row: Vec::new(),
            states: (group.aggregates.iter())
                .map(|aggregate| State::new(aggregate, collations))
                .collect(),
        }
    }

    /// Takes `row`, its aggregates' arguments `args`: each aggregate's state, and the row
    /// as the one the group shows where it is the group's `first`, or its value becomes the
    /// least or greatest of the one `min` or `max` whose row the group shows.
    fn take(&mut self, group: &Group, args: &[Option<Value>], row: Vec<Value>, first: bool) {
        let mut shown = first;
        for (i, (state, arg)) in self.states.iter_mut().zip(args).enumerate() {
            let extreme = match arg {
                Some(value) => state.take(value),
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
            Entry::Vacant(slot) => (slot.insert(Gathered::begun(group, collations)), true),
            Entry::Occupied(slot) => (slot.into_mut(), false),
        };
        gathered.take(group, &args, row, first);
        Ok(ControlFlow::Continue(()))
    })?;
    if found.is_empty() && group.keys.is_empty() {
        // With no `GROUP BY`, one group even of no rows: it shows no row.
        let mut gathered = Gathered::begun(group, collations);
        gathered.row = vec![Value::Null; input.width()];
        found.insert(Ordered::new(Vec::new(), &by, collations), gathered);
    }
    let mut rows = Vec::with_capacity(found.len());
    for gathered in found.into_values() {
        rows.push(gathered.ended()?);
    }
    Ok(rows)
}
