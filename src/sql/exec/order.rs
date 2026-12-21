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
//!   budget: past `n / factor` rows read by id, `n` the table's rows, or past the plan's
//!   own where it gives one, it gives up onto its fallback on the sort path: the read the
//!   plan names, else the same ranges read as `Ids::Sorted`, or the scan for an index read
//!   whole. Where the access says (`carry`), the fallback carries on ([`carried_on`]): the
//!   rows taken are kept and the ids read are passed over; else it starts again.
//!
//! The sort itself, [`Held`], is apart from the read, so that an aggregate query and a
//! `SELECT DISTINCT` (`exec/group.rs`) sort the rows they make by it.

use std::cmp::Ordering;
use std::collections::{BTreeSet, BinaryHeap};
use std::ops::ControlFlow;

use super::join::{self, View, held_bytes};
use super::memory::{Charge, Row};
use super::{Factor, Input, Limits, Read, by_id, input_rows, keeps};
use crate::engine::Connector;
use crate::model::tables::{Collations, Table, Tx, Value};
use crate::sql::Error;
use crate::sql::expr::eval::{Env, eval};
use crate::sql::plan::index::Made;
use crate::sql::plan::{Access, Fallback, Fill, Ids, Key, KeysHeld, Source, Step, Window};

/// A row a statement takes: its id (`None` for a system table's) and its values.
pub(super) type Taken = (Option<u64>, Vec<Value>);

/// The rows `read` takes of `source`, a statement with a tail: the window of the rows
/// the filter keeps, in the order of the keys, or in row id order with none. `LIMIT 0`
/// reads nothing.
pub(super) fn rows<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
    env: &Env<'_>,
) -> Result<Vec<Taken>, Error> {
    if read.window.is_some_and(|w| w.count == 0) {
        return Ok(Vec::new());
    }
    if let (
        Source::Table(table, _),
        Access::Made {
            ids: Ids::InIndexOrder | Ids::InReverseOrder,
            ..
        },
        Some(window),
    ) = (source, read.access, read.window)
    {
        return made_in_order(tx, (source, table), read, env, window);
    }
    if let (
        Source::Table(table, _),
        Access::Index {
            ids: Ids::InIndexOrder | Ids::InReverseOrder,
            ..
        },
        Some(window),
    ) = (source, read.access, read.window)
    {
        return index_order(tx, (source, table), read, env, window);
    }
    if read.order.is_empty() {
        let window = read.window.expect("a tail with no keys has a LIMIT");
        return first(tx, source, read, env, window);
    }
    sorted(tx, source, read, env)
}

/// The index path (`docs/sql-order-limit-plan.md`, section 9): `read`, an index's in its
/// order, of `source`, `table`, read in that order until `window` is full, or past its
/// budget its fallback, carried on where its access says. Not inlined: [`rows`] sits under a
/// subquery's run at every level, and its frame then holds none of this path's slots.
#[inline(never)]
fn index_order<C: Connector>(
    tx: &Tx<C>,
    (source, table): (&Source, &Table),
    read: &Read<'_>,
    env: &Env<'_>,
    window: Window,
) -> Result<Vec<Taken>, Error> {
    let Access::Index {
        index,
        ranges,
        then,
        carry,
        ..
    } = read.access
    else {
        unreachable!("an index's read in its order");
    };
    let rows = tx.index_len(table, index)?;
    let factor = read.factor.at(rows);
    // With a fallback, the factor of the table's length gives up after the fallback's
    // budget too (`docs/sql-heuristics-plan.md`, section 6); a factor a test gives
    // keeps its own budget alone.
    let most = match (then, read.factor) {
        (Some(then), Factor::Measured) => Some(then.budget),
        _ => None,
    };
    #[cfg(test)]
    let most = match budget::one_row() {
        true => Some(1),
        false => most,
    };
    let held = then.as_ref().map_or(read.order.len(), |t| t.held);
    let gave = match by_id(window.wanted(), rows, factor) {
        true => match in_order(tx, source, read, env, (window, held), (rows, factor, most))? {
            Ok(taken) => return Ok(taken),
            Err(gave) => Some(gave),
        },
        false => None,
    };
    // The fallback the plan gives; else the sort path of the same ranges, or of an
    // index read whole, the scan.
    let whole = super::join::is_whole(ranges);
    let (access, filter) = match then {
        // A fallback of an index read whole: the scan, as with none.
        Some(then) if super::join::is_whole(&then.ranges) => (Access::Scan, then.filter.as_ref()),
        Some(then) => {
            let ranges = then.ranges.clone();
            let access = Access::index(then.index.clone(), ranges, Ids::Sorted);
            (access, then.filter.as_ref())
        }
        None if whole => (Access::Scan, read.filter),
        None => {
            let access = Access::index(index.clone(), ranges.clone(), Ids::Sorted);
            (access, read.filter)
        }
    };
    let read = Read {
        access: &access,
        filter,
        ..*read
    };
    match gave.filter(|_| *carry) {
        Some(gave) => carried_on(tx, source, &read, env, (window, gave)),
        None => sorted(tx, source, &read, env),
    }
}

