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
//! Every rule is a loop over lists of its own, and calls nothing that recurses over an
//! expression (section 13).

use sqlparse::ast::LogicalOp;

use super::choose::{self, Guess};
use super::estimate::{self, Gathered, Read, Word};
use super::index::{self, Picked, Reach};
use super::join::{Conjunct, Layout, Segment, and};
use super::{
    Access, Analysed, Counts, Cx, Group, Ids, Key, Pick, Range, Source, Window, numbers, order,
};
use crate::magoi::Connector;
use crate::model::tables::Table;
use crate::sql::Error;
use crate::sql::exec::note::{self, Rule};
use crate::sql::expr::{Bound, By, CompareOp};

/// How the rows of one source, `source`, are read in `cx`, its `WHERE`'s conjuncts (and a
/// `HAVING`'s that moved) rewritten where the choices say (section 3): through an index of
/// `table`, a table of the partition, or by a scan where it is `None` (a system table, a
/// subquery in `FROM`, or the reference), the inferred conditions then dropped. The index
/// is the read by cost where the table is counted (`docs/sql-counts-plan.md`, section 6),
/// else the rule's; and for a plain query's `tail`, its sort keys and its window, the
/// cheaper of that read sorted and a read in an index's order that stops when the window is
/// full (section 7). Not inlined, so that the frames of the planners that call it, which
/// sit under every level of subqueries, do not hold the list.
///
/// Where its block is estimated, `numbers` are the source's guess and length, and the
/// pick's `read` is the read as the estimate has it (`docs/sql-estimate-plan.md`, sections
/// 4 and 5): the rows its ranges gather (their count where they were counted, the length
/// for a scan, the rows an ordered read is expected to read), those its filter keeps, by
/// the shares of the conjuncts the read answers and of those it leaves, a condition and
/// its copies counted once, and its cost: the read's, and for each conjunct of the filter
/// that holds a correlated subquery a run of it for each row that reaches it (section 7).
#[inline(never)]
pub(super) fn picked<C: Connector>(
    cx: &Cx<'_, C>,
    table: Option<&Table>,
    source: &Source,
    filter: Option<Bound>,
    numbers: Option<(&Guess<'_>, &[u64])>,
    tail: Option<(&[Key], Window)>,
) -> Result<Picked, Error> {
    let collations = cx.tx.db().collations();
    let guess = numbers.map(|(guess, _)| guess);
    let Some(filter) = filter else {
        let mut picked = Picked::scan(None);
        if let Some(guess) = guess {
            picked.read = estimated(guess, (&[], &[], &[]), &picked, 0, None);
        }
        return Ok(picked);
    };
    let mut conjuncts = index::conjuncts(filter);
    let (written, families) = rewritten(&mut conjuncts, cx.choices.rewrites());
    let (shares, costs): (Vec<f64>, Vec<f64>) = match guess {
        Some(guess) => (conjuncts.iter())
            .map(|c| (guess.share(c), estimate::conjunct_cost(c)))
            .unzip(),
        None => (Vec::new(), Vec::new()),
    };
    #[cfg(test)]
    let inferred = conjuncts[written..].to_vec();
    let mut fallback = None;
    let take = match table {
        Some(table) => {
            let of = Of {
                conjuncts: &conjuncts,
                written,
                families: &families,
            };
            let (take, then) = by_cost(cx, table, source, of, numbers, tail)?;
            fallback = then;
            take
        }
        None => Take::Rule,
    };
    // The fallback's ranges and filter: its candidate's walk over the same conjuncts, made
    // before they go to the pick.
    let then = match (table, fallback) {
        (Some(table), Some((budget, index))) => {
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
            };
            Some(Box::new(then))
        }
        _ => None,
    };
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
    Ok(picked)
}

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
    /// read sorted.
    InOrder { budget: u64, fallback: usize },
}

