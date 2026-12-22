//! A block's conditions rewritten before its reads are chosen
//! (`docs/sql-conditions-plan.md`): the list of conjuncts a read is chosen over, a
//! `WHERE`'s, an `ON`'s and a `HAVING`'s that moves, changed by the rules of its section
//! 3, in order, in one pass. Nothing else of the plan changes here.
//!
//! **What the list keeps**, which the code after it rests on: a conjunct's place in the
//! list is its name, the conjuncts written (as rewritten) first and the inferred ones after
//! them, so that one number, how many were written, says which are which. A conjunct is an
//! operand of its filter's top `AND`, and can be an `AND` itself (an alias of `a AND b`
//! named in an `AND`, or such a one taken out of an `OR` as a factor): it is taken whole,
//! so that no rule, read or estimate sees what is inside it and a join places it where all
//! its tables are read, which costs reads and changes no rows. The executor takes its
//! operands in turn, as the filter's own (`exec::keeps`), but a conjunct after it on one of
//! its tables is evaluated before it, where SQLite places each operand at its own tables
//! (`docs/remaining_work.md`, section 4).
//!
//! **The order evaluated** (`docs/sql-filter-order-plan.md`): the written conjuncts are put
//! in the order a filter evaluates them, those that cannot fail first, by
//! [`evaluation_order`], once, before anything takes their places, so that each list a read,
//! a step or a fill evaluates is made of them in that order, and the estimate prices that
//! order; a `HAVING`'s own by [`having_ordered`].
//!
//! Every rule is a loop over lists of its own, and calls nothing that recurses over an
//! expression (section 13).

use sqlparse::ast::LogicalOp;

use super::choose::{self, Guess};
use super::estimate::{self, Gathered, Read, Word};
use super::index::{self, Picked, Reach};
use super::join::{Conjunct, Layout, Segment, and};
use super::{
    Access, Analysed, Counts, Cx, FilterOrder, Group, Ids, Key, Pick, Range, Source, Window,
    numbers, order,
};
use crate::engine::Connector;
use crate::model::tables::Table;
use crate::sql::Error;
use crate::sql::exec::note::{self, Rule};
use crate::sql::expr::list::List;
use crate::sql::expr::{Bound, By, CompareOp};

/// How the rows of one source, `source`, are read in `cx`, its `WHERE`'s conjuncts (and a
/// `HAVING`'s that moved) rewritten where the choices say (section 3): through an index of
/// `table`, a table of the partition, or by a scan where it is `None` (a system table, a
/// subquery in `FROM`, or the reference), the inferred conditions then dropped. The index
/// is the read by cost where the table is counted (`docs/sql-counts-plan.md`, section 6),
/// else the rule's; and for a plain query's `tail`, its sort keys and its window, the
/// cheaper of that read sorted and a read in an index's order that stops when the window is
/// full (section 7), the keys read through `facts`, the block's scope's
/// (`docs/sql-ordered-reads-plan.md`, section 3). Not inlined, so that the frames of the
/// planners that call it, which sit under every level of subqueries, do not hold the list.
///
/// Where its block is estimated, `numbers` are the source's guess and length, and the
/// pick's `read` is the read as the estimate has it (`docs/sql-estimate-plan.md`, sections
/// 4 and 5): the rows its ranges gather (their count where they were counted, the length
/// for a scan, the rows an ordered read is expected to read), those its filter keeps, by
/// the shares of the conjuncts the read answers and of those it leaves, a condition and
/// its copies counted once, and its cost: the read's, and for each conjunct of the filter
/// that holds a correlated subquery a run of it for each row that reaches it (section 7).
///
/// Under a grouping's `groups`, its keys and its window (`docs/sql-ordered-reads-plan.md`,
/// section 12), a read in the order of its keys is weighed first ([`by_groups`]); where it
/// is taken, the pick is that read, its fallback the cheapest read sorted.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(super) fn picked<C: Connector>(
    cx: &Cx<'_, C>,
    table: Option<&Table>,
    source: &Source,
    filter: Option<Bound>,
    numbers: Option<(&Guess<'_>, &[u64])>,
    tail: Option<(&[Key], Window)>,
    (facts, outside): (&order::Facts, Option<&[usize]>),
    groups: Option<Groups<'_>>,
) -> Result<Picked, Error> {
    let collations = cx.tx.db().collations();
    let guess = numbers.map(|(guess, _)| guess);
    // A grouping read in its keys' order, of no conjunct.
    if filter.is_none()
        && let (Some(table), Some(groups)) = (table, groups)
        && let Some(read) = by_groups(cx, (table, source), (&[], 0, &[]), numbers, groups, facts)?
    {
        return Ok(read.picked(table, collations, Vec::new(), 0, guess.is_some()));
    }
    let Some(filter) = filter else {
        // An index read whole that holds the first keys, weighed against the scan
        // (`docs/sql-ordered-reads-plan.md`, section 8).
        if let (Some(table), Some(tail)) = (table, tail)
            && let Some(runs) = whole_runs(cx, (table, source), &[], numbers, tail, facts)?
        {
            return Ok(runs.picked(None, guess.is_some()));
        }
        let mut picked = Picked::scan(None);
        if let Some(guess) = guess {
            picked.read = estimated(guess, (&[], &[], &[]), &picked, 0, None);
        }
        return Ok(picked);
    };
    let mut conjuncts = index::conjuncts(filter);
    let (written, families) = rewritten(
        &mut conjuncts,
        cx.choices.rewrites(),
        cx.choices.filter_order(),
    );
    // Every list of the read is made of these, in this order (`docs/sql-filter-order-plan.md`,
    // section 5).
    debug_assert!(
        in_order_evaluated(&conjuncts[..written], cx.choices.filter_order()),
        "a list out of the order evaluated: {conjuncts:?}"
    );
    let (shares, costs): (Vec<f64>, Vec<f64>) = match guess {
        Some(guess) => (conjuncts.iter())
            .map(|c| (guess.share(c), estimate::conjunct_cost(c)))
            .unzip(),
        None => (Vec::new(), Vec::new()),
    };
    #[cfg(test)]
    let inferred = conjuncts[written..].to_vec();
    // A grouping read in its keys' order (`docs/sql-ordered-reads-plan.md`, section 12).
    if let (Some(table), Some(groups)) = (table, groups)
        && let Some(read) = by_groups(
            cx,
            (table, source),
            (&conjuncts, written, &families),
            numbers,
            groups,
            facts,
        )?
    {
        let picked = read.picked(table, collations, conjuncts, written, guess.is_some());
        #[cfg(test)]
        kept_out(&inferred, picked.filter.as_ref());
        return Ok(picked);
    }
    let mut fallback = None;
    let mut weighing = Weighing::default();
    let take = match table {
        Some(table) => {
            let of = Of {
                conjuncts: &conjuncts,
                written,
                families: &families,
                groups,
                outside,
            };
            let (take, then) = by_cost(cx, table, source, of, numbers, tail, facts, &mut weighing)?;
            fallback = then;
            take
        }
        None => Take::Rule,
    };
    // The fallback's ranges and filter: its candidate's walk over the same conjuncts, made
    // before they go to the pick.
    let then = match (table, fallback) {
        (Some(table), Some((budget, index, held))) => {
            let back = index::pick_at(
                table,
                0,
                collations,
                conjuncts.clone(),
                written,
                Some(&index),
            );
            let Access::Index { index, ranges, .. } = back.access else {
                unreachable!("a candidate is read through its index");
            };
            let then = super::Then {
                budget,
                index,
                ranges,
                filter: back.filter,
                held,
            };
            Some(Box::new(then))
        }
        _ => None,
    };
    // No candidate and no made read: an index read whole that holds the first keys, weighed
    // against the scan (`docs/sql-ordered-reads-plan.md`, section 8).
    if let (Some(table), Some(tail), Take::Rule) = (table, tail, &take)
        && no_candidate(table, collations, &conjuncts)
        && let Some(runs) = whole_runs(
            cx,
            (table, source),
            &conjuncts[..written],
            numbers,
            tail,
            facts,
        )?
    {
        conjuncts.truncate(written);
        return Ok(runs.picked(and(conjuncts), guess.is_some()));
    }
    // A made read weighed in its index's order (`docs/sql-ordered-reads-plan.md`, section 9):
    // what it is weighed by, taken before the pick takes the conjuncts.
    let made = match (table, tail, &take) {
        (Some(table), Some(tail), Take::Rule) => {
            made_numbers(cx, (table, source), &conjuncts, tail, facts, guess)?
        }
        _ => None,
    };
    // Several indexes for the one table (`docs/sql-new-reads-plan.md`, section 11), where the
    // read is not a made one or one in an index's order.
    let single = match &take {
        Take::Rule => Some(None),
        Take::Candidate(index, _, None, Weighed::Held | Weighed::Sorted) => Some(Some(index)),
        _ => None,
    };
    if let (Some(table), Some(single), None, None) = (table, single, &then, &made) {
        let count = match &take {
            Take::Candidate(_, count, ..) => *count,
            _ => None,
        };
        // The read of one index, or the scan, as the estimate has it.
        let weigh = |guess: &Guess<'_>, c: Option<&index::Candidate>| {
            let shares: Vec<f64> = conjuncts.iter().map(|b| guess.share(b)).collect();
            let costs: Vec<f64> = conjuncts.iter().map(estimate::conjunct_cost).collect();
            let numbers = (&shares[..], &costs[..], &families[..]);
            match c {
                Some(c) => {
                    let reach = Reach {
                        answered: c.walk.answered.clone(),
                        ranges: c.ranges.len(),
                        columns: index::key_columns(&c.ranges),
                        unique: c.unique,
                        set: None,
                        pointed: c.pointed.clone(),
                    };
                    let reading = (Reading::Index, Some(&c.index));
                    estimate_of(guess, numbers, reading, &reach, written, count)
                }
                None => {
                    let reading = (Reading::Scan, None);
                    estimate_of(guess, numbers, reading, &Reach::default(), written, None)
                }
            }
        };
        // The numbers the pick gathered, where the block is not estimated.
        let made_guess;
        let guess = match (guess, &weighing.gathered) {
            (Some(guess), _) => Some(guess),
            (None, Some(n)) => {
                let one = std::slice::from_ref(source);
                made_guess = Guess::new(one, &[0], &n.lengths, &n.statistics, collations, n.tuning);
                Some(&made_guess)
            }
            (None, None) => None,
        };
        let list: Vec<&Bound> = conjuncts.iter().collect();
        let of = (&list[..], written, &families[..]);
        let chosen = super::merged::read(
            (cx.tx, cx.choices),
            (table, 0, 0),
            Some((cx, source)),
            of,
            single.map(String::as_str),
            tail.is_some(),
            (guess, &weighing.counts),
            weigh,
        )?;
        if let Some(chosen) = chosen {
            let filter: Vec<Bound> = (conjuncts.into_iter().take(written).enumerate())
                .filter(|(i, _)| !chosen.answered.contains(i))
                .map(|(_, b)| b)
                .collect();
            let picked = Picked {
                access: chosen.access,
                filter: and(filter),
                fixed: Vec::new(),
                reach: Reach {
                    answered: chosen.answered,
                    ranges: chosen.ranges,
                    columns: 0,
                    unique: false,
                    set: None,
                    pointed: None,
                },
                read: chosen.read,
                order: index::Order::Held,
            };
            #[cfg(test)]
            kept_out(&inferred, picked.filter.as_ref());
            return Ok(picked);
        }
    }
    let mut picked = match (table, &take) {
        (Some(_), Take::Whole(index, ..)) => {
            conjuncts.truncate(written);
            whole_read(index.clone(), and(conjuncts))
        }
        (Some(table), Take::Candidate(index, ..)) => index::pick_at(
            table,
            0,
            collations,
            conjuncts,
            written,
            Some(index.as_str()),
        ),
        (Some(table), Take::Rule) => index::pick_at(table, 0, collations, conjuncts, written, None),
        (None, _) => {
            conjuncts.truncate(written);
            Picked::scan(and(conjuncts))
        }
    };
    picked.order = match (&take, then) {
        (_, Some(then)) => index::Order::Then(then),
        (Take::Candidate(.., Weighed::Sorted) | Take::Whole(.., Weighed::Sorted), None) => {
            index::Order::Sorted
        }
        _ => index::Order::Held,
    };
    #[cfg(test)]
    kept_out(&inferred, picked.filter.as_ref());
    #[cfg(test)]
    if let index::Order::Then(then) = &picked.order {
        kept_out(&inferred, then.filter.as_ref());
    }
    if let (Some(table), Access::Made { index, values, .. }) = (table, &mut picked.access)
        && cx.choices.tuned().searches
    {
        let rows_a_value = guess.and_then(|guess| guess.rows_a_value(0, index, 1));
        let rows_a_value = rows_a_value.unwrap_or(choose::ROWS_A_VALUE as f64);
        index::price_sets(values, table, index, rows_a_value);
    }
    if let Some(guess) = guess {
        let numbers = (&shares[..], &costs[..], &families[..]);
        picked.read = match &take {
            Take::Whole(_, read, _) | Take::Candidate(_, _, Some(read), _) => *read,
            Take::Candidate(_, count, None, _) => {
                estimated(guess, numbers, &picked, written, *count)
            }
            Take::Rule => estimated(guess, numbers, &picked, written, None),
        };
    }
    if let (Some(made), Some(tail)) = (made, tail) {
        made_weighed(
            cx,
            source,
            &mut picked,
            &made,
            guess,
            (&families, written),
            tail,
        );
    }
    Ok(picked)
}

