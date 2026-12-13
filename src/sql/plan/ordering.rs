//! A join read in its keys' order (`docs/sql-ordered-reads-plan.md`, sections 4 to 6): the
//! loops whose first table is read through an index that holds the block's keys give the
//! joined rows in the keys' order, so that a `LIMIT` stops them and nothing is sorted.
//!
//! - **The ways** (section 4): for each layout costed, each table it allows first and each
//!   index of it the handle can open that holds every key ([`order::held`], the keys of other
//!   tables read through their classes), that index's read over the table's own conjuncts, a
//!   second pick of it ([`numbers::ordering`]).
//! - **What a way costs** (section 5): its first step read by id, `r` of the `H` rows its
//!   read holds, `r` the window's end over the share of the joined rows a row of it makes;
//!   the rest of the loops ordered and read under that cut ([`Problem::order_from`],
//!   [`Problem::costed_cut`]), what a held table pays whole never cut.
//! - **Taken** where it costs less than the cheapest loops sorted, the bar, and, the margin,
//!   at `EXPECTED_TIMES` times its rows no more than the bar; of several, the least, the
//!   first table in the order written, then the first index in the schema's order, then the
//!   written layout, of equal costs. With the margin off, the first way, for the tests.
//! - **The budget** is `EXPECTED_TIMES` times the rows expected (section 6); the fallback is
//!   chosen by the caller, which holds the cheapest loops sorted.

use super::choose::{self, Costing, Cut, Problem};
use super::estimate::MOST;
use super::index::{self, can_open};
use super::join::{Conjunct, Layout};
use super::numbers::{self, Numbers, OwnRead};
use super::order::{self, Facts};
use super::{Choices, Cx, Key, Source};
use crate::engine::Connector;
use crate::model::tables::Collations;
use crate::sql::Error;
use crate::sql::expr::Bound;

/// How many bars the same loops, read to their end, may cost for a join whose second list
/// of reads cannot be made to fall back on them (`docs/sql-ordered-reads-plan.md`, section
/// 6, a heuristic): 2, a starting value, so that a join that gives up costs three times the
/// sort at most; kept at gate 1 by the user's decision (30 November 2026), not measured as a
/// ladder: part seven found the near case of a conjunct that holds a subquery 3,000 to 86,000
/// times cheaper read in order, and the far end not taken.
pub(in crate::sql) const SAME_LOOPS_TIMES: f64 = 2.0;

/// A layout a join's loops may take, as the chooser of a read in order weighs it: the
/// layout, each source's own conjuncts in it (places among the block's), and each source's
/// read over them as the gather picked it.
pub(super) struct Laid<'a> {
    pub(super) layout: &'a Layout,
    pub(super) own: &'a [Vec<usize>],
    pub(super) picks: &'a [Option<OwnRead>],
}

/// What the block is: its sources, where each one's columns start in the joined row, its
/// conjuncts, the numbers its estimate reads, and the handle's collations.
#[derive(Clone, Copy)]
pub(super) struct Joined<'a> {
    pub(super) sources: &'a [Source],
    pub(super) starts: &'a [usize],
    pub(super) conjuncts: &'a [Conjunct],
    pub(super) numbers: &'a Numbers,
    pub(super) collations: &'a Collations,
}

/// What a block's tail asks of its loops (section 3): its keys, the rows its window wants
/// (its offset and count), and the scope's facts its keys are read through.
#[derive(Clone, Copy)]
pub(super) struct Asked<'a> {
    pub(super) keys: &'a [Key],
    pub(super) end: f64,
    pub(super) facts: &'a Facts,
}

/// Loops read in their first table's order, as the chooser took them: the layout (its place
/// among those weighed), the first table's index, whether the index is read
/// backwards, each source's read over its own conjuncts with the first table's the index's,
/// the order of the loops and whether each source, in the order written, is looked up, as
/// chosen under the cut; the loops costed at the rows expected; and the budget.
pub(super) struct Way {
    pub(super) layout: usize,
    pub(super) index: String,
    pub(super) descending: bool,
    pub(super) picks: Vec<Option<OwnRead>>,
    pub(super) order: Vec<usize>,
    pub(super) looked_up: Vec<bool>,
    pub(super) costing: Costing,
    pub(super) budget: u64,
    /// How many of the keys the loops hold: every one, or the first of them (section 8).
    pub(super) held: usize,
    /// The links of its chain, each table after the first looked up in its index's order
    /// (section 7), in the order of the loops; none where the first table holds the keys.
    pub(super) chain: Vec<Link>,
}