/// A made read in its index's order (`docs/sql-ordered-reads-plan.md`, section 9): its
/// ranges made once, when the read opens; none, no row; a scan (a set too large to read as
/// ranges), the sort path; else read in the index's order until the window is full, giving
/// up past the executor's budget, `n / factor` rows by id, and past the weighing's where it
/// gave one, onto the same ranges sorted. Not inlined: a frame of its own, under a
/// subquery's run at every level.
#[inline(never)]
fn made_in_order<C: Connector>(
    tx: &Tx<C>,
    (source, table): (&Source, &crate::model::tables::Table),
    read: &Read<'_>,
    env: &Env<'_>,
    window: Window,
) -> Result<Vec<Taken>, Error> {
    let Access::Made {
        index,
        values,
        ids,
        budget,
        carry,
    } = read.access
    else {
        unreachable!("a made read");
    };
    let ranges = match super::made(tx, table, index, values, &[], env)? {
        Made::Nothing => return Ok(Vec::new()),
        Made::Scan => {
            let read = Read {
                access: &Access::Scan,
                ..*read
            };
            return sorted(tx, source, &read, env);
        }
        Made::Ranges(ranges) => ranges,
    };
    let rows = tx.index_len(table, index)?;
    let factor = read.factor.at(rows);
    let most = match read.factor {
        Factor::Measured => *budget,
        Factor::Fixed(_) => None,
    };
    #[cfg(test)]
    let most = match budget::one_row() {
        true => Some(1),
        false => most,
    };
    let mut access = Access::index(index.clone(), ranges, *ids);
    let mut gave = None;
    if by_id(window.wanted(), rows, factor) {
        let ordered = Read {
            access: &access,
            ..*read
        };
        let every = (window, read.order.len());
        match in_order(tx, source, &ordered, env, every, (rows, factor, most))? {
            Ok(taken) => return Ok(taken),
            Err(given) => gave = Some(given),
        }
    }
    if let Access::Index { ids, .. } = &mut access {
        *ids = Ids::Sorted;
    }
    let read = Read {
        access: &access,
        ..*read
    };
    match gave.filter(|_| *carry) {
        Some(gave) => carried_on(tx, source, &read, env, (window, gave)),
        None => sorted(tx, source, &read, env),
    }
}

/// What a read in an index's order that gave up has (`docs/sql-ordered-reads-plan.md`,
/// section 10): the rows it took for the window, how many it kept (those before the offset
/// with them), and the ids of the rows it read whose places are final: every one it read,
/// but those of the run in hand where it holds only the first keys.
pub(super) struct GaveUp {
    taken: Vec<Taken>,
    kept: u64,
    read: Vec<u64>,
}

/// The fallback `read` of a read in an index's order that gave up, `gave` what it has,
/// carrying on (`docs/sql-ordered-reads-plan.md`, section 10): every row it had not read
/// sorts after, or ties with, every one it had, so its rows come first, and the fallback
/// reads the rest, passing over the ids it read, for what is left of `window`. Not inlined:
/// a frame of its own, under a subquery's run at every level.
#[inline(never)]
fn carried_on<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
    env: &Env<'_>,
    (window, gave): (Window, GaveUp),
) -> Result<Vec<Taken>, Error> {
    let GaveUp {
        mut taken,
        kept,
        read: ids,
    } = gave;
    let left = Window {
        offset: window.offset.saturating_sub(kept),
        count: window.count.saturating_sub(taken.len() as u64),
    };
    if left.count == 0 {
        return Ok(taken);
    }
    // The rows taken stay beside the sort's: counted again, the read that took them over.
    let mut charge = Charge::new(env);
    charge.take(|| taken.iter().map(Row::bytes).sum());
    let passed: BTreeSet<u64> = ids.into_iter().collect();
    let mut held = Held::new(read.order, env, Some(left));
    super::read_passing(
        tx,
        env,
        source,
        read.access,
        read.factor,
        &passed,
        |id, row| {
            if keeps(read.filter, &row, env)? {
                held.push(key_values(read.order, &row, env)?, (id, row));
            }
            Ok(ControlFlow::Continue(()))
        },
    )?;
    taken.extend(held.window_rows(env)?);
    Ok(taken)
}