/// What a grouping asks of its read (`docs/sql-ordered-reads-plan.md`, section 12): its
/// keys, ascending, in the order written, constants passed over; its window, of groups; and
/// the share of the groups its `HAVING` keeps, a half a conjunct, as the estimate has it.
#[derive(Clone, Copy)]
pub(super) struct Groups<'a> {
    pub(super) keys: &'a [Key],
    pub(super) window: Window,
    pub(super) having: f64,
}

/// A grouping read in its keys' order, as [`groups_read`] took it: its index, read through
/// the ranges of the candidate at this place or whole, its read as the estimate has it, its
/// budget,
/// and its fallback's index, the cheapest read sorted (`None`: the same index read whole,
/// its ids sorted, a scan's worth).
struct GroupsRead {
    index: String,
    candidate: Option<usize>,
    read: Read,
    budget: u64,
    fallback: Option<String>,
    held: usize,
}

impl GroupsRead {
    /// The pick of `table` over `conjuncts`, the first `written` written: the index in its
    /// order, giving up past its budget onto its fallback; its estimate where `estimated`.
    fn picked(
        self,
        table: &Table,
        collations: &crate::model::tables::Collations,
        mut conjuncts: Vec<Bound>,
        written: usize,
        estimated: bool,
    ) -> Picked {
        let back = match &self.fallback {
            Some(index) => {
                let list = conjuncts.clone();
                index::pick_at(table, 0, collations, list, written, Some(index))
            }
            None => {
                let mut list = conjuncts.clone();
                list.truncate(written);
                whole_read(self.index.clone(), and(list))
            }
        };
        let Access::Index { index, ranges, .. } = back.access else {
            unreachable!("a fallback is read through its index");
        };
        let then = super::Then {
            budget: self.budget,
            index,
            ranges,
            filter: back.filter,
            held: self.held,
        };
        let mut picked = match self.candidate {
            None => {
                conjuncts.truncate(written);
                whole_read(self.index, and(conjuncts))
            }
            Some(_) => index::pick_at(table, 0, collations, conjuncts, written, Some(&self.index)),
        };
        picked.order = index::Order::Then(Box::new(then));
        if estimated {
            picked.read = self.read;
        }
        picked
    }
}

/// An index whose order is a grouping's (`docs/sql-ordered-reads-plan.md`, section 12):
/// the index, the candidate it is read through (`None`: read whole), and how it holds the
/// keys.
type GroupHolder<'t> = (
    &'t crate::model::tables::Index,
    Option<usize>,
    order::Holding,
);

/// The indexes of `table` whose order is `keys`', a grouping's
/// (`docs/sql-ordered-reads-plan.md`, section 12): each candidate's and each index read
/// whole that the handle can open, where every key is held forward under the columns its
/// ranges fix, read through `facts`, and every column after them is fixed by the ranges (a
/// group's rows then come in row id order, as the map reads them).
fn group_holders<'t>(
    table: &'t Table,
    collations: &crate::model::tables::Collations,
    candidates: &[index::Candidate],
    keys: &[Key],
    facts: &order::Facts,
) -> Vec<GroupHolder<'t>> {
    let columns = table.columns();
    let holds = |ix: &crate::model::tables::Index, fixed: &[usize]| {
        let h = order::held(ix, columns, 0, fixed, keys, facts);
        let after = (h.columns..ix.columns().len()).all(|p| fixed.contains(&p));
        (h.count == keys.len() && h.descending == Some(false) && after).then_some(h)
    };
    let mut holders = Vec::new();
    for (k, c) in candidates.iter().enumerate() {
        if let Some(ix) = (table.indexes()).find(|ix| ix.name() == c.index)
            && let Some(h) = holds(ix, &c.fixed())
        {
            holders.push((ix, Some(k), h));
        }
    }
    for ix in (table.indexes()).filter(|ix| index::can_open(ix, columns, collations)) {
        if let Some(h) = holds(ix, &[]) {
            holders.push((ix, None, h));
        }
    }
    holders
}

/// Whether the choices weigh a grouping read in its keys' order
/// (`docs/sql-ordered-reads-plan.md`, section 12): its section and the heuristics plan's
/// section 6 on, the choices picking by cost, and keys asked.
fn groups_weighed(choices: &super::Choices, groups: Option<Groups<'_>>) -> bool {
    groups.is_some_and(|g| !g.keys.is_empty())
        && choices.in_order().groups
        && choices.tuned().ordered
        && choices.picking() == Pick::Chosen
}

/// A grouping of one table, `table`, read in the order of its keys
/// (`docs/sql-ordered-reads-plan.md`, section 12), over the conjuncts `list`, the first
/// `written` written, their families `families`, by the numbers of `guess`: each of
/// `holders` weighed against the cheapest of `candidates` read sorted, their ranges'
/// `counts` where they were counted (the scan where there is none): its rows expected, the
/// groups wanted over the share the `HAVING` keeps, times the rows a group, and one row
/// more, within the executor's budget; its cost at `EXPECTED_TIMES` times them within the
/// bar where the groups are a number read (a key of the rows, or the rows a value of the
/// index's columns before the keys over those of the columns they cover, by the table's
/// statistics), else, with the heuristic, within `ON_A_GUESS_GROUPED` times it (the bar
/// itself); the least taken, its fallback the cheapest read sorted. With the margin off, the
/// first. `None` where none is taken.
#[allow(clippy::too_many_arguments)]
fn groups_read(
    choices: &super::Choices,
    table: &Table,
    guess: &Guess<'_>,
    (list, written, families): (&[&Bound], usize, &[Option<usize>]),
    (candidates, counts): (&[index::Candidate], &[Option<f64>]),
    holders: Vec<GroupHolder<'_>>,
    groups: Groups<'_>,
) -> Option<GroupsRead> {
    let in_order = choices.in_order();
    let keys = groups.keys;
    let shares: Vec<f64> = list.iter().map(|b| guess.share(b)).collect();
    let costs: Vec<f64> = list.iter().map(|b| estimate::conjunct_cost(b)).collect();
    let numbers = (&shares[..], &costs[..], families);
    let scan = estimate_of(
        guess,
        numbers,
        (Reading::Scan, None),
        &Reach::default(),
        written,
        None,
    );
    let sorted: Vec<Read> = (candidates.iter().enumerate())
        .map(|(k, c)| {
            let reach = Reach {
                answered: c.walk.answered.clone(),
                ranges: c.ranges.len(),
                columns: index::key_columns(&c.ranges),
                unique: c.unique,
                set: None,
                pointed: c.pointed.clone(),
            };
            let count = counts.get(k).copied().flatten();
            estimate_of(
                guess,
                numbers,
                (Reading::Index, Some(&c.index)),
                &reach,
                written,
                count,
            )
        })
        .collect();
    // The bar: the cheapest read sorted, the first of equal costs; the scan where no index
    // takes a conjunct.
    let cheapest = (0..sorted.len()).reduce(|b, k| match sorted[k].cost < sorted[b].cost {
        true => k,
        false => b,
    });
    let bar = cheapest.map_or(scan.cost, |k| sorted[k].cost);
    let length = guess.length(0);
    let by_id = choose::by_id(guess.tuning(), length);
    let times = order::expected_times();
    let forced = !in_order.margin;
    let wanted = groups.window.wanted() as f64;
    // The groups as the estimate has them, the product of the keys' values.
    let product: f64 = (keys.iter())
        .map(|k| match k.value {
            Bound::Column(p) => guess.values(p),
            _ => 1.0,
        })
        .product();
    let mut best: Option<GroupsRead> = None;
    for (ix, k, h) in holders {
        let (holds, kept, ranges, search, filter) = match k {
            Some(k) => {
                let c = &candidates[k];
                let filter: Vec<usize> = (0..written)
                    .filter(|i| !c.walk.answered.contains(i))
                    .collect();
                let search = guess.search(0, &c.index, index::key_columns(&c.ranges));
                let read = sorted[k];
                (
                    read.gathered.rows,
                    read.kept,
                    c.ranges.len() as f64,
                    search,
                    filter,
                )
            }
            None => {
                let search = guess.search(0, ix.name(), 0);
                (length, scan.kept, 1.0, search, (0..written).collect())
            }
        };
        // The rows a group keeps, and whether that number was read: one, of a key of the
        // rows; the rows a value of the columns the read covers, by the table's statistics,
        // times the share its filter keeps; else the kept rows over the guess's groups.
        let share = match holds > 0.0 {
            true => (kept / holds).min(1.0),
            false => 0.0,
        };
        let each = (h.columns > 0)
            .then(|| guess.rows_a_value(0, ix.name(), h.columns))
            .flatten();
        let (per, read) = if order::is_key(table, ix, h.columns) {
            (1.0, true)
        } else if let Some(each) = each {
            ((each * share).max(1.0), true)
        } else {
            (kept / product.min(kept).max(1.0), false)
        };
        let end = wanted / groups.having * per + 1.0;
        let (rows, within) = order::expected(holds, kept, end, length, by_id);
        if !forced && !within {
            continue;
        }
        let reading = |rows: f64| {
            let filtering = estimate::evaluated(&filter, &costs, rows, |before| {
                estimate::weighed(&shares, families, before)
            });
            search * ranges + by_id * rows + choose::slots(guess.tuning(), rows) + filtering
        };
        let most = reading((times * rows).min(holds));
        let cost = reading(rows);
        // Cheaper than the bar, as `by_cost` and the join take a read in order.
        let taken = forced
            || cost < bar
                && match read {
                    true => most <= bar,
                    false => in_order.guesses && most <= order::ON_A_GUESS_GROUPED * bar,
                };
        if !taken || best.as_ref().is_some_and(|b| forced || b.read.cost <= cost) {
            continue;
        }
        let gives = match holds > 0.0 {
            true => (rows * kept / holds).min(kept),
            false => 0.0,
        };
        best = Some(GroupsRead {
            index: ix.name().to_string(),
            candidate: k,
            read: Read::sound(
                Gathered {
                    rows,
                    word: Word::Guessed,
                },
                gives,
                cost,
            ),
            budget: (times * rows).ceil().max(1.0) as u64,
            fallback: cheapest.map(|k| candidates[k].index.clone()),
            held: keys.len(),
        });
    }
    best
}

