//! Running a compound query (`docs/sql-union-plan.md`, section 6): its arms in the order
//! written, each run by [`query_each`] in the compound's own environment, then its tail.
//!
//! - **A plain `UNION`'s rows given once**: a row of the first `once` arms is dropped if
//!   the rows seen hold one equal to it, as a `SELECT DISTINCT` compares rows (NULL
//!   equal to NULL, TEXT by the column's collation), and is otherwise kept among them,
//!   cloned, and given on: the first met of equal rows is the one given. The rows seen
//!   are dropped once the last of those arms ends, and the rows of the arms after it are
//!   given whole.
//! - **The order**: with no sort key, the rows as the arms give them, arm by arm, so
//!   that a `LIMIT`, an `EXISTS` and a correlated `IN` stop the read when they have what
//!   they need, and an arm past the window's end is not run; with keys, every row held
//!   by the sort, the window's rows given once the last arm ends.
//! - **Each arm** reads with the compound's captured values and subqueries, and has its
//!   own budget of held tables, as each run of a subquery does.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use super::memory::Charge;
use super::order::{Held, key_values};
use super::{Limits, query_each};
use crate::engine::Connector;
use crate::model::tables::{Tx, Value};
use crate::sql::Error;
use crate::sql::expr::aggregate::Ordered;
use crate::sql::expr::eval::Env;
use crate::sql::plan::{Union, Window};

/// What a row is given to: an answer that can stop the rows. A trait object, so that
/// [`query_each`], which runs a compound through here and each arm through itself, is
/// not instantiated without end.
pub(super) type Each<'a> = dyn FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error> + 'a;

/// The result rows of `union` in `env`, each given to `each`, which can stop them: the
/// rows of its arms, a plain `UNION`'s once, sorted by its keys and cut to its window.
/// `LIMIT 0` reads nothing. An error in an arm ends the compound, and is its result.
///
/// Each way is a function of its own, not inlined, and this one only picks: its frame,
/// and [`arms`]'s, sit under every level of subqueries that are compounds while their arms
/// run (`docs/sql-union-plan.md`, section 8).
#[inline(never)]
pub(super) fn rows<C: Connector>(
    tx: &Tx<C>,
    union: &Union,
    env: &Env<'_>,
    limits: Limits,
    each: &mut Each<'_>,
) -> Result<(), Error> {
    match (union.order.is_empty(), union.window) {
        (_, Some(window)) if window.count == 0 => Ok(()),
        (true, None) => arms(tx, union, env, limits, each),
        (true, Some(window)) => first(tx, union, env, limits, window, each),
        (false, _) => sorted(tx, union, env, limits, each),
    }
}

/// A `LIMIT` alone: the rows from the offset on, the read stopped once the window is
/// full.
#[inline(never)]
fn first<C: Connector>(
    tx: &Tx<C>,
    union: &Union,
    env: &Env<'_>,
    limits: Limits,
    window: Window,
    each: &mut Each<'_>,
) -> Result<(), Error> {
    let mut given = 0u64;
    arms(tx, union, env, limits, &mut |row| {
        given += 1;
        if given > window.offset && each(row)?.is_break() {
            return Ok(ControlFlow::Break(()));
        }
        Ok(if given == window.wanted() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })
}

/// With sort keys: every row held by the sort, the window's rows given once the last arm
/// ends. Its own loop over the arms, as [`arms`]'s but that nothing stops it, so that one
/// closure, and no frame of `arms`, sits between an arm's read and a sort key's
/// subqueries at every level of subqueries that are compounds (section 8).
#[inline(never)]
fn sorted<C: Connector>(
    tx: &Tx<C>,
    union: &Union,
    env: &Env<'_>,
    limits: Limits,
    each: &mut Each<'_>,
) -> Result<(), Error> {
    let mut held = Held::new(&union.order, env, union.window);
    let mut seen = Seen::new(env);
    for (a, arm) in union.arms.iter().enumerate() {
        if a == union.once {
            seen = Seen::new(env);
        }
        let once = a < union.once;
        query_each(tx, arm, env, limits, |row| match once {
            true => match fresh(&mut seen, row, union, env) {
                Some(row) => keyed(&mut held, union, row, env),
                None => Ok(ControlFlow::Continue(())),
            },
            false => keyed(&mut held, union, row, env),
        })?;
    }
    window(held, env, each)
}

/// `row` held with its sort keys' values, which may run subqueries: apart from
/// [`sorted`]'s frame and its closure's, and not inlined.
#[inline(never)]
fn keyed(
    held: &mut Held<'_, Vec<Value>>,
    union: &Union,
    row: Vec<Value>,
    env: &Env<'_>,
) -> Result<ControlFlow<()>, Error> {
    let keys = key_values(&union.order, &row, env)?;
    held.push(keys, row);
    Ok(ControlFlow::Continue(()))
}

/// The window's rows of `held`, in order, each given to `each`, which can stop them.
#[inline(never)]
fn window(held: Held<'_, Vec<Value>>, env: &Env<'_>, each: &mut Each<'_>) -> Result<(), Error> {
    for row in held.window_rows(env)? {
        if each(row)?.is_break() {
            break;
        }
    }
    Ok(())
}

/// The rows of `union`'s arms in turn, each given to `each`, which can stop them, and no
/// later arm started then: a row of the first `once` arms given unless it equals one
/// given before, the rows of the others every one.
#[inline(never)]
fn arms<C: Connector>(
    tx: &Tx<C>,
    union: &Union,
    env: &Env<'_>,
    limits: Limits,
    each: &mut Each<'_>,
) -> Result<(), Error> {
    let mut seen = Seen::new(env);
    for (a, arm) in union.arms.iter().enumerate() {
        if a == union.once {
            // No row of an appended arm is compared: the rows seen are dropped.
            seen = Seen::new(env);
        }
        let once = a < union.once;
        let mut stopped = false;
        query_each(tx, arm, env, limits, |row| {
            let row = match once {
                true => match fresh(&mut seen, row, union, env) {
                    Some(row) => row,
                    None => return Ok(ControlFlow::Continue(())),
                },
                false => row,
            };
            let flow = each(row)?;
            stopped = flow.is_break();
            Ok(flow)
        })?;
        if stopped {
            break;
        }
    }
    Ok(())
}

/// The rows seen of the arms given once.
struct Seen<'a> {
    rows: BTreeSet<Ordered<'a>>,
    charge: Charge<'a>,
}

impl<'a> Seen<'a> {
    fn new(env: &Env<'a>) -> Self {
        Seen {
            rows: BTreeSet::new(),
            charge: Charge::new(env),
        }
    }
}

/// `row`, of an arm given once, if `seen` holds no row equal to it, and then cloned into
/// it; else `None`. Not inlined, so that the closure in [`arms`], which sits under the
/// rest of the run of each row, holds none of it.
#[inline(never)]
fn fresh<'a>(
    seen: &mut Seen<'a>,
    row: Vec<Value>,
    union: &'a Union,
    env: &Env<'a>,
) -> Option<Vec<Value>> {
    let row = Ordered::new(row, &union.by, env.collations);
    if seen.rows.contains(&row) {
        return None;
    }
    let given = row.values.clone();
    seen.charge.take_row(&given);
    seen.rows.insert(row);
    Some(given)
}