/// A link of a chain of loops read in their keys' order (`docs/sql-ordered-reads-plan.md`,
/// section 7): the source at the next place of the loops, looked up through the index of
/// this name, read in its order, backwards where `descending`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Link {
    pub(super) source: usize,
    pub(super) index: String,
    pub(super) descending: bool,
}

/// The chain that carries the keys past the first table `t` of `joined`'s loops in `layout`,
/// read through `x`, which holds the first of `asked`'s keys as `holding` says
/// (`docs/sql-ordered-reads-plan.md`, section 7): while the keys held so far, with the
/// columns fixed before them, are a key of the rows of the last table read, the table at the
/// next place of the first segment's run, the first in the order written that may be placed
/// there, looked up through the first of its indexes in the schema's order that takes an
/// outer value, never makes a scan when it opens, and holds the next keys under the columns
/// its templates hold to one value for an outer row. `None` where the chain does not reach
/// every key.
fn chain_of(
    joined: Joined<'_>,
    layout: &Layout,
    (t, x): (usize, &crate::model::tables::Index),
    holding: order::Holding,
    asked: Asked<'_>,
) -> Option<Vec<Link>> {
    let Some(super::join::Segment::Run(run)) = layout.segments.first() else {
        return None;
    };
    let Source::Table(first, _) = &joined.sources[t] else {
        return None;
    };
    let mut placed = vec![t];
    let mut links = Vec::new();
    let mut held = holding.count;
    let mut last = (first, x.clone(), holding.columns);
    while held < asked.keys.len() {
        if !order::is_key(last.0, &last.1, last.2) {
            return None;
        }
        let mut found = None;
        for (i, &s) in run.iter().enumerate() {
            let crossed = layout.joined[s] == super::join::Joined::Cross
                && !run[..i].iter().all(|w| placed.contains(w));
            if placed.contains(&s) || crossed {
                continue;
            }
            let Source::Table(table, _) = &joined.sources[s] else {
                continue;
            };
            let start = joined.starts[s];
            let bounds: Vec<&Bound> = (joined.conjuncts.iter())
                .filter(|c| layout.inside(c.on).is_empty() && c.waits.is_empty())
                .filter(|c| c.reads.contains(&s))
                .filter(|c| c.reads.iter().all(|r| *r == s || placed.contains(r)))
                .map(|c| &c.bound)
                .collect();
            for ix in table.indexes() {
                if !can_open(ix, table.columns(), joined.collations) {
                    continue;
                }
                let values = joined.numbers.new_reads.values;
                let take = Some(ix.name());
                let Some(looked) =
                    index::look_up(table, start, joined.collations, &bounds, take, values)
                else {
                    continue;
                };
                if looked.index != ix.name()
                    || !looked.outer
                    || !index::never_scans(&looked.templates)
                {
                    continue;
                }
                let fixed = index::made_fixed(ix, table.columns(), &looked.templates);
                let rest = &asked.keys[held..];
                let h = order::held(ix, table.columns(), start, &fixed, rest, asked.facts);
                // A link that neither finishes the keys nor is a key of its table ends
                // the chain, so another index of the table may carry it further.
                let goes_on =
                    held + h.count == asked.keys.len() || order::is_key(table, ix, h.columns);
                if let (Some(descending), true) = (h.descending, h.count > 0 && goes_on) {
                    found = Some((s, table, ix.clone(), h, descending));
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        let (s, table, ix, h, descending) = found?;
        links.push(Link {
            source: s,
            index: ix.name().to_string(),
            descending,
        });
        held += h.count;
        placed.push(s);
        last = (table, ix, h.columns);
    }
    Some(links)
}

#[cfg(test)]
thread_local! {
    /// For the tests: the way of this place among those the keys allow, the last where there
    /// are fewer, taken with the margin off on this thread, in place of the first
    /// (`docs/sql-ordered-reads-plan.md`, section 17, `join_oracle`'s sixth check).
    pub(in crate::sql) static WAY: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The way of `ways` taken with the margin off: the first, or the one a test names.
fn forced(ways: usize) -> usize {
    #[cfg(test)]
    if let Some(k) = WAY.get() {
        return k.min(ways - 1);
    }
    let _ = ways;
    0
}

/// The loops read in their keys' order the chooser takes for a block `joined`, in `cx`,
/// among the layouts `laid` (the written one first), whose cheapest loops sorted cost `bar`
/// and give `given_rows` rows (sections 4 and 5): `None` where no way holds every key, or,
/// with the margin, none is cheaper within it. Where `loops` is given (an order a test
/// gives), only its first table is weighed first, and its order is kept. Where `same`, the
/// loops' one fallback is the same loops sorted (no second list: section 6), and a way is
/// weighed only within its heuristic. Not inlined: a block's read, under every level of
/// subqueries, calls it.
#[inline(never)]
pub(super) fn best<C: Connector>(
    cx: &Cx<'_, C>,
    joined: Joined<'_>,
    laid: &[Laid<'_>],
    asked: Asked<'_>,
    (bar, given_rows): (f64, f64),
    loops: Option<&[usize]>,
    same: bool,
) -> Result<Option<Way>, Error> {
    let choices = cx.choices;
    let margin = choices.in_order().margin;
    let mut ways: Vec<(f64, Rank, Way)> = Vec::new();
    for (li, at) in laid.iter().enumerate() {
        let base = problem(joined, at.layout, at.picks.to_vec());
        let firsts = match loops {
            Some(loops) => vec![loops[0]],
            None => base.firsts(),
        };
        for t in firsts {
            let Source::Table(table, _) = &joined.sources[t] else {
                continue;
            };
            if choices.scanned() {
                continue;
            }
            let start = joined.starts[t];
            let bounds: Vec<&Bound> = at.own[t]
                .iter()
                .map(|&i| &joined.conjuncts[i].bound)
                .collect();
            // A made read (section 9): its one index, its own, where its walk takes a
            // template that never drops out, so that it is never a scan (section 7), and the
            // index holds the keys under the columns its templates fix when it opens.
            if let Some(looked) = index::made_looked(table, start, joined.collations, &bounds) {
                let made = choices.in_order().made && index::never_scans(&looked.templates);
                let found = (table.indexes().enumerate()).find(|(_, ix)| ix.name() == looked.index);
                let (Some((x, ix)), true) = (found, made) else {
                    continue;
                };
                let fixed = index::made_fixed(ix, table.columns(), &looked.templates);
                let holding =
                    order::held(ix, table.columns(), start, &fixed, asked.keys, asked.facts);
                let (Some(descending), true) =
                    (holding.descending, holding.count == asked.keys.len())
                else {
                    continue;
                };
                let first = First::Made(&looked);
                let Some((cost, way)) = weighed(
                    cx,
                    joined,
                    at,
                    (li, t, first, descending),
                    asked,
                    (bar, given_rows),
                    (loops, &[], same),
                )?
                else {
                    continue;
                };
                ways.push((cost, (t, x, li, 0), way));
                continue;
            }
            let candidates = index::candidates(table, start, joined.collations, &bounds);
            for (x, ix) in table.indexes().enumerate() {
                if !can_open(ix, table.columns(), joined.collations) {
                    continue;
                }
                let fixed = (candidates.iter())
                    .find(|c| c.index == ix.name())
                    .map_or_else(Vec::new, index::Candidate::fixed);
                let holding =
                    order::held(ix, table.columns(), start, &fixed, asked.keys, asked.facts);
                let Some(descending) = holding.descending else {
                    continue;
                };
                // Past the keys the first table holds, a chain (section 7), where the loops'
                // order is the chooser's.
                if choices.in_order().chains
                    && loops.is_none()
                    && order::holds_first(holding, asked.keys)
                    && let Some(chain) = chain_of(joined, at.layout, (t, ix), holding, asked)
                    && let Some((cost, way)) = weighed(
                        cx,
                        joined,
                        at,
                        (li, t, First::Index(ix.name(), holding), descending),
                        asked,
                        (bar, given_rows),
                        (loops, &chain, same),
                    )?
                {
                    ways.push((cost, (t, x, li, 0), way));
                }
                let partial = choices.in_order().runs && order::holds_first(holding, asked.keys);
                if holding.count < asked.keys.len() && !partial {
                    continue;
                }
                let Some((cost, way)) = weighed(
                    cx,
                    joined,
                    at,
                    (li, t, First::Index(ix.name(), holding), descending),
                    asked,
                    (bar, given_rows),
                    (loops, &[], same),
                )?
                else {
                    continue;
                };
                ways.push((cost, (t, x, li, asked.keys.len() - way.held), way));
            }
        }
    }
    if ways.is_empty() {
        return Ok(None);
    }
    if !margin {
        ways.sort_by_key(|(_, rank, _)| *rank);
        let k = forced(ways.len());
        return Ok(Some(ways.swap_remove(k).2));
    }
    let best = (ways.into_iter())
        .filter(|(cost, ..)| cost.is_finite())
        .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    Ok(best.map(|(_, _, way)| way))
}

/// The problem of `joined`'s loops in `layout`, each source's read over its own conjuncts
/// `picks`.
fn problem<'a>(joined: Joined<'a>, layout: &'a Layout, picks: Vec<Option<OwnRead>>) -> Problem<'a> {
    Problem::new(
        joined.sources,
        joined.starts,
        layout,
        joined.conjuncts,
        joined.numbers,
        joined.collations,
        picks,
    )
}

/// A way's rank among ways of equal cost, and the order of the ways the margin off takes
/// (section 5): its first table, that table's index in the schema's order, its layout, and
/// the keys it does not hold (a chain, holding every key, before a read that holds the first).
type Rank = (usize, usize, usize, usize);

/// The first table's read of a way: through an index, a second pick of it, holding the keys
/// as `held` says (every one, or the first of them: section 8); or a made read, through its
/// own (section 9), holding every key.
#[derive(Clone, Copy)]
enum First<'a> {
    Index(&'a str, order::Holding),
    Made(&'a index::Looked),
}

/// The way of the layout `at` (its place `li`), first table `t` read as `first` says
/// backwards where `descending`, weighed (section 5): its pick, the rest of the loops ordered
/// and read under the cut, its cost at the rows expected and at `EXPECTED_TIMES` times them;
/// `None` where the margin is on and it is not cheaper than `bar`, or past it at the margin's
/// rows, or, where `same` (its one fallback the same loops sorted), past `SAME_LOOPS_TIMES`
/// bars read whole. Beside it, its cost at the rows expected. A made read's pick is the
/// rule's, as the problem costs it.
#[allow(clippy::too_many_arguments)]
fn weighed<C: Connector>(
    cx: &Cx<'_, C>,
    joined: Joined<'_>,
    at: &Laid<'_>,
    (li, t, first, descending): (usize, usize, First<'_>, bool),
    asked: Asked<'_>,
    (bar, given_rows): (f64, f64),
    (loops, chain, same): (Option<&[usize]>, &[Link], bool),
) -> Result<Option<(f64, Way)>, Error> {
    let choices: &Choices = cx.choices;
    let bounds: Vec<&Bound> = joined.conjuncts.iter().map(|c| &c.bound).collect();
    let families: Vec<Option<usize>> = joined.conjuncts.iter().map(|c| c.family).collect();
    let own = numbers::Own {
        conjuncts: &bounds,
        families: &families,
        own: at.own,
    };
    let mut picks = at.picks.to_vec();
    // The first step's searches: its ranges, a set's taken as as many as it holds, each a
    // search of its index.
    let holding = match first {
        First::Index(_, holding) => Some(holding),
        First::Made(_) => None,
    };
    let (index, ranges, columns) = match first {
        First::Index(index, _) => {
            let Some(pick) = numbers::ordering(
                cx.tx,
                choices,
                joined.sources,
                joined.starts,
                own,
                joined.numbers,
                joined.collations,
                (t, index),
            )?
            else {
                return Ok(None);
            };
            let shape = (pick.ranges as f64, pick.columns);
            picks[t] = Some(pick);
            (index, shape.0, shape.1)
        }
        First::Made(looked) => {
            let mut ranges = looked.ranges as f64;
            if let Some((_, size)) = super::estimate::set_of(&looked.templates) {
                ranges *= size;
            }
            (looked.index.as_str(), ranges, looked.columns)
        }
    };
    let mut problem = problem(joined, at.layout, picks.clone());
    for link in chain {
        problem.chain(link.source, &link.index, choices.in_order().out_of_order);
    }
    let first = problem.first(t);
    let held = first.gathered;
    let guess = problem.guess();
    let length = guess.length(t);
    let searches = ranges * guess.search(t, index, columns);
    let by_id = choose::by_id(guess.tuning(), length);
    // The rows expected (section 5): the window's end over the joined rows a row of the
    // first table makes, at least one and no more than it holds; all it holds where the join
    // gives none; none where it holds none.
    let expected = if held <= 0.0 {
        0.0
    } else if given_rows <= 0.0 {
        held
    } else {
        (asked.end * held / given_rows).max(1.0).min(held)
    };
    // Where the index holds only the first keys (section 8): one run more, the rows of the
    // first table a value of the columns held, and whether that number was read.
    let held_keys = match chain.is_empty() {
        true => holding.map_or(asked.keys.len(), |h| h.count),
        false => asked.keys.len(),
    };
    let (expected, run_read) = match (holding, &joined.sources[t]) {
        (Some(h), Source::Table(table, _)) if h.count < asked.keys.len() && chain.is_empty() => {
            let ix = (table.indexes())
                .find(|ix| ix.name() == index)
                .expect("the way's index is the table's");
            let (run, read) = order::run_length(table, ix, h.columns, guess.statistic(t), length);
            ((expected + run).min(held), read)
        }
        _ => (expected, true),
    };
    let cut = |r: f64| {
        let scale = if held > 0.0 { r / held } else { 0.0 };
        Cut {
            first: (searches + by_id * r + choose::slots(guess.tuning(), r) + scale * first.filter)
                .min(MOST),
            read: r,
            scale,
        }
    };
    let prefix: Vec<usize> = std::iter::once(t)
        .chain(chain.iter().map(|link| link.source))
        .collect();
    let order = match loops {
        Some(loops) => loops.to_vec(),
        None => problem.order_from(&prefix, cut(expected).scale),
    };
    let costing = problem.costed_cut(&order, None, Some(cut(expected)));
    let mut looked_up = vec![false; joined.sources.len()];
    for (&w, (_, step)) in order.iter().zip(&costing.steps) {
        looked_up[w] = step.lookup;
    }
    let times = order::expected_times();
    let in_order = choices.in_order();
    if in_order.margin {
        let most = (times * expected).min(held);
        let at_most = problem.costed_cut(&order, Some(&looked_up), Some(cut(most)));
        // A run's length guessed: the wider margin, with the heuristic (section 8).
        let margin = match run_read {
            true => bar,
            false if in_order.guesses => order::ON_A_GUESS * bar,
            false => return Ok(None),
        };
        if !(costing.cost < bar && at_most.cost <= margin) {
            return Ok(None);
        }
    }
    let cost = costing.cost;
    let budget = (times * expected).ceil().max(1.0).min(u64::MAX as f64) as u64;
    let way = Way {
        layout: li,
        index: index.to_string(),
        descending,
        picks,
        order,
        looked_up,
        costing,
        budget,
        held: held_keys,
        chain: chain.to_vec(),
    };
    // The same loops sorted, each chain's lookup read with its ids sorted (section 7), as
    // `join::ordered_loops` makes them: each way weighed by the heuristic, so that one past
    // it does not hide another within it (the review's).
    if in_order.margin && same {
        let mut sorted = self::problem(joined, at.layout, way.picks.clone());
        for link in chain {
            sorted.chain(link.source, &link.index, false);
        }
        if !same_loops_within(&sorted, &way, bar) {
            return Ok(None);
        }
    }
    Ok(Some((cost, way)))
}

/// Whether the same loops as `way`'s, `problem` its, read to their end with each table
/// held or looked up as it was chosen under the cut, cost no more than `SAME_LOOPS_TIMES`
/// times `bar` (`docs/sql-ordered-reads-plan.md`, section 6, the second fallback's
/// heuristic).
pub(super) fn same_loops_within(problem: &Problem<'_>, way: &Way, bar: f64) -> bool {
    let whole = problem.costed_as(&way.order, Some(&way.looked_up));
    whole.cost <= SAME_LOOPS_TIMES * bar
}