/// A grouping of one table, `source`, read in the order of its keys
/// (`docs/sql-ordered-reads-plan.md`, section 12), where no index takes any of its
/// `conjuncts` (`by_cost` weighs it where one does): [`groups_read`] of the indexes read
/// whole, against the scan, by `numbers`, its block's, or, where the block gives none and
/// the choices read numbers, its length and statistics gathered here. Not inlined: it sits
/// under every level of subqueries.
#[inline(never)]
fn by_groups<C: Connector>(
    cx: &Cx<'_, C>,
    (table, source): (&Table, &Source),
    (conjuncts, written, families): (&[Bound], usize, &[Option<usize>]),
    numbers: Option<(&Guess<'_>, &[u64])>,
    groups: Groups<'_>,
    facts: &order::Facts,
) -> Result<Option<GroupsRead>, Error> {
    let choices = cx.choices;
    if !groups_weighed(choices, Some(groups)) {
        return Ok(None);
    }
    let collations = cx.tx.db().collations();
    let list: Vec<&Bound> = conjuncts.iter().collect();
    if !no_candidate(table, collations, conjuncts) {
        return Ok(None);
    }
    let holders = group_holders(table, collations, &[], groups.keys, facts);
    if holders.is_empty() {
        return Ok(None);
    }
    let gathered = match numbers {
        Some(_) => None,
        None if choices.counted() != Counts::Never || choices.analysed() != Analysed::Ignored => {
            Some(numbers::gather(cx, std::slice::from_ref(source))?)
        }
        None => return Ok(None),
    };
    let one = std::slice::from_ref(source);
    let made;
    let guess = match (&gathered, numbers) {
        (Some(n), _) => {
            made = Guess::new(one, &[0], &n.lengths, &n.statistics, collations, n.tuning);
            &made
        }
        (None, Some((guess, _))) => guess,
        (None, None) => return Ok(None),
    };
    Ok(groups_read(
        choices,
        table,
        guess,
        (&list, written, families),
        (&[], &[]),
        holders,
        groups,
    ))
}

/// Whether no index of `table` takes any of `conjuncts`, and none is a made read's.
fn no_candidate(
    table: &Table,
    collations: &crate::model::tables::Collations,
    conjuncts: &[Bound],
) -> bool {
    let refs: Vec<&Bound> = conjuncts.iter().collect();
    index::made_looked(table, 0, collations, &refs).is_none()
        && index::candidates(table, 0, collations, &refs).is_empty()
}

/// An index read whole in its order that holds only the first keys, as [`whole_runs`] took
/// it: its name, its read as the estimate has it, its budget and how many keys it holds.
struct WholeRuns {
    index: String,
    read: Read,
    budget: u64,
    held: usize,
}

impl WholeRuns {
    /// The pick: the index read whole, `filter` its filter, giving up past its budget onto
    /// the same index read whole, which the executor scans; its estimate where `estimated`.
    fn picked(self, filter: Option<Bound>, estimated: bool) -> Picked {
        let mut picked = whole_read(self.index.clone(), filter.clone());
        let then = super::Then {
            budget: self.budget,
            index: self.index,
            ranges: vec![Range {
                from: std::ops::Bound::Unbounded,
                to: std::ops::Bound::Unbounded,
            }],
            filter,
            held: self.held,
        };
        picked.order = index::Order::Then(Box::new(then));
        if estimated {
            picked.read = self.read;
        }
        picked
    }
}

/// A read of `table`, `source`, that no index takes a conjunct of, its conjuncts `written`,
/// under a `tail` of keys and a window (`docs/sql-ordered-reads-plan.md`, section 8): each
/// index the handle can open whose order is the first keys', read whole, each run of them
/// sorted by the rest, weighed against the scan, as `by_cost` weighs a candidate that holds
/// them: its rows expected and one run more within the executor's budget, and its cost at
/// `EXPECTED_TIMES` times them within the scan's, or, its run's length a guess, within
/// `ON_A_GUESS` times it; the least taken. Where the plan's section 8 and the heuristics
/// plan's section 6 are on, the choices pick by cost and read numbers, its block's or its
/// own gathered here. `None` where none is taken. Not inlined: it sits under every level of
/// subqueries.
#[inline(never)]
fn whole_runs<C: Connector>(
    cx: &Cx<'_, C>,
    (table, source): (&Table, &Source),
    written: &[Bound],
    numbers: Option<(&Guess<'_>, &[u64])>,
    (keys, window): (&[Key], Window),
    facts: &order::Facts,
) -> Result<Option<WholeRuns>, Error> {
    let choices = cx.choices;
    let collations = cx.tx.db().collations();
    let columns = table.columns();
    if !choices.in_order().runs || !choices.tuned().ordered || choices.picking() != Pick::Chosen {
        return Ok(None);
    }
    let holdings: Vec<(&crate::model::tables::Index, order::Holding)> = (table.indexes())
        .filter(|ix| index::can_open(ix, columns, collations))
        .map(|ix| (ix, order::held(ix, columns, 0, &[], keys, facts)))
        .collect();
    // An index that holds every key is the order's alone (`order::access`), never weighed
    // against one that holds the first of them.
    let every = |h: &order::Holding| h.count == keys.len() && h.descending.is_some();
    if holdings.iter().any(|(_, h)| every(h)) {
        return Ok(None);
    }
    let holders: Vec<(&crate::model::tables::Index, order::Holding)> = (holdings.into_iter())
        .filter(|(_, h)| order::holds_first(*h, keys))
        .collect();
    if holders.is_empty() {
        return Ok(None);
    }
    let gathered = match numbers {
        Some(_) => None,
        None if choices.counted() != Counts::Never || choices.analysed() != Analysed::Ignored => {
            Some(numbers::gather(cx, std::slice::from_ref(source))?)
        }
        None => return Ok(None),
    };
    let one = std::slice::from_ref(source);
    let made;
    let guess = match (&gathered, numbers) {
        (Some(n), _) => {
            made = Guess::new(one, &[0], &n.lengths, &n.statistics, collations, n.tuning);
            &made
        }
        (None, Some((guess, _))) => guess,
        (None, None) => return Ok(None),
    };
    let shares: Vec<f64> = written.iter().map(|b| guess.share(b)).collect();
    let costs: Vec<f64> = written.iter().map(estimate::conjunct_cost).collect();
    let families = vec![None; written.len()];
    let numbers = (&shares[..], &costs[..], &families[..]);
    let scan = estimate_of(
        guess,
        numbers,
        (Reading::Scan, None),
        &Reach::default(),
        written.len(),
        None,
    );
    let (length, kept, bar) = (guess.length(0), scan.kept, scan.cost);
    let by_id = choose::by_id(guess.tuning(), length);
    let end = window.wanted() as f64;
    let filter: Vec<usize> = (0..written.len()).collect();
    let times = order::expected_times();
    let mut best: Option<WholeRuns> = None;
    for (ix, holding) in holders {
        let search = guess.search(0, ix.name(), 0);
        let reading = |rows: f64| {
            let filtering = estimate::evaluated(&filter, &costs, rows, |before| {
                estimate::weighed(&shares, &families, before)
            });
            search + by_id * rows + choose::slots(guess.tuning(), rows) + filtering
        };
        let (run, read) = order::run_length(table, ix, holding.columns, guess.statistic(0), length);
        let (rows, within) = order::expected(length, kept, end, length, by_id);
        let rows = (rows + run).min(length);
        // With the margin off, for the tests, the first is taken whatever it costs.
        let forced = !choices.in_order().margin;
        if !forced && (!within || rows * by_id >= length) {
            continue;
        }
        let most = reading((times * rows).min(length));
        let cost = reading(rows);
        // Cheaper than the bar, as `by_cost` and the join take a read in order.
        let taken = forced
            || cost < bar
                && match read {
                    true => most <= bar,
                    false => choices.in_order().guesses && most <= order::ON_A_GUESS * bar,
                };
        if !taken || best.as_ref().is_some_and(|b| forced || b.read.cost <= cost) {
            continue;
        }
        let gives = match length > 0.0 {
            true => (rows * kept / length).min(kept),
            false => 0.0,
        };
        best = Some(WholeRuns {
            index: ix.name().to_string(),
            read: Read::sound(
                Gathered {
                    rows,
                    word: Word::Guessed,
                },
                gives,
                cost,
            ),
            budget: (times * rows).ceil().max(1.0) as u64,
            held: holding.count,
        });
    }
    Ok(best)
}

/// What a made read is weighed in its index's order by (`docs/sql-ordered-reads-plan.md`,
/// section 9): the table's numbers, where its block gives none, and its conjuncts' shares
/// and costs.
struct MadeNumbers {
    gathered: Option<numbers::Numbers>,
    shares: Vec<f64>,
    costs: Vec<f64>,
}

/// Whether a read of `table`, `source`, over `conjuncts` is a made read whose index holds
/// the `tail`'s keys under the columns its templates fix when it opens, read through
/// `facts`, to be weighed in that order (`docs/sql-ordered-reads-plan.md`, section 9, a
/// heuristic): where the plan's sections 9 and its weighing are on, and the table is
/// analysed. Its numbers are `guess`'s, its block's, or, where the block gives none and the
/// choices read statistics, its length and statistics gathered here, so that a plan reads
/// them where it read none. `None` where it is not weighed. Not inlined: it sits under
/// every level of subqueries.
#[inline(never)]
fn made_numbers<C: Connector>(
    cx: &Cx<'_, C>,
    (table, source): (&Table, &Source),
    conjuncts: &[Bound],
    (keys, _): (&[Key], Window),
    facts: &order::Facts,
    guess: Option<&Guess<'_>>,
) -> Result<Option<Box<MadeNumbers>>, Error> {
    let in_order = cx.choices.in_order();
    if !in_order.made || !in_order.made_weighed {
        return Ok(None);
    }
    let collations = cx.tx.db().collations();
    let refs: Vec<&Bound> = conjuncts.iter().collect();
    let Some(looked) = index::made_looked(table, 0, collations, &refs) else {
        return Ok(None);
    };
    let Some(ix) = table.indexes().find(|ix| ix.name() == looked.index) else {
        return Ok(None);
    };
    let fixed = index::made_fixed(ix, table.columns(), &looked.templates);
    let holding = order::held(ix, table.columns(), 0, &fixed, keys, facts);
    if holding.count < keys.len() || holding.descending.is_none() {
        return Ok(None);
    }
    let gathered = match guess {
        Some(_) => None,
        None if cx.choices.analysed() != Analysed::Ignored => {
            Some(numbers::gather(cx, std::slice::from_ref(source))?)
        }
        None => return Ok(None),
    };
    let one = std::slice::from_ref(source);
    let made;
    let guess = match (&gathered, guess) {
        (Some(n), _) => {
            made = Guess::new(one, &[0], &n.lengths, &n.statistics, collations, n.tuning);
            &made
        }
        (None, Some(guess)) => guess,
        (None, None) => return Ok(None),
    };
    if !guess.analysed(0) {
        return Ok(None);
    }
    let (shares, costs) = (conjuncts.iter())
        .map(|c| (guess.share(c), estimate::conjunct_cost(c)))
        .unzip();
    Ok(Some(Box::new(MadeNumbers {
        gathered,
        shares,
        costs,
    })))
}

/// `picked`, a made read of `source` whose index holds the tail's keys, weighed in that order
/// against itself sorted (`docs/sql-ordered-reads-plan.md`, section 9), by `made`, `guess`
/// where its block gives numbers, its conjuncts' families and the first `written` of them
/// written: the rows its ranges hold by the table's statistics; the rows expected
/// (`order::expected`), read in order within the executor's budget and the margin, its
/// budget `EXPECTED_TIMES` times them (`Order::Budget`), else sorted (`Order::Sorted`).
/// Where its rows are not the statistics', it is left to the rule. Where its block is
/// estimated, its estimate is the read in order's.
fn made_weighed<C: Connector>(
    cx: &Cx<'_, C>,
    source: &Source,
    picked: &mut Picked,
    made: &MadeNumbers,
    guess: Option<&Guess<'_>>,
    (families, written): (&[Option<usize>], usize),
    (_, window): (&[Key], Window),
) {
    let Access::Made { index, .. } = &picked.access else {
        return;
    };
    let collations = cx.tx.db().collations();
    let one = std::slice::from_ref(source);
    let built;
    let weighing = match (&made.gathered, guess) {
        (Some(n), _) => {
            built = Guess::new(one, &[0], &n.lengths, &n.statistics, collations, n.tuning);
            &built
        }
        (None, Some(guess)) => guess,
        (None, None) => return,
    };
    let numbers = (&made.shares[..], &made.costs[..], families);
    let reading = (Reading::Made, Some(index));
    let sorted = estimate_of(weighing, numbers, reading, &picked.reach, written, None);
    if sorted.gathered.word != Word::Statistics {
        return;
    }
    let (holds, kept) = (sorted.gathered.rows, sorted.kept);
    let length = weighing.length(0);
    let by_id = choose::by_id(weighing.tuning(), length);
    let end = window.wanted() as f64;
    let (rows, within) = order::expected(holds, kept, end, length, by_id);
    if !within {
        picked.order = index::Order::Sorted;
        return;
    }
    let filter: Vec<usize> = (0..written)
        .filter(|i| !picked.reach.answered.contains(i))
        .collect();
    let mut ranges = picked.reach.ranges as f64;
    if let Some((_, size)) = picked.reach.set {
        ranges *= size;
    }
    let search = weighing.search(0, index, picked.reach.columns);
    let in_order = |rows: f64| {
        let filtering = estimate::evaluated(&filter, &made.costs, rows, |before| {
            estimate::weighed(&made.shares, families, before)
        });
        search * ranges + by_id * rows + choose::slots(weighing.tuning(), rows) + filtering
    };
    let times = order::expected_times();
    if in_order((times * rows).min(holds)) > sorted.cost {
        picked.order = index::Order::Sorted;
        return;
    }
    picked.order = index::Order::Budget((times * rows).ceil().max(1.0) as u64);
    if guess.is_some() {
        let word = match rows < holds {
            true => Word::Guessed,
            false => Word::Statistics,
        };
        let gives = match holds > 0.0 {
            true => (rows * kept / holds).min(kept),
            false => 0.0,
        };
        picked.read = Read::sound(Gathered { rows, word }, gives, in_order(rows));
    }
}

/// Where a read in an index's order the weighing took gives up: its budget, the index of
/// the cheapest read sorted, and how many keys it holds (`docs/sql-ordered-reads-plan.md`,
/// section 8).
type Fallen = Option<(u64, String, usize)>;

/// How one table's read was decided (`docs/sql-counts-plan.md`, sections 6 and 7).
enum Take {
    /// The rule's: `pick_at`'s first candidate, a made read, or no index; nothing counted.
    Rule,
    /// The candidate of this name, its ranges holding the rows given where they were
    /// counted, and, where section 7 weighed it as read in its index's order, the estimate
    /// of that read: within the budget the rows it reads by id; past it, with the heuristics
    /// plan's section 6 off, the sorted read after about a scan's worth. Beside it, how an
    /// index that holds the keys is read.
    Candidate(String, Option<f64>, Option<Read>, Weighed),
    /// The index of this name read whole in its order, section 7's ordered read, and its
    /// estimate.
    Whole(String, Read, Weighed),
}

/// What the weighing decided of a read in an index's order (`docs/sql-heuristics-plan.md`,
/// section 6).
#[derive(Clone, Copy)]
enum Weighed {
    /// Nothing: read in its order wherever its index holds the keys, as before the plan.
    Held,
    /// Sorted, though its index holds the keys: the margin turned it away, or it is past
    /// the budget.
    Sorted,
    /// In its order, giving up after `budget` rows by id onto the candidate at `fallback`
    /// read sorted, holding the first `held` keys (every one where it holds them all:
    /// `docs/sql-ordered-reads-plan.md`, section 8).
    InOrder {
        budget: u64,
        fallback: usize,
        held: usize,
    },
}

/// What [`by_cost`] read to pick, for the reads weighed after it (`docs/sql-new-reads-plan.md`,
/// section 11): the numbers it gathered, where its block is not estimated, and each
/// candidate's count, where it counted it.
#[derive(Default)]
struct Weighing {
    gathered: Option<numbers::Numbers>,
    counts: Vec<Option<f64>>,
}

/// A block's conjuncts as its read is picked over them: the first `written` of them
/// written, the inferred after, and each one's family.
#[derive(Clone, Copy)]
struct Of<'a> {
    conjuncts: &'a [Bound],
    written: usize,
    families: &'a [Option<usize>],
    /// A grouping's keys and window, where it is weighed in their order
    /// (`docs/sql-ordered-reads-plan.md`, section 12).
    groups: Option<Groups<'a>>,
    /// The places of the table's columns its block names outside these conjuncts, where a
    /// read of an index alone is weighed (`docs/sql-new-reads-plan.md`, section 14).
    outside: Option<&'a [usize]>,
}

/// The index of one table's read over its block's conjuncts by cost, and the rows its
/// ranges hold where they were counted (`docs/sql-counts-plan.md`, sections 5 to 7), in
/// `cx`: the rule's, reading nothing, where the read is a made one or no index takes
/// anything, or, its block not estimated, where nothing can move the pick (one candidate
/// and no index read whole for the `tail`, nothing counted, or the rule's by the choices);
/// else the gather's pick, its table's length read where `numbers`, its block's
/// estimate's, do not give it, then weighed against each read in an index's order that
/// holds the tail's keys where the table is counted. A test's `Pick::Nth` is the candidate
/// it names, and past the candidates each index read whole that holds the keys.
///
/// With the heuristics plan's section 6 on, a read in an index's order is taken only with a
/// margin: its cost at `EXPECTED_TIMES` times the rows it is expected to read, no more
/// than its ranges hold, no more than the cheapest read sorted; a holding candidate it
/// turns away, or one past the budget, is read sorted, its waste gone; and one taken gives
/// up after `EXPECTED_TIMES` times its expected rows onto the cheapest read sorted, its
/// own where no other is cheaper, named beside the take with the budget.
#[allow(clippy::too_many_arguments)]
fn by_cost<C: Connector>(
    cx: &Cx<'_, C>,
    table: &Table,
    source: &Source,
    of: Of<'_>,
    numbers: Option<(&Guess<'_>, &[u64])>,
    tail: Option<(&[Key], Window)>,
    facts: &order::Facts,
    weighing: &mut Weighing,
) -> Result<(Take, Fallen), Error> {
    let (tx, choices) = (cx.tx, cx.choices);
    let collations = tx.db().collations();
    let columns = table.columns();
    let list: Vec<&Bound> = of.conjuncts.iter().collect();
    let candidates = index::candidates(table, 0, collations, &list);
    if candidates.is_empty() {
        return Ok((Take::Rule, None));
    }
    // Section 7's reads in an index's order: each candidate whose index holds the keys
    // under the columns its ranges fix, and each index that holds them read whole; and,
    // with `docs/sql-ordered-reads-plan.md`'s section 8 and the heuristics plan's section 6,
    // each that holds the first keys, the first of them and the index's columns they cover.
    let runs = choices.in_order().runs && choices.tuned().ordered;
    let index_of = |name: &str| (table.indexes()).find(|ix| ix.name() == name);
    type Partial = Option<(usize, usize)>;
    let first_of = |holding: order::Holding, keys: &[Key]| -> Partial {
        (runs && order::holds_first(holding, keys)).then_some((holding.count, holding.columns))
    };
    let (wholes, holding, partial_wholes, partial): (Vec<String>, Vec<bool>, Vec<_>, Vec<Partial>) =
        match tail {
            Some((keys, _)) => {
                let openable =
                    (table.indexes()).filter(|ix| index::can_open(ix, columns, collations));
                let whole_holdings: Vec<(String, order::Holding)> = openable
                    .map(|ix| {
                        let holding = order::held(ix, columns, 0, &[], keys, facts);
                        (ix.name().to_string(), holding)
                    })
                    .collect();
                let every = |h: order::Holding| h.count == keys.len() && h.descending.is_some();
                let candidate_holdings: Vec<Option<order::Holding>> = (candidates.iter())
                    .map(|c| {
                        index_of(&c.index)
                            .map(|ix| order::held(ix, columns, 0, &c.fixed(), keys, facts))
                    })
                    .collect();
                (
                    (whole_holdings.iter())
                        .filter(|(_, h)| every(*h))
                        .map(|(name, _)| name.clone())
                        .collect(),
                    (candidate_holdings.iter())
                        .map(|h| h.is_some_and(every))
                        .collect(),
                    (whole_holdings.iter())
                        .filter_map(|(name, h)| first_of(*h, keys).map(|p| (name.clone(), p)))
                        .collect(),
                    (candidate_holdings.iter())
                        .map(|h| h.and_then(|h| first_of(h, keys)))
                        .collect(),
                )
            }
            None => (
                Vec::new(),
                vec![false; candidates.len()],
                Vec::new(),
                vec![None; candidates.len()],
            ),
        };
    // A grouping read in its keys' order (`docs/sql-ordered-reads-plan.md`, section 12): the
    // indexes whose order is its keys'.
    let group_holders = match of.groups.filter(|_| groups_weighed(choices, of.groups)) {
        Some(groups) => group_holders(table, collations, &candidates, groups.keys, facts),
        None => Vec::new(),
    };
    let partials = partial.iter().filter(|p| p.is_some()).count() + partial_wholes.len();
    let ordered = !wholes.is_empty() || holding.contains(&true) || partials > 0;
    let picking = choices.picking();
    let reads = candidates.len() + wholes.len();
    // The `k`th read of `Pick::Nth`: a candidate, then a whole read.
    let nth = match picking {
        Pick::Nth(k) => Some(k.min(reads - 1)),
        _ => None,
    };
    // Two reads or more to weigh: one candidate that holds the keys and no index read
    // whole has nothing to weigh, the executor's budget deciding whether it reads in order
    // (section 5's table), but where the heuristics plan's section 6 weighs it in its order
    // against itself sorted. With nothing counted, statistics may still give every
    // candidate a number of its own (`docs/sql-heuristics-plan.md`, section 5).
    let margined = choices.tuned().ordered;
    let holders = holding.iter().filter(|&&h| h).count() + partials;
    let weighable = reads + if margined { holders } else { 0 } + group_holders.len();
    let numbers_read =
        choices.counted() != Counts::Never || choices.analysed() != Analysed::Ignored;
    let by_cost = numbers_read && picking == Pick::Chosen && weighable > 1;
    let mut gathered = None;
    let lengths = match (numbers, nth) {
        (Some((_, lengths)), _) => lengths.to_vec(),
        (None, Some(k)) => {
            let take = match candidates.get(k) {
                Some(c) => Take::Candidate(c.index.clone(), None, None, Weighed::Held),
                None => {
                    let name = wholes[k - candidates.len()].clone();
                    Take::Whole(name, Read::NONE, Weighed::Held)
                }
            };
            return Ok((take, None));
        }
        (None, None) if !by_cost => return Ok((Take::Rule, None)),
        (None, None) => {
            let read = numbers::gather(cx, std::slice::from_ref(source))?;
            let lengths = read.lengths.clone();
            gathered = Some(read);
            lengths
        }
    };
    let made;
    let guess = match numbers {
        Some((guess, _)) => guess,
        None => {
            let read = gathered.as_ref().expect("gathered above");
            let one = std::slice::from_ref(source);
            made = Guess::new(
                one,
                &[0],
                &read.lengths,
                &read.statistics,
                collations,
                read.tuning,
            );
            &made
        }
    };
    let among = numbers::Among {
        table,
        start: 0,
        list: &list,
        families: of.families,
        candidates: &candidates,
        keep: numbers.is_some(),
        outside: of.outside,
    };
    let (read, counts, numbered) =
        numbers::pick(tx, choices, among, lengths[0], guess, 0, collations)?;
    weighing.gathered = gathered.clone();
    weighing.counts = counts.clone();
    // Weighed where the table is picked by cost (`numbers::counting`, the one place that
    // is decided: `docs/sql-heuristics-plan.md`, section 5).
    let weighed = numbered && picking == Pick::Chosen;
    let forced_whole = nth.filter(|&k| k >= candidates.len());
    // A grouping read in its keys' order, weighed by the ranges counted.
    if let Some(groups) = of.groups.filter(|_| weighed && !group_holders.is_empty())
        && let Some(g) = groups_read(
            choices,
            table,
            guess,
            (&list, of.written, of.families),
            (&candidates, &counts),
            group_holders,
            groups,
        )
    {
        let take = match g.candidate {
            Some(k) => Take::Candidate(g.index, counts[k], Some(g.read), Weighed::Held),
            None => Take::Whole(g.index, g.read, Weighed::Held),
        };
        let fallback = g.fallback.expect("a candidate");
        return Ok((take, Some((g.budget, fallback, g.held))));
    }
    let Some((keys, window)) = tail.filter(|_| ordered && (weighed || forced_whole.is_some()))
    else {
        let take = Take::Candidate(read.index, read.count, None, Weighed::Held);
        return Ok((take, None));
    };
    let every_key = keys.len();
    // Section 7: each read costed as the executor makes it, the block's rows kept the same
    // by every read.
    let shares: Vec<f64> = list.iter().map(|b| guess.share(b)).collect();
    let costs: Vec<f64> = list.iter().map(|b| estimate::conjunct_cost(b)).collect();
    let numbers = (&shares[..], &costs[..], of.families);
    let length = guess.length(0);
    let end = window.wanted() as f64;
    let sorted = |k: usize| {
        let c = &candidates[k];
        let reach = Reach {
            answered: c.walk.answered.clone(),
            ranges: c.ranges.len(),
            columns: index::key_columns(&c.ranges),
            unique: c.unique,
            set: None,
            pointed: c.pointed.clone(),
        };
        estimate_of(
            guess,
            numbers,
            (Reading::Index, Some(&c.index)),
            &reach,
            of.written,
            counts[k],
        )
    };
    // Each candidate read sorted: the reads weighed, the margin's bar and the fallback.
    let sorted_reads: Vec<Read> = (0..candidates.len()).map(sorted).collect();
    let first = (candidates.iter())
        .position(|c| c.index == read.index)
        .expect("the pick is a candidate");
    let kept = sorted_reads[first].kept;
    let by_id = choose::by_id(guess.tuning(), length);
    // What a read in an index's order of ranges, `ranges` of them each costing `search`,
    // leaving `filter`, costs reading `rows` by id: its searches, those rows, and its
    // filter's runs for them.
    let reading = |rows: f64, (ranges, search): (f64, f64), filter: &[usize]| {
        let filtering = estimate::evaluated(filter, &costs, rows, |before| {
            estimate::weighed(&shares, of.families, before)
        });
        search * ranges + by_id * rows + choose::slots(guess.tuning(), rows) + filtering
    };
    // Such a read of ranges that hold `holds` rows as it is expected to read: each row by
    // its id, and its filter's runs for them; `None` past the executor's budget, where it
    // gives up and sorts.
    let in_order = |holds: f64, searches: (f64, f64), filter: &[usize], word: Word| {
        let (rows, within) = order::expected(holds, kept, end, length, by_id);
        if !within {
            return None;
        }
        // A read that stops early gathers the window over the share kept, a guess; one
        // that reads every row it holds gathers its holds, as they were found.
        let word = match rows < holds {
            true => Word::Guessed,
            false => word,
        };
        let cost = reading(rows, searches, filter);
        let gives = match holds > 0.0 {
            true => (rows * kept / holds).min(kept),
            false => 0.0,
        };
        Some(Read::sound(Gathered { rows, word }, gives, cost))
    };
    // Section 6's margin: what the read costs at `EXPECTED_TIMES` times the rows it is
    // expected to read, no more than its ranges hold, against the cheapest read sorted, the
    // first of equal costs.
    let cheapest = (0..candidates.len()).fold(0, |b, k| {
        match sorted_reads[k].cost < sorted_reads[b].cost {
            true => k,
            false => b,
        }
    });
    let bar = sorted_reads[cheapest].cost;
    let within_margin = |holds: f64, searches: (f64, f64), filter: &[usize], rows: f64| {
        reading(
            (order::expected_times() * rows).min(holds),
            searches,
            filter,
        ) <= bar
    };
    // A read that holds the first keys (`docs/sql-ordered-reads-plan.md`, section 8), through
    // the index of this name, the first `k` of its columns covered: its rows expected and one
    // run more, no more than it holds, within the executor's budget; within the margin where
    // the run's length was read, else, with the heuristic, within `ON_A_GUESS` times the bar.
    // With the margin off, for the tests, the first such read is taken whatever it costs.
    let guesses = choices.in_order().guesses;
    let forced = !choices.in_order().margin;
    let in_runs = |name: &str, k: usize, holds: f64, searches: (f64, f64), filter: &[usize]| {
        let ix = index_of(name)?;
        let (run, read) = order::run_length(table, ix, k, guess.statistic(0), length);
        let (rows, within) = order::expected(holds, kept, end, length, by_id);
        let rows = (rows + run).min(holds);
        if !forced && (!within || rows * by_id >= length) {
            return None;
        }
        let most = reading(
            (order::expected_times() * rows).min(holds),
            searches,
            filter,
        );
        let taken = match read {
            true => most <= bar,
            false => guesses && most <= order::ON_A_GUESS * bar,
        };
        if !taken && !forced {
            return None;
        }
        let cost = reading(rows, searches, filter);
        let gives = match holds > 0.0 {
            true => (rows * kept / holds).min(kept),
            false => 0.0,
        };
        Some(Read::sound(
            Gathered {
                rows,
                word: Word::Guessed,
            },
            gives,
            cost,
        ))
    };
    // Its budget: `EXPECTED_TIMES` times those rows, at least one; and its fallback, the
    // ordered candidate's own ranges sorted where no other read sorted is cheaper, else the
    // cheapest.
    let budget = |rows: f64| (order::expected_times() * rows).ceil().max(1.0) as u64;
    let fallback = |own: Option<usize>| match own {
        Some(k) if sorted_reads[k].cost <= bar => k,
        _ => cheapest,
    };
    let written: Vec<usize> = (0..of.written).collect();
    let whole_search = |name: &str| (1.0, guess.search(0, name, 0));
    // A whole read in order: the table's rows, its filter every conjunct written; past the
    // budget the executor gives up after about a scan's worth and scans.
    let whole = |name: &str| in_order(length, whole_search(name), &written, Word::Guessed);
    // A whole read a test forces past the budget: the scan the executor falls back to, after
    // about a scan's worth of reads by id. Never weighed: a scan is not weighed against an
    // index (assumption 6).
    if let Some(k) = forced_whole {
        let name = &wholes[k - candidates.len()];
        let read = match whole(name) {
            Some(read) => read,
            None => {
                let scan = estimate_of(
                    guess,
                    numbers,
                    (Reading::Scan, None),
                    &Reach::default(),
                    of.written,
                    None,
                );
                Read::sound(scan.gathered, scan.kept, scan.cost + length)
            }
        };
        return Ok((Take::Whole(name.clone(), read, Weighed::Held), None));
    }
    // Each candidate as it is read: in its index's order where that holds the keys, is
    // within the budget and, with section 6, within the margin, else sorted (with section 6
    // off, a holding one past the budget wasting about a scan's worth first); then each
    // whole read. The least, the first of equal costs.
    let mut best: Option<(f64, Take)> = None;
    let mut first_partial: Option<(f64, Take)> = None;
    for (k, c) in candidates.iter().enumerate() {
        let read = sorted_reads[k];
        let (cost, estimate, weighing) = match holding[k] {
            true => {
                let filter: Vec<usize> = (written.iter().copied())
                    .filter(|i| !c.walk.answered.contains(i))
                    .collect();
                let search = guess.search(0, &c.index, index::key_columns(&c.ranges));
                let searches = (c.ranges.len() as f64, search);
                let holds = read.gathered.rows;
                match in_order(holds, searches, &filter, read.gathered.word) {
                    Some(ordered) if !margined => (ordered.cost, Some(ordered), Weighed::Held),
                    Some(ordered)
                        if within_margin(holds, searches, &filter, ordered.gathered.rows) =>
                    {
                        let weighing = Weighed::InOrder {
                            budget: budget(ordered.gathered.rows),
                            fallback: fallback(Some(k)),
                            held: every_key,
                        };
                        (ordered.cost, Some(ordered), weighing)
                    }
                    // The margin turns it away, or it is past the budget: sorted, from the
                    // start.
                    Some(_) => (read.cost, None, Weighed::Sorted),
                    None if margined => (read.cost, None, Weighed::Sorted),
                    // Past the budget `order::access` still reads it in its order: about a
                    // scan's worth by id, then the sort.
                    None => {
                        let wasted = Read::sound(read.gathered, read.kept, read.cost + length);
                        (wasted.cost, Some(wasted), Weighed::Held)
                    }
                }
            }
            false => (read.cost, None, Weighed::Held),
        };
        if best.as_ref().is_none_or(|(b, _)| cost < *b) {
            let take = Take::Candidate(c.index.clone(), counts[k], estimate, weighing);
            best = Some((cost, take));
        }
        // The candidate in its index's order holding the first keys, beside it sorted.
        if let Some((count, columns_held)) = partial[k] {
            let filter: Vec<usize> = (written.iter().copied())
                .filter(|i| !c.walk.answered.contains(i))
                .collect();
            let search = guess.search(0, &c.index, index::key_columns(&c.ranges));
            let searches = (c.ranges.len() as f64, search);
            let holds = read.gathered.rows;
            if let Some(ordered) = in_runs(&c.index, columns_held, holds, searches, &filter) {
                let weighing = Weighed::InOrder {
                    budget: budget(ordered.gathered.rows),
                    fallback: fallback(Some(k)),
                    held: count,
                };
                let take = Take::Candidate(c.index.clone(), counts[k], Some(ordered), weighing);
                if first_partial.is_none() {
                    let again =
                        Take::Candidate(c.index.clone(), counts[k], Some(ordered), weighing);
                    first_partial = Some((ordered.cost, again));
                }
                if best.as_ref().is_none_or(|(b, _)| ordered.cost < *b) {
                    best = Some((ordered.cost, take));
                }
            }
        }
    }
    // Each whole read within the budget and, with section 6, the margin; one past either
    // is never taken here (past the budget a scan, never weighed against an index).
    for name in &wholes {
        let Some(read) = whole(name) else {
            continue;
        };
        let weighing = match margined {
            false => Weighed::Held,
            true if !within_margin(length, whole_search(name), &written, read.gathered.rows) => {
                continue;
            }
            true => Weighed::InOrder {
                budget: budget(read.gathered.rows),
                fallback: fallback(None),
                held: every_key,
            },
        };
        if best.as_ref().is_none_or(|(b, _)| read.cost < *b) {
            best = Some((read.cost, Take::Whole(name.clone(), read, weighing)));
        }
    }
    // Each index read whole that holds the first keys.
    for (name, (count, columns_held)) in &partial_wholes {
        let Some(read) = in_runs(name, *columns_held, length, whole_search(name), &written) else {
            continue;
        };
        let weighing = Weighed::InOrder {
            budget: budget(read.gathered.rows),
            fallback: fallback(None),
            held: *count,
        };
        if first_partial.is_none() {
            first_partial = Some((read.cost, Take::Whole(name.clone(), read, weighing)));
        }
        if best.as_ref().is_none_or(|(b, _)| read.cost < *b) {
            best = Some((read.cost, Take::Whole(name.clone(), read, weighing)));
        }
    }
    let best = match forced {
        true => first_partial.or(best),
        false => best,
    };
    let take = best.expect("a candidate").1;
    let then = match &take {
        Take::Candidate(
            ..,
            Weighed::InOrder {
                budget,
                fallback,
                held,
            },
        )
        | Take::Whole(
            ..,
            Weighed::InOrder {
                budget,
                fallback,
                held,
            },
        ) => Some((*budget, candidates[*fallback].index.clone(), *held)),
        _ => None,
    };
    Ok((take, then))
}

/// An index read whole in its order, its filter `filter` (`docs/sql-counts-plan.md`,
/// section 7), which `order::access` reads in the index's order.
fn whole_read(index: String, filter: Option<Bound>) -> Picked {
    Picked {
        access: Access::index(
            index,
            vec![Range {
                from: std::ops::Bound::Unbounded,
                to: std::ops::Bound::Unbounded,
            }],
            Ids::Any,
        ),
        filter,
        fixed: Vec::new(),
        reach: Reach {
            answered: Vec::new(),
            ranges: 1,
            columns: 0,
            unique: false,
            set: None,
            pointed: None,
        },
        read: Read::NONE,
        order: index::Order::Held,
    }
}

/// What `picked`, a read of one source whose conjuncts' shares, costs and families are
/// `numbers`, the first `written` of them written, reads as the estimate has it
/// (`docs/sql-estimate-plan.md`, sections 4, 5 and 7), its ranges holding `count` rows
/// where they were counted (`docs/sql-counts-plan.md`, section 6).
fn estimated(
    guess: &Guess<'_>,
    numbers: (&[f64], &[f64], &[Option<usize>]),
    picked: &Picked,
    written: usize,
    count: Option<f64>,
) -> Read {
    let reading = match &picked.access {
        Access::Scan => (Reading::Scan, None),
        Access::Index { index, .. } => (Reading::Index, Some(index)),
        Access::Made { index, .. } => (Reading::Made, Some(index)),
        // Estimated where it is chosen (`docs/sql-new-reads-plan.md`, section 11).
        Access::Merged(_) | Access::Skipped(_) => return picked.read,
    };
    estimate_of(guess, numbers, reading, &picked.reach, written, count)
}

/// How a read of one source reads, as its estimate takes it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    Scan,
    Index,
    Made,
}

/// [`estimated`], of a read `reading` of its index that reaches `reach`.
fn estimate_of(
    guess: &Guess<'_>,
    (shares, costs, families): (&[f64], &[f64], &[Option<usize>]),
    (reading, index): (Reading, Option<&String>),
    reach: &Reach,
    written: usize,
    count: Option<f64>,
) -> Read {
    let length = guess.length(0);
    // The filter: the conjuncts written that the read leaves, in their order, the order
    // evaluated (`evaluation_order`).
    let filter: Vec<usize> = (0..written)
        .filter(|i| !reach.answered.contains(i))
        .collect();
    let all: Vec<usize> = (reach.answered.iter().copied())
        .chain(filter.iter().copied())
        .collect();
    let count = count.filter(|_| reading == Reading::Index);
    // Where a read not counted holds an index's first columns to points of values known
    // when it opens, and the table is analysed, the rows a value of those columns stand
    // for the conjuncts that give the points, times what its other answered conjuncts
    // weigh (`docs/sql-statistics-plan.md`, section 8); then the rows are taken as a
    // count's are. A unique whole key keeps its one row a range.
    let analysed = match (reading, count, &reach.pointed) {
        (Reading::Index | Reading::Made, None, Some(pointed)) if !reach.unique => {
            let rest: Vec<usize> = (reach.answered.iter().copied())
                .filter(|a| !pointed.answered.contains(a))
                .collect();
            let rest = estimate::weighed(shares, families, &rest);
            guess.analysed_rows(0, pointed, reach.ranges as f64, rest)
        }
        _ => None,
    };
    if analysed.is_some() {
        crate::sql::exec::note::analysed();
    }
    let standing = count.or(analysed);
    let (rows, ranges, word) = match (reading, count, analysed) {
        (Reading::Scan, ..) => (length, None, Word::Guessed),
        (_, Some(count), _) => (count.min(length), Some(reach.ranges as f64), Word::Counted),
        (_, None, Some(rows)) => (rows, Some(reach.ranges as f64), Word::Statistics),
        (Reading::Index | Reading::Made, None, None) => {
            let mut answered = estimate::weighed(shares, families, &reach.answered);
            let mut ranges = reach.ranges as f64;
            if let Some((column, size)) = reach.set {
                ranges *= size;
                answered *= (size / guess.values(column)).min(1.0);
            }
            let word = if reach.unique {
                Word::Unique
            } else {
                Word::Guessed
            };
            let rows = choose::gathered(length, answered, ranges, reach.unique);
            (rows, Some(ranges), word)
        }
    };
    // The rows kept: a count stands for every conjunct the read answers, and for each
    // condition of a family one of them is of; the shares for the rest. So do rows from
    // statistics.
    let kept = match standing {
        Some(_) => {
            let held = |i: &usize| {
                families[*i]
                    .is_some_and(|f| (reach.answered.iter()).any(|&a| families[a] == Some(f)))
            };
            let rest: Vec<usize> = filter.iter().copied().filter(|i| !held(i)).collect();
            rows * estimate::weighed(shares, families, &rest)
        }
        None => length * estimate::weighed(shares, families, &all),
    };
    // Each conjunct of the filter for the rows the conjuncts before it keep.
    let filtering = estimate::evaluated(&filter, costs, rows, |before| {
        estimate::weighed(shares, families, before)
    });
    let search = index.map_or(0.0, |index| guess.search(0, index, reach.columns));
    let cost = choose::read_cost(guess.tuning(), length, ranges, rows, search) + filtering;
    Read::sound(Gathered { rows, word }, kept.min(rows), cost)
}

/// The rules of section 3 over the conjuncts of one source's block, where `rewrites`
/// says: how many of the list are written, the inferred ones after them, one scope's; and
/// each conjunct's family, the place of the written condition of constants it is or
/// copies, where a copy was made (section 9). The written ones are put in the order they
/// are evaluated in, as `order` says (`docs/sql-filter-order-plan.md`, section 5), before
/// anything takes their places, whether or not the rewrites are on.
fn rewritten(
    conjuncts: &mut Vec<Bound>,
    rewrites: bool,
    order: FilterOrder,
) -> (usize, Vec<Option<usize>>) {
    if !rewrites {
        evaluation_order(conjuncts, order, |b| b);
        return (conjuncts.len(), vec![None; conjuncts.len()]);
    }
    for conjunct in std::mem::take(conjuncts) {
        conjuncts.extend(factored(conjunct, true).into_iter().map(one_column));
    }
    evaluation_order(conjuncts, order, |b| b);
    let written = conjuncts.len();
    let scope: Vec<&Bound> = conjuncts.iter().collect();
    let inferred = inferred(&scope).inferred;
    let mut families = vec![None; written];
    for i in &inferred {
        if let Kind::Copy { of, .. } = i.kind {
            families[of] = Some(of);
            families.push(Some(of));
        } else {
            families.push(None);
        }
    }
    conjuncts.extend(inferred.into_iter().map(|i| i.bound));
    (written, families)
}

/// The conjuncts `list`, written ones, put in the order they are evaluated in
/// (`docs/sql-filter-order-plan.md`, section 2), each one's expression `bound` of it: under
/// [`FilterOrder::CannotFailFirst`] a stable partition by [`Bound::fails`], those that
/// cannot fail first, then those that can, each in the order given; under
/// [`FilterOrder::Written`] as given. A list so ordered is left as it is, so that a plan's
/// text planned again (`explain_round`) orders nothing. Each conjunct that can fail keeps
/// every conjunct it had before it, so that no row reaches it that did not (section 3).
/// The conjuncts are moved, none cloned; not inlined, since it sits under every level of
/// subqueries.
#[inline(never)]
pub(super) fn evaluation_order<T>(
    list: &mut Vec<T>,
    order: FilterOrder,
    bound: impl Fn(&T) -> &Bound,
) {
    if order == FilterOrder::Written || list.len() < 2 {
        return;
    }
    let fails: Vec<bool> = list.iter().map(|t| bound(t).fails()).collect();
    if is_evaluation_order(&fails) {
        return;
    }
    note::fired(Rule::Ordered);
    let mut first = Vec::with_capacity(list.len());
    let mut then = Vec::new();
    for (t, fails) in std::mem::take(list).into_iter().zip(fails) {
        match fails {
            false => first.push(t),
            true => then.push(t),
        }
    }
    first.append(&mut then);
    *list = first;
}

/// Whether a list whose conjuncts can fail where `fails` says is in the order of
/// [`evaluation_order`]: none that cannot fail after one that can.
pub(in crate::sql) fn is_evaluation_order(fails: &[bool]) -> bool {
    fails.windows(2).all(|w| !(w[0] && !w[1]))
}

/// Whether the list `list` is in the order `order` evaluates (`docs/sql-filter-order-plan.md`,
/// section 5): any list under [`FilterOrder::Written`]. For the assertions of a debug build
/// where a list is made of written conjuncts alone: a finished plan cannot tell a list from
/// one conjunct that is an `AND` (an alias's, a merged item's, a factor's) left alone, nor,
/// in a join's step, a written conjunct from an inferred one.
pub(in crate::sql) fn in_order_evaluated<'a>(
    list: impl IntoIterator<Item = &'a Bound>,
    order: FilterOrder,
) -> bool {
    let fails: Vec<bool> = list.into_iter().map(Bound::fails).collect();
    order == FilterOrder::Written || is_evaluation_order(&fails)
}

