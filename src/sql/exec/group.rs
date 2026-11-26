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

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::ControlFlow;

use super::order::{Held, key_values};
use super::{Input, Limits, input_rows, keeps, outputs};
use crate::magoi::Connector;
use crate::model::tables::{Tx, Value};
use crate::sql::Error;
use crate::sql::expr::aggregate::{Ordered, State};
use crate::sql::expr::eval::{Env, eval};
use crate::sql::plan::{Group, Key, Node, Output, Window};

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
            let rows = groups(tx, input, env, limits, group)?;
            // The `HAVING` for every group, before any sort key.
            let mut kept = Vec::with_capacity(rows.len());
            for row in rows {
                if keeps(group.having.as_ref(), &row, env)? {
                    kept.push(row);
                }
            }
            for row in kept {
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
    let begun = || -> Vec<State<'a>> {
        group
            .aggregates
            .iter()
            .map(|aggregate| State::new(aggregate, collations))
            .collect()
    };
    let mut found: BTreeMap<Ordered<'_>, Gathered<'a>> = BTreeMap::new();
    input_rows(tx, input, env, limits, |row| {
        let keys = key_values(&group.keys, &row, env)?;
        let mut args = Vec::with_capacity(group.aggregates.len());
        for aggregate in &group.aggregates {
            args.push(match &aggregate.arg {
                Some(arg) => Some(eval(arg, &row, env).map_err(|e| *e)?.into_owned()),
                None => None,
            });
        }
        let (gathered, mut shown) = match found.entry(Ordered::new(keys, &by, collations)) {
            Entry::Vacant(slot) => {
                let gathered = Gathered {
                    row: Vec::new(),
                    states: begun(),
                };
                (slot.insert(gathered), true)
            }
            Entry::Occupied(slot) => (slot.into_mut(), false),
        };
        for (i, (state, arg)) in gathered.states.iter_mut().zip(&args).enumerate() {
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
            gathered.row = row;
        }
        Ok(ControlFlow::Continue(()))
    })?;
    if found.is_empty() && group.keys.is_empty() {
        // With no `GROUP BY`, one group even of no rows: it shows no row.
        let gathered = Gathered {
            row: vec![Value::Null; input.width()],
            states: begun(),
        };
        found.insert(Ordered::new(Vec::new(), &by, collations), gathered);
    }
    let mut rows = Vec::with_capacity(found.len());
    for gathered in found.into_values() {
        let mut row = gathered.row;
        for state in gathered.states {
            row.push(state.end().map_err(|e| *e)?);
        }
        rows.push(row);
    }
    Ok(rows)
}