/// A block's conjuncts as its read is picked over them: the first `written` of them
/// written, the inferred after, and each one's family.
#[derive(Clone, Copy)]
struct Of<'a> {
    conjuncts: &'a [Bound],
    written: usize,
    families: &'a [Option<usize>],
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
fn by_cost<C: Connector>(
    cx: &Cx<'_, C>,
    table: &Table,
    source: &Source,
    of: Of<'_>,
    numbers: Option<(&Guess<'_>, &[u64])>,
    tail: Option<(&[Key], Window)>,
) -> Result<(Take, Option<(u64, String)>), Error> {
    let (tx, choices) = (cx.tx, cx.choices);
    let collations = tx.db().collations();
    let columns = table.columns();
    let list: Vec<&Bound> = of.conjuncts.iter().collect();
    let candidates = index::candidates(table, 0, collations, &list);
    if candidates.is_empty() {
        return Ok((Take::Rule, None));
    }
    // Section 7's reads in an index's order: each candidate whose index holds the keys
    // under the columns its ranges fix, and each index that holds them read whole.
    let index_of = |name: &str| (table.indexes()).find(|ix| ix.name() == name);
    let (wholes, holding): (Vec<String>, Vec<bool>) = match tail {
        Some((keys, _)) => (
            (table.indexes())
                .filter(|ix| index::can_open(ix, columns, collations))
                .filter(|ix| order::holds(ix, columns, &[], keys))
                .map(|ix| ix.name().to_string())
                .collect(),
            (candidates.iter())
                .map(|c| {
                    index_of(&c.index).is_some_and(|ix| order::holds(ix, columns, &c.fixed(), keys))
                })
                .collect(),
        ),
        None => (Vec::new(), vec![false; candidates.len()]),
    };
    let ordered = !wholes.is_empty() || holding.contains(&true);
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
    let holders = holding.iter().filter(|&&h| h).count();
    let weighable = reads + if margined { holders } else { 0 };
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
    };
    let (read, counts, numbered) =
        numbers::pick(tx, choices, among, lengths[0], guess, 0, collations)?;
    // Weighed where the table is picked by cost (`numbers::counting`, the one place that
    // is decided: `docs/sql-heuristics-plan.md`, section 5).
    let weighed = numbered && picking == Pick::Chosen;
    let forced_whole = nth.filter(|&k| k >= candidates.len());
    let Some((_, window)) = tail.filter(|_| ordered && (weighed || forced_whole.is_some())) else {
        let take = Take::Candidate(read.index, read.count, None, Weighed::Held);
        return Ok((take, None));
    };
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
        search * ranges + by_id * rows + filtering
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
            },
        };
        if best.as_ref().is_none_or(|(b, _)| read.cost < *b) {
            best = Some((read.cost, Take::Whole(name.clone(), read, weighing)));
        }
    }
    let take = best.expect("a candidate").1;
    let then = match &take {
        Take::Candidate(.., Weighed::InOrder { budget, fallback })
        | Take::Whole(.., Weighed::InOrder { budget, fallback }) => {
            Some((*budget, candidates[*fallback].index.clone()))
        }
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
    // The filter: the conjuncts written that the read leaves, in the order written.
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
/// copies, where a copy was made (section 9).
fn rewritten(conjuncts: &mut Vec<Bound>, rewrites: bool) -> (usize, Vec<Option<usize>>) {
    if !rewrites {
        return (conjuncts.len(), vec![None; conjuncts.len()]);
    }
    for conjunct in std::mem::take(conjuncts) {
        conjuncts.extend(factored(conjunct, true).into_iter().map(one_column));
    }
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
/// Not inlined, as [`picked`] is not.
#[inline(never)]
pub(super) fn joined(
    conjuncts: &mut Vec<Conjunct>,
    layout: &Layout,
    starts: &[usize],
    rewrites: bool,
    lend: bool,
) {
    if !rewrites {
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
/// row, and evaluates as it did, from the left to the first that is equal. Else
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
                    (*c, *span, list.clone())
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
        list,
        negated: false,
        span,
    }
}