/// The `HAVING` of `group` in the order it is evaluated in, as `order` says
/// (`docs/sql-filter-order-plan.md`, section 5): a list of its own, ordered in the read half,
/// of one source or of a join, with a `GROUP BY` or without, after any of its conjuncts
/// moved to the `WHERE` (section 10).
pub(super) fn having_ordered(group: &mut Group, order: FilterOrder) {
    if order == FilterOrder::Written {
        return;
    }
    let Some(having) = group.having.take() else {
        return;
    };
    let mut list = index::conjuncts(having);
    evaluation_order(&mut list, order, |b| b);
    debug_assert!(in_order_evaluated(&list, order), "{list:?}");
    group.having = and(list);
}

/// Panics where `filter` holds a conjunct the same as one of `inferred`: on one table,
/// and in a join's fill, an inferred condition is never evaluated (section 8, and "After
/// the review"). For the tests, which plan every statement through here.
#[cfg(test)]
pub(super) fn kept_out(inferred: &[Bound], filter: Option<&Bound>) {
    let kept: &[Bound] = match filter {
        Some(Bound::Logical {
            op: LogicalOp::And,
            operands,
        }) => operands,
        Some(one) => std::slice::from_ref(one),
        None => &[],
    };
    for i in inferred {
        assert!(
            !kept.iter().any(|k| k.same(i)),
            "an inferred condition in a filter: {i:?}"
        );
    }
}