/// The index path: the rows read in the access's order until the window is full, or what
/// it has ([`GaveUp`]) if the rows read by id reach the budget first: in a table of `rows`
/// rows, fewer than `rows / factor`, and no more than `most` where given.
fn in_order<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
    env: &Env<'_>,
    (window, held): (Window, usize),
    (rows, factor, most): (u64, u64, Option<u64>),
) -> Result<Result<Vec<Taken>, GaveUp>, Error> {
    if held < read.order.len() {
        return in_runs(tx, source, read, env, (window, held), (rows, factor, most));
    }
    let wanted = window.wanted();
    let (mut kept, mut seen) = (0u64, 0u64);
    let mut taken = Vec::new();
    let mut charge = Charge::new(env);
    let mut ids = Vec::new();
    let mut gave_up = false;
    super::read(tx, source, read.access, env, read.factor, |id, row| {
        seen += 1;
        ids.extend(id);
        if keeps(read.filter, &row, env)? {
            kept += 1;
            if kept > window.offset {
                charge.take_row(&row);
                taken.push((id, row));
            }
            if kept == wanted {
                return Ok(ControlFlow::Break(()));
            }
        }
        if !by_id(seen + 1, rows, factor) || most.is_some_and(|most| seen >= most) {
            gave_up = true;
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(match gave_up {
        false => Ok(taken),
        true => Err(GaveUp {
            taken,
            kept,
            read: ids,
        }),
    })
}

/// [`in_order`] of a read that holds only the first `held` of its keys
/// (`docs/sql-ordered-reads-plan.md`, section 8): each run of rows equal in those keys sorted
/// by every key and given to the window when the next begins, the read stopped once the
/// window is full, or what it has past the budget, the ids read before the run in hand
/// began. Not inlined: a frame of its own, under a subquery's run at every level.
#[inline(never)]
fn in_runs<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
    env: &Env<'_>,
    (window, held): (Window, usize),
    (rows, factor, most): (u64, u64, Option<u64>),
) -> Result<Result<Vec<Taken>, GaveUp>, Error> {
    let mut runs = Runs::new(read.order, env, held, window);
    let mut seen = 0u64;
    let mut ids = Vec::new();
    let mut run_began = 0;
    let mut gave_up = false;
    super::read(tx, source, read.access, env, read.factor, |id, row| {
        seen += 1;
        ids.extend(id);
        if keeps(read.filter, &row, env)? {
            let values = key_values(read.order, &row, env)?;
            if runs.begins(&values) {
                run_began = ids.len().saturating_sub(1);
            }
            if runs.push(values, (id, row)) {
                return Ok(ControlFlow::Break(()));
            }
        }
        if !by_id(seen + 1, rows, factor) || most.is_some_and(|most| seen >= most) {
            gave_up = true;
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    })?;
    if !gave_up {
        return Ok(Ok(runs.finish()));
    }
    // The run in hand is not final: its rows, and those read since it began, read again.
    let final_ids = match runs.in_hand() {
        true => run_began,
        false => ids.len(),
    };
    ids.truncate(final_ids);
    let (taken, kept) = runs.given();
    Ok(Err(GaveUp {
        taken,
        kept,
        read: ids,
    }))
}

/// The stage of a read in order that holds only the first `held` of its `keys`
/// (`docs/sql-ordered-reads-plan.md`, section 8): the rows of each run, equal in those keys,
/// held by the sort of every key, no more than the window still wants, and given to the
/// window, in that order, when the next run begins or the read ends.
struct Runs<'a, T> {
    keys: &'a [Key],
    env: Env<'a>,
    held: usize,
    window: Window,
    /// The run in hand: its values of the keys held, and its rows.
    run: Option<(Vec<Value>, Held<'a, T>)>,
    /// The rows given to the window, those before its offset with them.
    given: u64,
    taken: Vec<T>,
    charge: Charge<'a>,
}

impl<'a, T: Row> Runs<'a, T> {
    fn new(keys: &'a [Key], env: &Env<'a>, held: usize, window: Window) -> Self {
        Runs {
            keys,
            env: *env,
            held,
            window,
            run: None,
            given: 0,
            taken: Vec::new(),
            charge: Charge::new(env),
        }
    }

    /// Whether a row whose keys' values are `values` begins a run: there is none in hand, or
    /// it differs from the run in hand in the keys held.
    fn begins(&self, values: &[Value]) -> bool {
        let order = Order {
            keys: &self.keys[..self.held],
            collations: self.env.collations,
        };
        (self.run.as_ref())
            .is_none_or(|(first, _)| !order.compare(first, &values[..self.held]).is_eq())
    }

    /// Whether a run is in hand, not given to the window yet.
    fn in_hand(&self) -> bool {
        self.run.is_some()
    }

    /// The rows given to the window from the runs it has finished, and how many were given,
    /// those before the offset with them; the run in hand dropped.
    fn given(self) -> (Vec<T>, u64) {
        (self.taken, self.given)
    }

    /// Takes `row`, whose keys' values are `values`: where it begins a run, the run in hand
    /// is first given to the window. Whether the window is full, the row then not wanted.
    fn push(&mut self, values: Vec<Value>, row: T) -> bool {
        if self.begins(&values) {
            if self.flush() {
                return true;
            }
            let wanted = Window {
                offset: 0,
                count: self.window.wanted() - self.given,
            };
            let held = Held::new(self.keys, &self.env, Some(wanted));
            self.run = Some((values[..self.held].to_vec(), held));
        }
        let (_, run) = self.run.as_mut().expect("a run in hand");
        run.push(values, row);
        false
    }

    /// Gives the run in hand, sorted, to the window: whether it is then full.
    fn flush(&mut self) -> bool {
        let Some((_, run)) = self.run.take() else {
            return false;
        };
        for row in run.into_window() {
            self.given += 1;
            if self.given > self.window.offset {
                self.charge.take(|| row.bytes());
                self.taken.push(row);
            }
            if self.given == self.window.wanted() {
                return true;
            }
        }
        false
    }

    /// The window's rows, the last run given.
    fn finish(mut self) -> Vec<T> {
        self.flush();
        self.taken
    }
}

/// A `LIMIT` with no key: the rows the filter keeps in the order of the read, from the
/// offset on, the read stopped once the window is full.
fn first<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
    env: &Env<'_>,
    window: Window,
) -> Result<Vec<Taken>, Error> {
    let wanted = window.wanted();
    let mut kept = 0u64;
    let mut taken = Vec::new();
    let mut charge = Charge::new(env);
    super::read(tx, source, read.access, env, read.factor, |id, row| {
        if !keeps(read.filter, &row, env)? {
            return Ok(ControlFlow::Continue(()));
        }
        kept += 1;
        if kept > window.offset {
            charge.take_row(&row);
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
fn sorted<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
    env: &Env<'_>,
) -> Result<Vec<Taken>, Error> {
    let mut held = Held::new(read.order, env, read.window);
    super::read(tx, source, read.access, env, read.factor, |id, row| {
        if keeps(read.filter, &row, env)? {
            held.push(key_values(read.order, &row, env)?, (id, row));
        }
        Ok(ControlFlow::Continue(()))
    })?;
    held.window_rows(env)
}

/// The rows of a join with no grouping and no `DISTINCT` (`docs/sql-joins-plan.md`,
/// section 13): with no tail every joined row in the loops' order; with a `LIMIT` alone
/// the first of the loops' order, the loops stopped once the window is full; with keys
/// every row held by the sort and cut to the window; and with loops read in their keys'
/// order, `held` (`docs/sql-ordered-reads-plan.md`, section 4), their rows as they come,
/// stopped at the window's end, or past their budget the fallback read and sorted. `LIMIT
/// 0` reads nothing.
pub(super) fn joined<C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    keys: &[Key],
    window: Option<Window>,
    held: Option<&KeysHeld>,
    env: &Env<'_>,
    limits: Limits,
) -> Result<Vec<Vec<Value>>, Error> {
    if window.is_some_and(|w| w.count == 0) {
        return Ok(Vec::new());
    }
    if let (Some(held), Some(window), Input::Join { steps, fills }) = (held, window, input) {
        return loops_in_order(tx, (steps, fills), keys, window, held, env, limits);
    }
    if keys.is_empty() {
        let mut taken = Vec::new();
        let mut charge = Charge::new(env);
        let mut kept = 0u64;
        input_rows(tx, input, env, limits, |row| {
            kept += 1;
            match window {
                Some(w) => {
                    if kept > w.offset {
                        charge.take_row(&row);
                        taken.push(row);
                    }
                    Ok(if kept == w.wanted() {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                }
                None => {
                    charge.take_row(&row);
                    taken.push(row);
                    Ok(ControlFlow::Continue(()))
                }
            }
        })?;
        return Ok(taken);
    }
    let mut held = Held::new(keys, env, window);
    input_rows(tx, input, env, limits, |row| {
        held.push(key_values(keys, &row, env)?, row);
        Ok(ControlFlow::Continue(()))
    })?;
    held.window_rows(env)
}

/// The rows of a join whose loops are read in their keys' order
/// (`docs/sql-ordered-reads-plan.md`, sections 4 and 6): the joined rows as the loops give
/// them, the first `offset` dropped, the loops stopped at the window's end; or, where the
/// first step's rows read reach the budget first, what they have dropped and the fallback
/// read in their place, every row it gives held by the sort and cut to the window. Not
/// inlined: a frame of its own, under a subquery's run at every level.
#[inline(never)]
fn loops_in_order<C: Connector>(
    tx: &Tx<C>,
    (steps, fills): (&[Step], &[Fill]),
    keys: &[Key],
    window: Window,
    held: &KeysHeld,
    env: &Env<'_>,
    limits: Limits,
) -> Result<Vec<Vec<Value>>, Error> {
    let most = first_budget(tx, &steps[0], held, limits.factor)?;
    let wanted = window.wanted();
    let mut kept = 0u64;
    let mut taken = Vec::new();
    let mut charge = Charge::new(env);
    let views: Vec<View<'_>> = steps.iter().map(View::of).collect();
    let (factor, budget) = (limits.factor, limits.budget);
    // Where the loops hold only the first keys, each run sorted by the rest (section 8).
    let mut runs = (held.count < keys.len()).then(|| Runs::new(keys, env, held.count, window));
    let gave_up = join::rows_viewed(tx, views, fills, *env, factor, budget, Some(most), |row| {
        if let Some(runs) = &mut runs {
            let full = runs.push(key_values(keys, &row, env)?, row);
            return Ok(match full {
                true => ControlFlow::Break(()),
                false => ControlFlow::Continue(()),
            });
        }
        kept += 1;
        if kept > window.offset {
            charge.take_row(&row);
            taken.push(row);
        }
        Ok(match kept == wanted {
            true => ControlFlow::Break(()),
            false => ControlFlow::Continue(()),
        })
    })?;
    if !gave_up {
        return Ok(match runs {
            Some(runs) => runs.finish(),
            None => taken,
        });
    }
    drop(taken);
    drop(charge);
    drop(runs);
    let (views, fills): (Vec<View<'_>>, &[Fill]) = match &held.fallback {
        Fallback::Loops {
            steps: fell,
            fills: fell_fills,
        } => {
            let views = (fell.iter())
                .map(|f| View {
                    source: &steps[f.source].source,
                    start: steps[f.source].start,
                    read: &f.read,
                    in_order: false,
                    fetch: super::join::fetch_of(&steps[f.source].source),
                })
                .collect();
            (views, fell_fills)
        }
        // The same loops, the first step's ids sorted.
        Fallback::Same => {
            let views = (steps.iter())
                .map(|s| View {
                    in_order: false,
                    ..View::of(s)
                })
                .collect();
            (views, fills)
        }
    };
    let mut sorted = Held::new(keys, env, Some(window));
    join::rows_viewed(tx, views, fills, *env, factor, budget, None, |row| {
        sorted.push(key_values(keys, &row, env)?, row);
        Ok(ControlFlow::Continue(()))
    })?;
    sorted.window_rows(env)
}

/// How many rows the first step of loops read in their keys' order, `first`, may read
/// before they give up (`docs/sql-ordered-reads-plan.md`, section 6): the plan's budget
/// under the factor of a run; under a factor a test gives, the ordering table's length over
/// it, so that 0 never gives up and `u64::MAX` gives up before the first row; one row under
/// `budget::one_row()`.
fn first_budget<C: Connector>(
    tx: &Tx<C>,
    first: &Step,
    held: &KeysHeld,
    factor: Factor,
) -> Result<u64, Error> {
    #[cfg(test)]
    if budget::one_row() {
        return Ok(1);
    }
    match factor {
        Factor::Measured => Ok(held.budget),
        Factor::Fixed(0) => Ok(u64::MAX),
        Factor::Fixed(factor) => {
            let length = match (&first.source, &first.read) {
                (
                    Source::Table(table, _),
                    crate::sql::plan::Reading::Held {
                        access: Access::Index { index, .. } | Access::Made { index, .. },
                        ..
                    },
                ) => tx.index_len(table, index)?,
                _ => 0,
            };
            Ok(length / factor)
        }
    }
}

/// The values of `keys` for `row`, from left to right.
pub(super) fn key_values(keys: &[Key], row: &[Value], env: &Env<'_>) -> Result<Vec<Value>, Error> {
    keys.iter()
        .map(|key| match eval(&key.value, row, env) {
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

impl<T: Row> Entry<'_, T> {
    fn bytes(&self) -> u64 {
        held_bytes(&self.keys) + self.row.bytes()
    }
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

/// How many rows the end of a sort gives between two looks at the statement's flag
/// (`docs/sql-stop-plan.md`, section 4).
const SORT_ROWS: usize = 1_024;

/// The rows held for a sort by `keys`, each with its keys' values: every row with no
/// `LIMIT`; with one, at most the rows wanted, the last in the order dropped as each
/// row past them comes. What it gives is what a stable sort of every row, cut to the
/// window, gives.
pub(super) struct Held<'a, T> {
    order: Order<'a>,
    window: Option<Window>,
    heap: BinaryHeap<Entry<'a, T>>,
    arrived: u64,
    /// The bytes of its rows and their keys, given back once the rows are handed on.
    charge: Charge<'a>,
}

impl<'a, T: Row> Held<'a, T> {
    /// No row held yet, for a sort by `keys` of rows read in `env`.
    pub(super) fn new(keys: &'a [Key], env: &Env<'a>, window: Option<Window>) -> Self {
        Self {
            order: Order {
                keys,
                collations: env.collations,
            },
            window,
            heap: BinaryHeap::new(),
            arrived: 0,
            charge: Charge::new(env),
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
        self.charge.take(|| entry.bytes());
        self.heap.push(entry);
        let most = self.window.map(Window::wanted);
        if most.is_some_and(|most| self.heap.len() as u64 > most) {
            // The greatest is last in the order: no row after it can be in the window.
            let dropped = self.heap.pop();
            self.charge
                .give(|| dropped.map_or(0, |entry| entry.bytes()));
        }
    }

    /// How many of the rows held are before the window.
    fn before(&self) -> usize {
        let offset = self.window.map_or(0, |w| w.offset);
        usize::try_from(offset).unwrap_or(usize::MAX)
    }

    /// The rows of the window, in the order of the keys, ties in the order they arrived.
    /// Sorting many rows takes long and reads none, so it looks at the statement's flag
    /// every [`SORT_ROWS`] of them.
    pub(super) fn window_rows(mut self, env: &Env<'_>) -> Result<Vec<T>, Error> {
        let before = self.before();
        let mut rows = Vec::with_capacity(self.heap.len().saturating_sub(before));
        // The greatest comes first.
        while self.heap.len() > before {
            if rows.len().is_multiple_of(SORT_ROWS) && env.subqueries.stopped() {
                return super::stopped();
            }
            rows.extend(self.heap.pop().map(|entry| entry.row));
        }
        rows.reverse();
        Ok(rows)
    }

    /// [`window_rows`](Self::window_rows) of a run sorted inside a read in an index's order,
    /// which is no longer than the `LIMIT`.
    fn into_window(self) -> Vec<T> {
        let before = self.before();
        self.heap
            .into_sorted_vec()
            .into_iter()
            .skip(before)
            .map(|entry| entry.row)
            .collect()
    }
}

/// A thread's switch for the tests (`docs/sql-heuristics-plan.md`, section 13): while set,
/// every read in an index's order gives up after one row read by id, whatever the factor,
/// so that every fallback a statement meets is read.
#[cfg(test)]
pub(in crate::sql) mod budget {
    use std::cell::Cell;

    thread_local! {
        static ONE_ROW: Cell<bool> = const { Cell::new(false) };
    }

    /// Whether the switch is set on this thread.
    pub(in crate::sql) fn one_row() -> bool {
        ONE_ROW.with(Cell::get)
    }

    /// Sets the switch on this thread to `on`, giving what it was.
    pub(in crate::sql) fn set(on: bool) -> bool {
        ONE_ROW.with(|c| c.replace(on))
    }
}
