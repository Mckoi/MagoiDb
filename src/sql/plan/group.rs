//! Binding an aggregate query and a `SELECT DISTINCT` (`docs/sql-aggregates-plan.md`,
//! sections 6 to 13), once [`query`](super::query) has bound their select items and
//! their `WHERE`: the keys of the `GROUP BY`, the `HAVING`, the sort keys and the
//! window. Their read is the read half's (`block.rs`).
//!
//! - **A key** is bound against the source's columns, a bare name that is no column
//!   finding a select item's alias (of an item with no aggregate), and its TEXT values
//!   compared by a sort key's collation rule. A key that is a constant is kept: it
//!   divides nothing, and the query still has a `GROUP BY`.
//! - **The `HAVING` and the sort keys** are bound against the group row of an
//!   aggregate query, an aggregate in them joining it; for a plain `SELECT DISTINCT`
//!   the sort keys are bound against the source row, as a plain query's.
//! - **The read**: the `WHERE` picks an index as any `WHERE` does, and its ids are
//!   read in row id order, [`Ids::Sorted`], so that what depends on the order rows
//!   arrive in (a group's first row, a REAL `sum`, the row a `DISTINCT` keeps) is the
//!   same by any access. Nothing of the tail reaches that read. An aggregate query
//!   of one table may be read otherwise, to the same rows: with a `GROUP BY`, in its keys'
//!   order, stopping at the window's end (`conditions::groups_read`), or by hops along an
//!   index ([`hops`]); with none, answered from an index ([`answered`]).

use super::query::Tree;
use super::{
    Access, Analysed, Answered, Choices, Counts, EdgesRead, FromIndex, Group, Hopped, Hops, Ids,
    Key, NewReads, Node, Output, Range, Source, Window, choose, index, order,
};
use crate::model::tables::{Collations, DEFAULT_COLLATION, Index, Table, Type, Value};
use crate::sql::Error;
use crate::sql::expr::aggregate::Aggregate;
use crate::sql::expr::bind::{Binder, Part};
use crate::sql::expr::func::AggregateFn;
use crate::sql::expr::{Bound, By};

/// What an aggregate query or a `SELECT DISTINCT` has after its `WHERE`: the grouping
/// of an aggregate query, the sort keys and the window.
pub(super) struct Tail {
    pub(super) group: Option<Group>,
    pub(super) order: Vec<Key>,
    pub(super) window: Option<Window>,
}

/// What a block has after its `WHERE`, bound by `binder` after the select items, each
/// `ON` and the `WHERE` of `tree`, over one source's row or a join's: for an aggregate
/// query, `grouped`, or a `SELECT DISTINCT`, `distinct`, by [`tail`]; for any other, the
/// sort keys, against the row, and the window.
pub(super) fn rest(
    mut binder: Binder<'_>,
    collations: &Collations,
    tree: Tree<'_>,
    grouped: bool,
    distinct: bool,
) -> Result<Tail, Error> {
    if grouped || distinct {
        return tail(binder, collations, tree, grouped);
    }
    binder.part(Part::Having);
    let order = order::keys(&mut binder, collations, tree.order_by)?;
    let mut binder = binder.without_columns();
    let window = order::window(&mut binder, collations, tree.limit)?;
    Ok(Tail {
        group: None,
        order,
        window,
    })
}

/// The keys of the `GROUP BY`, the `HAVING`, the sort keys and the window of `tree`,
/// bound by `binder` after the select items and the `WHERE`, over one source's row or a
/// join's (`docs/sql-joins-plan.md`, section 13).
pub(super) fn tail(
    mut binder: Binder<'_>,
    collations: &Collations,
    tree: Tree<'_>,
    grouped: bool,
) -> Result<Tail, Error> {
    let select = tree.select;
    binder.part(Part::Key);
    let mut keys = Vec::with_capacity(select.group_by.len());
    for expr in &select.group_by {
        let typed = binder.bind(expr).map_err(|e| *e)?;
        let collation = typed.key_collation(collations, expr.span)?;
        keys.push(Key {
            value: *typed.bound,
            collation,
            descending: false,
        });
    }
    binder.part(Part::Having);
    let having = match &select.having {
        Some(having) => {
            let typed = binder.bind(having).map_err(|e| *e)?;
            if !matches!(typed.ty, None | Some(Type::Boolean)) {
                return Err(Error::Type {
                    what: "`HAVING` takes a BOOLEAN",
                    found: vec![typed.ty],
                    span: having.span,
                });
            }
            Some(*typed.bound)
        }
        None => None,
    };
    let order = order::keys(&mut binder, collations, tree.order_by)?;
    let aggregates = binder.take_aggregates();
    let mut binder = binder.without_columns();
    let window = order::window(&mut binder, collations, tree.limit)?;
    let group = grouped.then(|| Group {
        keys,
        shown: shown(&aggregates),
        aggregates,
        having,
        backward: false,
        from_index: None,
        hops: None,
    });
    Ok(Tail {
        group,
        order,
        window,
    })
}