/// The rules of section 3 over a join's conjuncts, each `ON`'s in the order written and
/// then the `WHERE`'s, where `rewrites` says, in the scopes of `layout`: a factor of an
/// `ON`'s or the `WHERE`'s `OR` a conjunct of it, its reads found by `starts`, where each
/// source's columns start in the joined row; and the conditions each scope infers put
/// after the written ones, with each written equality's class and each family. A factor
/// keeps its `OR`'s `waits` (`docs/sql-proofs-plan.md`, section 13). Where `lend` says, the
/// scope of exactly one group is lent conditions of the block's (section 14, [`lent`]).
/// The written ones are put in the order they are evaluated in, as `order` says
/// (`docs/sql-filter-order-plan.md`, section 5), before anything takes their places, whether
/// or not the rewrites are on: each list a step or a fill evaluates is made of them in this
/// order. Not inlined, as [`picked`] is not.
#[inline(never)]
pub(super) fn joined(
    conjuncts: &mut Vec<Conjunct>,
    layout: &Layout,
    starts: &[usize],
    (rewrites, lend): (bool, bool),
    order: FilterOrder,
) {
    if !rewrites {
        evaluation_order(conjuncts, order, |c| &c.bound);
        return;
    }
    for Conjunct {
        bound, on, waits, ..
    } in std::mem::take(conjuncts)
    {
        for bound in factored(bound, false).into_iter().map(one_column) {
            let reads = reads_of(&bound, starts);
            let mut conjunct = Conjunct::written(bound, on, reads);
            conjunct.waits = waits.clone();
            conjuncts.push(conjunct);
        }
    }
    evaluation_order(conjuncts, order, |c| &c.bound);
    let scopes = scopes(conjuncts, layout);
    let mut classes = 0;
    let mut made = Vec::new();
    for (set, members) in &scopes {
        // The conditions of the block's scope lent to this one, after its own.
        let lent = match (lend, set.as_slice()) {
            (true, &[g]) => lent(conjuncts, &scopes[0].1, layout, starts, g),
            _ => Vec::new(),
        };
        let all: Vec<usize> = members.iter().chain(&lent).copied().collect();
        let scope: Vec<&Bound> = all.iter().map(|&i| &conjuncts[i].bound).collect();
        let Inferences {
            inferred,
            classes: of,
        } = inferred(&scope);
        if (inferred.iter()).any(|i| matches!(i.kind, Kind::Copy { of, .. } if of >= members.len()))
        {
            note::fired(Rule::Lent);
        }
        // The `on` an inferred condition carries: the block's are the `WHERE`'s; a group's,
        // the first equality's of its class, which is inside what every `ON` of the scope
        // is.
        let on_of = |class: usize| {
            let first = of.iter().position(|k| *k == Some(class));
            let first = first.expect("a class has an equality");
            (!set.is_empty())
                .then(|| conjuncts[members[first]].on)
                .flatten()
        };
        for i in inferred {
            let (on, family, class) = match i.kind {
                Kind::Copy { of: at, class } => (on_of(class), Some(all[at]), None),
                Kind::Equality { class: k } => (on_of(k), None, Some(classes + k)),
            };
            let reads = reads_of(&i.bound, starts);
            // A join evaluates it where no read takes it: it raises nothing.
            debug_assert!(!i.bound.fails(), "an inferred condition that can fail");
            made.push(Conjunct {
                bound: i.bound,
                on,
                reads,
                inferred: true,
                family,
                class,
                waits: Vec::new(),
            });
        }
        for (&m, k) in members.iter().zip(&of) {
            conjuncts[m].class = k.map(|k| classes + k);
        }
        classes += of.iter().flatten().max().map_or(0, |&k| k + 1);
    }
    for c in &made {
        if let Some(f) = c.family {
            conjuncts[f].family = Some(f);
        }
    }
    conjuncts.extend(made);
}

/// A join's scopes (section 8), each a set of groups and the places among `conjuncts` of
/// the conjuncts inside exactly it: the block's first, the `WHERE` and every `ON` inside
/// no group; then one for each set of groups an `ON` is inside, in the order first met.
/// The step of `from.rs` reads them too (`docs/sql-from-merge-plan.md`, section 9), over
/// conjuncts not yet rewritten.
pub(super) fn scopes(conjuncts: &[Conjunct], layout: &Layout) -> Vec<(Vec<usize>, Vec<usize>)> {
    let mut scopes: Vec<(Vec<usize>, Vec<usize>)> = vec![(Vec::new(), Vec::new())];
    for (i, c) in conjuncts.iter().enumerate() {
        let inside = layout.inside(c.on);
        match scopes.iter_mut().find(|(set, _)| *set == inside) {
            Some((_, members)) => members.push(i),
            None => scopes.push((inside, vec![i])),
        }
    }
    scopes
}

/// The conditions of the block's scope, among `block` (the places of its conjuncts), lent
/// to the scope of the one group `g` (`docs/sql-proofs-plan.md`, section 14): each
/// condition of constants on a column of a source that is a member of no group and that
/// every order the layout allows reads before every member of `g`. Such a condition is
/// evaluated at its source, before the group is entered, so that every row that reaches
/// the group makes it TRUE: a copy of it through an equality of the group's `ON` refuses
/// no row the `ON` matched for a row that reached it, and the fills are what they were.
pub(super) fn lent(
    conjuncts: &[Conjunct],
    block: &[usize],
    layout: &Layout,
    starts: &[usize],
    g: usize,
) -> Vec<usize> {
    let segment = |w: usize| {
        (layout.segments.iter())
            .position(|s| match s {
                Segment::Run(run) => run.contains(&w),
                Segment::Outer(t) => *t == w,
            })
            .expect("every source is in a segment")
    };
    let first_member = (layout.groups[g].members.iter())
        .map(|&m| segment(m))
        .min()
        .expect("a group has a member");
    let in_no_group = |w: usize| !layout.groups.iter().any(|h| h.members.contains(&w));
    (block.iter().copied())
        .filter(|&i| {
            let Some((p, _)) = condition(&conjuncts[i].bound) else {
                return false;
            };
            let source = (starts.iter())
                .rposition(|&s| s <= p)
                .expect("a column's source");
            in_no_group(source) && segment(source) < first_member
        })
        .collect()
}