/// The one `min` or `max` among `aggregates` whose row a group shows, if there is
/// exactly one: each written counts, the same one written twice included.
fn shown(aggregates: &[Aggregate]) -> Option<usize> {
    let mut extremes = aggregates
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.function, AggregateFn::Min | AggregateFn::Max));
    match (extremes.next(), extremes.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
}

/// The answer from indexes of `group`, the grouping of a block of one `table` whose rows
/// `access` reads and `filter` keeps (`docs/sql-new-reads-plan.md`, section 9), where it has
/// one: no `GROUP BY`, a `HAVING` that reads only the aggregates, and every aggregate one of a
/// count (of every row, or of a column's values, `counted`) and the `min` or `max` of a bare
/// column in its own collation (`ends`), none `DISTINCT` inside; where `named`, the
/// expressions over the group row its outputs and sort keys hold (`width` columns of the
/// source before the aggregates), name a column of the source, a group that shows the row of
/// its one `min` or `max` (`Group::shown`), which an index with no column after the
/// aggregate's answers, as it answers an end whose value is not exact (TEXT in a collation
/// other than `binary`). A count takes no filter left (the `WHERE` answered whole by `access`'s
/// ranges, or none); an end does where the block is not `ordered`: its range read in its order
/// until the filter keeps a row, within a budget of `EXPECTED_TIMES` times the rows it is
/// expected to read, and, where it is `weighed` (the block's guess and the cost of its read as
/// it is) and the margin is on, only where that many rows cost no more than the read as it is.
#[allow(clippy::too_many_arguments)]
pub(super) fn answered(
    table: &Table,
    collations: &Collations,
    group: &Group,
    access: &Access,
    filter: Option<&Bound>,
    named: &[&Bound],
    width: usize,
    new_reads: NewReads,
    ordered: bool,
    weighed: Option<(&choose::Guess<'_>, f64)>,
) -> Option<Box<Answered>> {
    if !group.keys.is_empty() || !(new_reads.counted || new_reads.ends) {
        return None;
    }
    if filter.is_some() && (ordered || !new_reads.ends) {
        return None;
    }
    // A filter left: the rows an end expects to read before one is kept, and the budget.
    let budget = filter.map(|filter| {
        let conjuncts: &[Bound] = match filter {
            Bound::Logical {
                op: sqlparse::ast::LogicalOp::And,
                operands,
            } => operands,
            other => std::slice::from_ref(other),
        };
        let share: f64 = match weighed {
            Some((guess, _)) => conjuncts.iter().map(|c| guess.share(c)).product(),
            None => 0.5f64.powi(conjuncts.len() as i32),
        };
        let expected = (1.0 / share.max(f64::MIN_POSITIVE)).max(1.0);
        (
            expected,
            (order::expected_times() * expected)
                .ceil()
                .min(u64::MAX as f64) as u64,
        )
    });
    // The `WHERE`'s index and ranges, or none.
    let read = match access {
        Access::Scan => None,
        Access::Index {
            index,
            ranges,
            then: None,
            ..
        } => Some((index.as_str(), &ranges[..])),
        _ => return None,
    };
    let reads_row = |b: &Bound| b.columns().iter().any(|&p| p < width);
    if group.having.as_ref().is_some_and(reads_row) {
        return None;
    }
    let names = named.iter().any(|b| reads_row(b));
    if names && group.shown.is_none() {
        return None;
    }
    let columns = table.columns();
    let open = |ix: &&Index| index::can_open(ix, columns, collations);
    let first_on = |c: usize| {
        (table.indexes())
            .filter(open)
            .find(|ix| ix.columns()[0] == columns[c].name())
    };
    let mut aggregates = Vec::with_capacity(group.aggregates.len());
    for (i, aggregate) in group.aggregates.iter().enumerate() {
        if aggregate.distinct || (budget.is_some() && aggregate.function == AggregateFn::Count) {
            return None;
        }
        let column = match &aggregate.arg {
            None => None,
            Some(Bound::Column(p)) if *p < width => Some(*p),
            Some(_) => return None,
        };
        let part = match (aggregate.function, column) {
            // Every row, or a column with no NULL: the entries of the ranges.
            (AggregateFn::Count, None) => counted(table, collations, read, new_reads)?,
            (AggregateFn::Count, Some(c)) if !columns[c].is_nullable() => {
                counted(table, collations, read, new_reads)?
            }
            // A column's values: the entries past its NULLs, the column the index's next
            // after the points.
            (AggregateFn::Count, Some(c)) => {
                if !new_reads.counted {
                    return None;
                }
                let (index, ranges) = match read {
                    None => (first_on(c)?.name(), vec![whole()]),
                    Some((index, ranges)) => (index, ranges.to_vec()),
                };
                let k = next_column(table, index, c)?;
                let ranges = (ranges.iter())
                    .map(|r| past_nulls(r, k).map(|(_, r)| r))
                    .collect::<Option<Vec<Range>>>()?;
                FromIndex::Count {
                    index: index.to_string(),
                    ranges,
                }
            }
            (AggregateFn::Min | AggregateFn::Max, Some(c)) => {
                if !new_reads.ends
                    || aggregate.collation.as_deref() != index::own_collation(&columns[c])
                {
                    return None;
                }
                let shows = names && group.shown == Some(i);
                let (index, range) = match read {
                    None => (first_on(c)?.name(), whole()),
                    Some((index, [range])) => (index, range.clone()),
                    Some(_) => return None,
                };
                let k = next_column(table, index, c)?;
                let ix = table.indexes().find(|ix| ix.name() == index)?;
                let exact = match &columns[c].ty() {
                    Type::Text => index::own_collation(&columns[c]) == Some(DEFAULT_COLLATION),
                    _ => true,
                };
                // A column after the aggregate's orders its ties by it, not by row id: the row
                // shown, and a value not exact (the spelling of the tie of the lowest id), are
                // then not the first entry's of their run.
                if (shows || !exact) && ix.columns().len() > k + 1 {
                    return None;
                }
                // Whether the `WHERE`'s range admits the column's NULLs: where it does not, an
                // end with no value shows no row.
                let (prefix, past) = past_nulls(&range, k)?;
                FromIndex::End {
                    index: index.to_string(),
                    prefix,
                    nulls: past.from != range.from,
                    range: past,
                    column: c,
                    max: aggregate.function == AggregateFn::Max,
                    shows,
                    exact,
                    budget: budget.map(|(_, budget)| budget),
                }
            }
            _ => return None,
        };
        aggregates.push(part);
    }
    // With a filter left, by the margin: each end's rows by id within its budget no dearer
    // than the read as it is.
    if let (Some((expected, _)), Some((guess, bar)), true) = (budget, weighed, new_reads.margin) {
        let length = guess.length(0);
        let by_id = choose::by_id(guess.tuning(), length);
        let cost: f64 = (aggregates.iter())
            .map(|part| match part {
                FromIndex::End { index, prefix, .. } => {
                    guess.search(0, index, prefix.len() + 1)
                        + order::expected_times() * expected * by_id
                }
                FromIndex::Count { .. } => 0.0,
            })
            .sum();
        if cost > bar {
            return None;
        }
    }
    Some(Box::new(Answered { aggregates }))
}

/// What `answered` costs, in rows walked, by `guess`, its block's one source's
/// (`docs/sql-new-reads-plan.md`, section 9): a count of an index read whole its length, of
/// ranges `choose::count`'s price; an end a search and its row by id, a `max` that shows its
/// row or has no exact value a second of each.
pub(super) fn answered_cost(answered: &Answered, guess: &choose::Guess<'_>) -> f64 {
    let length = guess.length(0);
    let by_id = choose::by_id(guess.tuning(), length);
    (answered.aggregates.iter())
        .map(|part| match part {
            FromIndex::Count { ranges, .. } if *ranges == [whole()] => 1.0,
            FromIndex::Count { index, ranges } => {
                let searched = guess.searched(0, index, index::key_columns(ranges));
                let n = ranges.len() as f64;
                choose::count(searched, length, n, n)
            }
            FromIndex::End {
                index,
                prefix,
                max,
                shows,
                exact,
                ..
            } => {
                let one = guess.search(0, index, prefix.len() + 1) + by_id;
                match *max && (*shows || !*exact) {
                    true => 2.0 * one,
                    false => one,
                }
            }
        })
        .sum()
}

/// A grouping read by hops (`docs/sql-new-reads-plan.md`, section 10), where `group`, of a
/// block of one `table` whose rows `access` reads and `filter` keeps, has one: keys that are
/// bare columns in their own collations, the index's columns after the `WHERE`'s single points
/// (`access`'s one range, on its index or the first other of the same first columns that gives
/// the read, or with no range the first index the keys begin that does), in its order; no
/// filter left;
/// every aggregate `count(*)`, a `count` of a column with no NULL, or the `min` or `max` of the
/// index's next column in its own collation (one whose value is not exact, an index with no
/// column after it), none `DISTINCT`; and the row a group shows the one
/// its one extreme's read gives (where `named`, the expressions over the group row its outputs,
/// sort keys and `HAVING` hold, name a column other than an exact key, an index with no column
/// after the extreme's), or, with none, its first by id (an index of the points and the keys
/// alone, or `named` naming no column but exact keys). `stop`, the groups a `LIMIT` with no sort
/// key wants, dropped where the groups are read backwards and the `HAVING` can fail. With the
/// margin, `weighed` (the block's guess and its read as it is), a group priced a hop's search in
/// the keys' order (`choose::HOP_SEARCH` and its probes; a `count` `COUNT_SHARE` of it), its row
/// by id only where the hop reads one (gate 2), and its ends: analysed,
/// where `EXPECTED_TIMES` times the groups the statistics give cost no more than the read, its
/// budget that many hops, and the cost of those groups given beside it, the block's; not
/// analysed, on trial, its budget the hops `TRIAL_SHARE` of the read pays for.
#[allow(clippy::too_many_arguments)]
pub(super) fn hops(
    table: &Table,
    collations: &Collations,
    group: &Group,
    access: &Access,
    filter: Option<&Bound>,
    named: &[&Bound],
    width: usize,
    new_reads: NewReads,
    stop: Option<u64>,
    weighed: Option<(&choose::Guess<'_>, super::estimate::Read)>,
) -> Option<(Box<Hops>, Option<f64>)> {
    if !new_reads.hops || group.keys.is_empty() || filter.is_some() {
        return None;
    }
    // Read backwards, a `HAVING` that can fail is evaluated in the map's order, every group read
    // first: no stop (`docs/sql-ordered-reads-plan.md`, section 15).
    let stop =
        stop.filter(|_| !(group.backward && group.having.as_ref().is_some_and(Bound::fails)));
    let columns = table.columns();
    let keys: Vec<usize> = (group.keys.iter())
        .map(|key| match key.value {
            Bound::Column(p)
                if p < width && key.collation.as_deref() == index::own_collation(&columns[p]) =>
            {
                Some(p)
            }
            _ => None,
        })
        .collect::<Option<Vec<usize>>>()?;
    let m = keys.len();
    let begins = |ix: &Index, k: usize| {
        ix.columns().len() >= k + m
            && (keys.iter().enumerate()).all(|(j, &p)| ix.columns()[k + j] == columns[p].name())
    };
    let on = |ix: &Index, range: Range, prefix: Vec<Value>| -> Option<(Box<Hops>, Option<f64>)> {
        let k = prefix.len();
        let next = ix.columns().get(k + m).map(String::as_str);
        let exact = |p: usize| match columns[p].ty() {
            Type::Text => index::own_collation(&columns[p]) == Some(DEFAULT_COLLATION),
            _ => true,
        };
        let mut aggregates = Vec::with_capacity(group.aggregates.len());
        for aggregate in &group.aggregates {
            if aggregate.distinct {
                return None;
            }
            aggregates.push(match (aggregate.function, &aggregate.arg) {
                (AggregateFn::Count, None) => Hopped::Count,
                (AggregateFn::Count, Some(Bound::Column(p))) if !columns[*p].is_nullable() => {
                    Hopped::Count
                }
                (AggregateFn::Min | AggregateFn::Max, Some(Bound::Column(p)))
                    if Some(columns[*p].name()) == next
                        && aggregate.collation.as_deref() == index::own_collation(&columns[*p]) =>
                {
                    Hopped::End {
                        column: *p,
                        max: aggregate.function == AggregateFn::Max,
                        exact: exact(*p),
                    }
                }
                _ => return None,
            });
        }
        // A column after an end's orders its ties by it, not by row id: an end whose value is
        // not exact (the spelling of the tie of the lowest id, the map's) takes no such index.
        let inexact_end =
            (aggregates.iter()).any(|a| matches!(a, Hopped::End { exact: false, .. }));
        if inexact_end && ix.columns().len() > k + m + 1 {
            return None;
        }
        // The row a group shows.
        let mut names: Vec<usize> = named.iter().flat_map(|b| b.columns()).collect();
        names.retain(|&p| p < width);
        let others = names.iter().any(|p| !keys.contains(p));
        let inexact = keys.iter().any(|&p| names.contains(&p) && !exact(p));
        match group.shown {
            Some(_) if (others || inexact) && ix.columns().len() > k + m + 1 => return None,
            None if (others || inexact) && ix.columns().len() != k + m => return None,
            _ => {}
        }
        // Read backwards, a hop's entry is its point's last: where a row of the group shows more
        // than its exact keys, the point's first is read again.
        let first = group.backward && group.shown.is_none() && (others || inexact);
        // A hop that reads no row (section 14, `NewReads::alone`): one key, the index's first
        // column, whose entries give its value, no row shown, and `named` naming no column but
        // the key, so that the group row needs nothing else of the hop's row (an end's column,
        // or a `count`'s, is read apart; an end's named would be `others`, refused above, since
        // the index has a column after the key). Decided here alone, on `Hops`, so that the
        // executor reads as it is priced (the review of 2 December 2026: it was decided again
        // from the columns named, which a `count` of a column holds and a block naming every
        // column leaves unset).
        let keyed_alone = match keys[..] {
            [p] => {
                new_reads.alone
                    && k == 0
                    && !first
                    && group.shown.is_none()
                    && ix.columns().first().map(String::as_str) == Some(columns[p].name())
                    && table.entry_value(ix.name())
                    && names.iter().all(|&c| c == p)
            }
            _ => false,
        };
        // The heuristic: a group a hop, its row by id where it reads one, and its aggregates.
        // Analysed, the cost of the groups the statistics give, the block's.
        let (budget, cost) = match (new_reads.margin, weighed) {
            (false, _) => (None, None),
            (true, None) => return None,
            (true, Some((guess, read))) => {
                let length = guess.length(0);
                let by_id = choose::by_id(guess.tuning(), length);
                let search = guess.search(0, ix.name(), k + m);
                let searched = guess.searched(0, ix.name(), k + m);
                // A hop's search, in its keys' order (gate 2): `HOP_SEARCH` and its probes.
                let probes =
                    searched.map_or(0.0, |s| choose::probes(s, length)) * choose::PROBE.at(length);
                let hop_search = choose::HOP_SEARCH + probes;
                // A hop, its row where it reads one, and backwards where `first` its point's
                // first too.
                let hop = match (first, keyed_alone) {
                    (true, _) => 2.0 * (hop_search + by_id),
                    (false, true) => hop_search,
                    (false, false) => hop_search + by_id,
                };
                let per: f64 = hop
                    + (aggregates.iter().enumerate())
                        .map(|(i, a)| match a {
                            Hopped::Count => choose::COUNT_SHARE * choose::HOP_SEARCH + probes,
                            Hopped::End { max, exact, .. } => {
                                match *max && (group.shown == Some(i) || !exact) {
                                    true => 2.0 * (search + by_id),
                                    false => search + by_id,
                                }
                            }
                        })
                        .sum::<f64>();
                let times = order::expected_times();
                match guess.rows_a_value(0, ix.name(), k + m) {
                    Some(per_value) => {
                        let groups = (read.gathered.rows / per_value.max(1.0)).max(1.0);
                        if times * groups * per > read.cost {
                            return None;
                        }
                        (Some((times * groups).ceil() as u64), Some(groups * per))
                    }
                    None if new_reads.on_trial => {
                        let hops = (choose::TRIAL_SHARE * read.cost / per).floor();
                        if hops < 1.0 {
                            return None;
                        }
                        (Some(hops as u64), None)
                    }
                    None => return None,
                }
            }
        };
        let hops = Hops {
            index: ix.name().to_string(),
            prefix,
            range,
            keys: keys.clone(),
            aggregates,
            shows: group.shown,
            first,
            budget,
            stop,
            keyed_alone,
        };
        Some((Box::new(hops), cost))
    };
    // On a scan, the first index of those the keys begin that gives the read.
    match access {
        Access::Scan => (table.indexes())
            .filter(|ix| index::can_open(ix, columns, collations) && begins(ix, 0))
            .find_map(|ix| on(ix, whole(), Vec::new())),
        Access::Index {
            index,
            ranges,
            then: None,
            ..
        } => {
            let [range] = &ranges[..] else {
                return None;
            };
            let ix = table.indexes().find(|ix| ix.name() == index)?;
            let prefix = match (&range.from, &range.to) {
                (std::ops::Bound::Included(a), std::ops::Bound::Included(b)) if a == b => a.clone(),
                (std::ops::Bound::Unbounded, std::ops::Bound::Unbounded) => Vec::new(),
                _ => return None,
            };
            // The read's index first, then any other of the same first columns: the same points
            // on them are the same rows.
            let k = prefix.len();
            let same = |other: &Index| {
                other.columns().len() >= k && other.columns()[..k] == ix.columns()[..k]
            };
            std::iter::once(ix)
                .chain((table.indexes()).filter(|other| {
                    other.name() != ix.name()
                        && same(other)
                        && index::can_open(other, columns, collations)
                }))
                .filter(|ix| begins(ix, k))
                .find_map(|ix| on(ix, range.clone(), prefix.clone()))
        }
        _ => None,
    }
}

/// Whether `group`, over a source of `width` columns, could be read by hops along an index of
/// `table` and weighed (`docs/sql-new-reads-plan.md`, section 10), so that a block not estimated
/// gathers its numbers to weigh them, as a grouping read in its keys' order does
/// (`conditions::by_groups`): the read and the margin on, numbers to read, and the keys bare
/// columns some index holds side by side.
pub(super) fn hops_weighed(choices: &Choices, table: &Table, group: &Group, width: usize) -> bool {
    let new_reads = choices.new_reads();
    if !new_reads.hops || !new_reads.margin || group.keys.is_empty() {
        return false;
    }
    if choices.counted() == Counts::Never && choices.analysed() == Analysed::Ignored {
        return false;
    }
    let columns = table.columns();
    let Some(names) = (group.keys.iter())
        .map(|key| match key.value {
            Bound::Column(p) if p < width => Some(columns[p].name()),
            _ => None,
        })
        .collect::<Option<Vec<&str>>>()
    else {
        return false;
    };
    table.indexes().any(|ix| {
        (ix.columns().windows(names.len())).any(|run| run.iter().zip(&names).all(|(c, n)| c == n))
    })
}

/// The edges of an uncorrelated quantified comparison compared by `by`, read from an index
/// of `node`, its subquery's plan (`docs/sql-new-reads-plan.md`, section 9), where they can
/// be: a block of one table, no grouping, `DISTINCT` or window, its one item a bare column
/// compared in its own collation or as numbers, its `WHERE` answered whole by one range of
/// single points on an index's first columns, the column the next (or with none, by an index
/// the column begins).
pub(in crate::sql) fn edges_read(
    node: &Node,
    by: &By,
    collations: &Collations,
) -> Option<Box<EdgesRead>> {
    let Node::Query {
        source: Source::Table(table, _),
        access,
        filter: None,
        output,
        window: None,
        group: None,
        distinct: None,
        ..
    } = node
    else {
        return None;
    };
    let [
        Output {
            value: Bound::Column(c),
            ..
        },
    ] = &output[..]
    else {
        return None;
    };
    let column = &table.columns()[*c];
    match by {
        By::Index(collation) if collation.as_deref() == index::own_collation(column) => {}
        By::Numbers => {}
        By::Index(_) => return None,
    }
    let (index, range) = match access {
        Access::Scan => {
            let ix = (table.indexes())
                .filter(|ix| index::can_open(ix, table.columns(), collations))
                .find(|ix| ix.columns()[0] == column.name())?;
            (ix.name().to_string(), whole())
        }
        Access::Index {
            index,
            ranges,
            then: None,
            ..
        } if ranges.len() == 1 => (index.clone(), ranges[0].clone()),
        _ => return None,
    };
    let k = next_column(table, &index, *c)?;
    let (prefix, values) = past_nulls(&range, k)?;
    Some(Box::new(EdgesRead {
        index,
        prefix,
        nulls: values.from != range.from,
        all: range,
        values,
        column: *c,
    }))
}

/// A count of every row of `table` whose `WHERE`'s ranges `read` gives, as section 9 has
/// it: those ranges' entries, or with none, the length of the first index the handle opens.
fn counted(
    table: &Table,
    collations: &Collations,
    read: Option<(&str, &[Range])>,
    new_reads: NewReads,
) -> Option<FromIndex> {
    if !new_reads.counted {
        return None;
    }
    let (index, ranges) = match read {
        Some((index, ranges)) => (index.to_string(), ranges.to_vec()),
        None => {
            let ix =
                (table.indexes()).find(|ix| index::can_open(ix, table.columns(), collations))?;
            (ix.name().to_string(), vec![whole()])
        }
    };
    Some(FromIndex::Count { index, ranges })
}

/// The position among `index`'s columns of `table`'s column at `c`, where it is one.
fn next_column(table: &Table, index: &str, c: usize) -> Option<usize> {
    let ix = table.indexes().find(|ix| ix.name() == index)?;
    let name = table.columns()[c].name();
    ix.columns().iter().position(|n| n == name)
}

/// One range of an index, unbounded at both ends.
fn whole() -> Range {
    Range {
        from: std::ops::Bound::Unbounded,
        to: std::ops::Bound::Unbounded,
    }
}

/// `range` of an index whose entries hold points on its first `k` columns, past the NULLs of
/// its column at `k` (`docs/sql-new-reads-plan.md`, section 9): its points, and the range
/// from after `(points..., NULL)` where its lower end is the points or a NULL of that column,
/// else as it is (a bound on the column, which no NULL meets). `None` where its two ends do
/// not hold the same points, or bound a column past `k`.
fn past_nulls(range: &Range, k: usize) -> Option<(Vec<Value>, Range)> {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let key = |end: &std::ops::Bound<Vec<Value>>| match end {
        Included(key) | Excluded(key) => Some(key.clone()),
        Unbounded => None,
    };
    let (from, to) = (key(&range.from), key(&range.to));
    let points: Vec<Value> = match (&from, &to) {
        _ if k == 0 => Vec::new(),
        (Some(a), Some(b)) if a.len() >= k && b.len() >= k && a[..k] == b[..k] => a[..k].to_vec(),
        _ => return None,
    };
    if from.as_ref().is_some_and(|a| a.len() > k + 1)
        || to.as_ref().is_some_and(|b| b.len() > k + 1)
    {
        return None;
    }
    let nulls = || {
        let mut key = points.clone();
        key.push(Value::Null);
        Excluded(key)
    };
    let from = match &range.from {
        Unbounded => nulls(),
        Included(key) | Excluded(key) if key.len() == k => nulls(),
        Included(key) if key[k].is_null() => nulls(),
        other => other.clone(),
    };
    // Points with an exclusive end hold none of the column's.
    if matches!(&range.from, Excluded(key) if key.len() == k) {
        return None;
    }
    Some((
        points,
        Range {
            from,
            to: range.to.clone(),
        },
    ))
}

/// `access` with its ids read in row id order.
pub(super) fn in_row_id_order(access: Access) -> Access {
    match access {
        Access::Index { index, ranges, .. } => Access::index(index, ranges, Ids::Sorted),
        Access::Made { index, values, .. } => Access::Made {
            index,
            values,
            ids: Ids::Sorted,
            budget: None,
            carry: false,
        },
        Access::Scan => Access::Scan,
        other @ (Access::Merged(_) | Access::Skipped(_)) => other,
    }
}