/// The places of the sources whose columns `bound` reads, each once and in order, the
/// sources' columns starting at `starts` in the joined row.
pub(super) fn reads_of(bound: &Bound, starts: &[usize]) -> Vec<usize> {
    let source_of = |p: usize| {
        (starts.iter())
            .rposition(|&s| s <= p)
            .expect("a column's source")
    };
    let mut reads: Vec<usize> = bound.columns().into_iter().map(source_of).collect();
    reads.sort_unstable();
    reads.dedup();
    reads
}

// A `HAVING` on a key (section 10).

/// The conjuncts of `group`'s `HAVING` that move to the `WHERE` (section 10), put after
/// `filter`'s, the source's row of `width` columns: of a query with a `GROUP BY`, each that
/// reads one column `c` of the source's row, bare, and besides it constants and captured
/// values alone, a comparison, a `BETWEEN`, an `IN` of a list or an `IS NULL`, negated or
/// not, `c` a key of the `GROUP BY` bare, and for TEXT every comparison in that key's
/// collation. Every row of a group is equal in `c` by that collation, so such a conjunct
/// is the same for each of them, the shown row among them: the rows it refuses taken out
/// before the grouping leave the groups it keeps whole and make no other.
pub(super) fn having(group: &mut Group, filter: &mut Option<Bound>, width: usize) {
    // With no `GROUP BY` there is one group, there even when no row is: nothing moves.
    if group.keys.is_empty() {
        return;
    }
    let Some(having) = group.having.take() else {
        return;
    };
    let keys = &group.keys;
    let (moved, kept): (Vec<Bound>, Vec<Bound>) = index::conjuncts(having)
        .into_iter()
        .partition(|c| on_a_key(c, keys, width));
    group.having = and(kept);
    if moved.is_empty() {
        return;
    }
    note::fired(Rule::Having);
    let mut conjuncts = filter.take().map(index::conjuncts).unwrap_or_default();
    conjuncts.extend(moved);
    *filter = and(conjuncts);
}

/// Whether the `HAVING`'s conjunct `c` is one that moves, as [`having`] says; and whether a
/// condition carried into a grouping goes to its `WHERE` (`docs/sql-from-merge-plan.md`,
/// section 9).
pub(super) fn on_a_key(c: &Bound, keys: &[Key], width: usize) -> bool {
    let value = |b: &Bound| matches!(b, Bound::Const(_) | Bound::Outer(_));
    let (column, bys): (&Bound, Vec<&By>) = match c {
        Bound::Compare {
            left, right, by, ..
        } => match (&**left, &**right) {
            (x @ Bound::Column(_), k) | (k, x @ Bound::Column(_)) if value(k) => (x, vec![by]),
            _ => return false,
        },
        Bound::Between {
            operand,
            low,
            high,
            by,
            ..
        } if value(low) && value(high) => (operand, by.iter().collect()),
        Bound::In { operand, list, .. } if list.iter().all(|(k, _)| value(k)) => {
            (operand, list.iter().map(|(_, by)| by).collect())
        }
        Bound::IsNull { operand, .. } => (operand, Vec::new()),
        _ => return false,
    };
    let Bound::Column(p) = column else {
        return false;
    };
    // A column of the source's row, not an aggregate's place after it.
    if *p >= width {
        return false;
    }
    keys.iter().any(|key| {
        key.value == Bound::Column(*p)
            && match &key.collation {
                // A TEXT key: every comparison in its collation.
                Some(collation) => {
                    (bys.iter()).all(|by| matches!(by, By::Index(Some(c)) if c == collation))
                }
                None => true,
            }
    })
}

// Inferred conditions (section 8).

/// What one scope infers: each condition inferred, in the order made, and the class of
/// each of the scope's conjuncts that is an equality.
pub(in crate::sql) struct Inferences {
    pub(in crate::sql) inferred: Vec<Inferred>,
    pub(in crate::sql) classes: Vec<Option<usize>>,
}

/// A condition inferred, and what it came from.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Inferred {
    pub(in crate::sql) bound: Bound,
    pub(in crate::sql) kind: Kind,
}

/// What an inferred condition came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) enum Kind {
    /// A copy of the scope's conjunct at this position, through an equality of this class.
    Copy { of: usize, class: usize },
    /// An equality of this class between two members no written one joins.
    Equality { class: usize },
}

/// A class (section 8): the columns the equalities of one `By` join, in the order first
/// met, and the position of its first equality.
struct Class<'a> {
    by: &'a By,
    members: Vec<usize>,
    first: usize,
}

/// `bound` as an equality: two bare columns, not the same one, by `=`, compared as two
/// values of one type (`By::Index`).
fn equality(bound: &Bound) -> Option<(usize, usize, &By)> {
    let Bound::Compare {
        op: CompareOp::Eq,
        left,
        right,
        by: by @ By::Index(_),
        ..
    } = bound
    else {
        return None;
    };
    match (&**left, &**right) {
        (Bound::Column(p), Bound::Column(q)) if p != q => Some((*p, *q, by)),
        _ => None,
    }
}

/// `bound` as a condition of constants: the column it reads, and every `By` it compares
/// by. `p op k` or `k op p`, `op` one of `=`, `<`, `<=`, `>` and `>=`, `k` a constant or a
/// captured value; `p BETWEEN k1 AND k2` and `p IN (k1, ...)`, not negated, of constants.
fn condition(bound: &Bound) -> Option<(usize, Vec<&By>)> {
    let value = |b: &Bound| matches!(b, Bound::Const(_) | Bound::Outer(_));
    match bound {
        Bound::Compare {
            op,
            left,
            right,
            by,
            ..
        } if *op != CompareOp::NotEq => match (&**left, &**right) {
            (Bound::Column(p), k) | (k, Bound::Column(p)) if value(k) => Some((*p, vec![by])),
            _ => None,
        },
        Bound::Between {
            operand,
            low,
            high,
            negated: false,
            by,
            ..
        } => match &**operand {
            Bound::Column(p) if low.is_const() && high.is_const() => {
                Some((*p, by.iter().collect()))
            }
            _ => None,
        },
        Bound::In {
            operand,
            list,
            negated: false,
            ..
        } => match &**operand {
            Bound::Column(p) if list.iter().all(|(k, _)| k.is_const()) => {
                Some((*p, list.iter().map(|(_, by)| by).collect()))
            }
            _ => None,
        },
        _ => None,
    }
}

/// The condition of constants `bound`, on the column `from`, with the column `to` in its
/// place.
fn moved(bound: &Bound, from: usize, to: usize) -> Bound {
    let mut copy = bound.clone();
    let swap = |b: &mut Box<Bound>| {
        if **b == Bound::Column(from) {
            **b = Bound::Column(to);
        }
    };
    match &mut copy {
        Bound::Compare { left, right, .. } => {
            swap(left);
            swap(right);
        }
        Bound::Between { operand, .. } | Bound::In { operand, .. } => swap(operand),
        _ => unreachable!("a condition of constants"),
    }
    copy
}

/// What the conjuncts of one `scope`, which are true together, infer through their
/// equalities (section 8): the classes of the equalities of each `By`; each condition of
/// constants on a member copied to every other member, where the columns are not TEXT or
/// every comparison of the condition is in the class's collation; an equality between
/// each two members no written equality joins, compared as the class's are, at the span
/// of its first; none the same as a conjunct of the scope or one inferred before it.
pub(in crate::sql) fn inferred(scope: &[&Bound]) -> Inferences {
    let inferences = inferred_quietly(scope);
    if !inferences.inferred.is_empty() {
        note::fired(Rule::Inferred);
    }
    inferences
}

/// [`inferred`], in a form that notes nothing: for the conditions the step of `from.rs`
/// carries into a subquery in `FROM` (`docs/sql-from-merge-plan.md`, section 9), which the
/// read half infers again for the block.
pub(in crate::sql) fn inferred_quietly(scope: &[&Bound]) -> Inferences {
    let classes = classes_of(scope);
    let class_of =
        |by: &By, c: usize| (classes.iter()).position(|k| k.by == by && k.members.contains(&c));
    let classes_of_conjuncts: Vec<Option<usize>> = (scope.iter())
        .map(|c| equality(c).and_then(|(p, _, by)| class_of(by, p)))
        .collect();
    let mut inferred: Vec<Inferred> = Vec::new();
    let held = |b: &Bound, inferred: &[Inferred]| {
        scope.iter().any(|c| c.same(b)) || inferred.iter().any(|i| i.bound.same(b))
    };
    for (k, class) in classes.iter().enumerate() {
        // An equality in a collation carries a condition in that collation alone.
        let carries = |bys: &[&By]| match class.by {
            By::Index(None) => true,
            by => bys.iter().all(|b| *b == by),
        };
        for (i, conjunct) in scope.iter().enumerate() {
            let Some((p, bys)) = condition(conjunct) else {
                continue;
            };
            if !class.members.contains(&p) || !carries(&bys) {
                continue;
            }
            for &q in &class.members {
                if q == p {
                    continue;
                }
                let copy = moved(conjunct, p, q);
                if !held(&copy, &inferred) {
                    let kind = Kind::Copy { of: i, class: k };
                    inferred.push(Inferred { bound: copy, kind });
                }
            }
        }
        let Bound::Compare { span, .. } = scope[class.first] else {
            unreachable!("a class's first is an equality");
        };
        for (x, &a) in class.members.iter().enumerate() {
            for &b in &class.members[x + 1..] {
                let joined = (scope.iter()).any(|c| {
                    equality(c).is_some_and(|(p, q, by)| {
                        by == class.by && ((p, q) == (a, b) || (p, q) == (b, a))
                    })
                });
                if joined {
                    continue;
                }
                let bound = Bound::Compare {
                    op: CompareOp::Eq,
                    left: Box::new(Bound::Column(a)),
                    right: Box::new(Bound::Column(b)),
                    by: class.by.clone(),
                    span: *span,
                };
                if !held(&bound, &inferred) {
                    let kind = Kind::Equality { class: k };
                    inferred.push(Inferred { bound, kind });
                }
            }
        }
    }
    Inferences {
        inferred,
        classes: classes_of_conjuncts,
    }
}

/// The classes of the equalities of `scope` (section 8), each with the `By` its
/// equalities compare by and its members, the columns, in the order first met: what
/// [`inferred`] infers through, in a form that infers and notes nothing, for what is
/// known of a block's rows (`docs/sql-proofs-plan.md`, section 5).
pub(in crate::sql) fn classes<'a>(scope: &[&'a Bound]) -> Vec<(&'a By, Vec<usize>)> {
    (classes_of(scope).into_iter())
        .map(|k| (k.by, k.members))
        .collect()
}

/// The classes of the equalities of `scope`, in the order of their first equalities.
fn classes_of<'a>(scope: &[&'a Bound]) -> Vec<Class<'a>> {
    let mut classes: Vec<Class<'a>> = Vec::new();
    for (i, conjunct) in scope.iter().enumerate() {
        let Some((p, q, by)) = equality(conjunct) else {
            continue;
        };
        let of = |c: usize, classes: &[Class<'_>]| {
            (classes.iter()).position(|k| k.by == by && k.members.contains(&c))
        };
        match (of(p, &classes), of(q, &classes)) {
            (Some(a), Some(b)) if a != b => {
                let (keep, gone) = (a.min(b), a.max(b));
                let gone = classes.remove(gone);
                classes[keep].members.extend(gone.members);
                classes[keep].first = classes[keep].first.min(gone.first);
            }
            (Some(_), Some(_)) => {}
            (Some(a), None) => classes[a].members.push(q),
            (None, Some(b)) => classes[b].members.push(p),
            (None, None) => classes.push(Class {
                by,
                members: vec![p, q],
                first: i,
            }),
        }
    }
    classes.sort_by_key(|k| k.first);
    classes
}

// An `OR` (section 5).

/// `conjunct` with its common factors taken out, if it is an `OR` that has some: the
/// factors in the first arm's order, then what is left of the `OR`, which is dropped
/// where an arm is left with nothing; else `conjunct` alone. An operand of the first arm
/// is a factor where every other arm has one the same, and it cannot fail, or, with
/// `one_source`, it stands first in every arm, among the operands not yet taken: so that
/// the rewritten form evaluates, for any row, nothing that can fail which the `OR` did
/// not. The factors are found over the `OR` as it stands, and its arms are taken apart
/// only once one is: nothing is copied (section 13).
fn factored(conjunct: Bound, one_source: bool) -> Vec<Bound> {
    let Bound::Logical {
        op: LogicalOp::Or,
        operands,
    } = conjunct
    else {
        return vec![conjunct];
    };
    let taken = factors(&operands, one_source);
    if !taken[0].contains(&true) {
        return vec![Bound::Logical {
            op: LogicalOp::Or,
            operands,
        }];
    }
    note::fired(Rule::Factor);
    let mut factors = Vec::new();
    let mut arms = Vec::with_capacity(operands.len());
    for (a, (arm, taken)) in operands.into_iter().zip(taken).enumerate() {
        let operands = match arm {
            Bound::Logical {
                op: LogicalOp::And,
                operands,
            } => operands,
            other => vec![other],
        };
        let mut left = Vec::new();
        for (operand, taken) in operands.into_iter().zip(taken) {
            match (taken, a) {
                (false, _) => left.push(operand),
                (true, 0) => factors.push(operand),
                // The same as a factor: it goes.
                (true, _) => {}
            }
        }
        arms.push(left);
    }
    // An arm left with nothing is TRUE wherever the factors are: so is the `OR`.
    if arms.iter().all(|arm| !arm.is_empty()) {
        let arms = arms.into_iter().map(|arm| and(arm).expect("an arm left"));
        factors.push(Bound::Logical {
            op: LogicalOp::Or,
            operands: arms.collect(),
        });
    }
    factors
}

/// Which operands of each arm of an `OR` go as its common factors, as [`factored`] says:
/// for each arm, in the order of `arms`, one flag for each operand of its top `AND` (an
/// arm that is no `AND` is one operand). The first arm's are the factors; each other
/// arm's, the operand the same as each. Looked for in one pass over the first arm.
fn factors(arms: &[Bound], one_source: bool) -> Vec<Vec<bool>> {
    let arms: Vec<&[Bound]> = (arms.iter())
        .map(|arm| match arm {
            Bound::Logical {
                op: LogicalOp::And,
                operands,
            } => operands.as_slice(),
            other => std::slice::from_ref(other),
        })
        .collect();
    let mut taken: Vec<Vec<bool>> = arms.iter().map(|arm| vec![false; arm.len()]).collect();
    for (k, f) in arms[0].iter().enumerate() {
        // The first operand of an arm not yet taken, and the first the same as `f`.
        let first = |a: usize, taken: &[Vec<bool>]| taken[a].iter().position(|t| !t);
        let same = |a: usize, taken: &[Vec<bool>]| {
            (0..arms[a].len()).find(|&i| !taken[a][i] && arms[a][i].same(f))
        };
        let leads = one_source
            && first(0, &taken) == Some(k)
            && (1..arms.len()).all(|a| first(a, &taken).is_some_and(|i| arms[a][i].same(f)));
        let places: Option<Vec<usize>> = if leads {
            (1..arms.len()).map(|a| first(a, &taken)).collect()
        } else if !f.fails() {
            (1..arms.len()).map(|a| same(a, &taken)).collect()
        } else {
            None
        };
        let Some(places) = places else {
            continue;
        };
        taken[0][k] = true;
        for (a, p) in places.into_iter().enumerate() {
            taken[a + 1][p] = true;
        }
    }
    taken
}

/// `conjunct` as an `IN`, if it is an `OR` whose every arm is a point of one column: `c =
/// k` or `k = c`, `c` a bare column and `k` a constant, or `c IN (k1, ...)`, not negated,
/// of constants. The `IN` holds the arms' constants in the order written, each with the
/// `By` its arm compared by, and the first arm's span; it has the `OR`'s value for every
/// row and raises nothing, as it did, in turn or searched (`docs/sql-in-list-plan.md`). Else
/// `conjunct` as it is.
fn one_column(conjunct: Bound) -> Bound {
    let Bound::Logical {
        op: LogicalOp::Or,
        operands,
    } = &conjunct
    else {
        return conjunct;
    };
    let mut column = None;
    let mut span = None;
    let mut list = Vec::new();
    for arm in operands {
        let (c, at, mut values) = match arm {
            Bound::Compare {
                op: CompareOp::Eq,
                left,
                right,
                by,
                span,
            } => match (&**left, &**right) {
                (Bound::Column(c), k @ Bound::Const(_))
                | (k @ Bound::Const(_), Bound::Column(c)) => {
                    (*c, *span, vec![(k.clone(), by.clone())])
                }
                _ => return conjunct,
            },
            Bound::In {
                operand,
                list,
                negated: false,
                span,
            } => match &**operand {
                Bound::Column(c) if list.iter().all(|(k, _)| k.is_const()) => {
                    (*c, *span, list.to_vec())
                }
                _ => return conjunct,
            },
            _ => return conjunct,
        };
        if *column.get_or_insert(c) != c {
            return conjunct;
        }
        span.get_or_insert(at);
        list.append(&mut values);
    }
    let (Some(c), Some(span)) = (column, span) else {
        return conjunct;
    };
    note::fired(Rule::In);
    Bound::In {
        operand: Box::new(Bound::Column(c)),
        list: List::of(list),
        negated: false,
        span,
    }
}
