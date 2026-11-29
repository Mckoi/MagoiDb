//! The numbers a plan is made with (`docs/sql-estimate-plan.md`, section 3): the one place
//! the planner reads a number of the data. The gather reads a block's numbers into a
//! [`Numbers`]; the estimate is a function of the sources, the conjuncts, the numbers and
//! the constants, and reads nothing itself, so that a test can call it with any numbers.
//!
//! The numbers are the sources' lengths, read by [`gather`], and the counts of ranges of
//! constants of a table's candidates, read by [`picks`], which picks each table's read over
//! its own conjuncts with them (`docs/sql-counts-plan.md`, sections 4 to 6). The plan after
//! these puts statistics here (`docs/sql-statistics-plan.md`).

use super::choose::{self, COUNTED_RANGES, COUNTED_ROWS, Guess, UNCOUNTED_ROWS};
use super::{Choices, Counts, Node, Pick, Range, Source, estimate, index};
use crate::magoi::Connector;
use crate::model::tables::{Collations, Table, Tx};
use crate::sql::exec::note;
use crate::sql::expr::Bound;
use crate::sql::{Error, names};

/// What a block's plan is made with: each source's length, in the order written.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Numbers {
    pub(in crate::sql) lengths: Vec<u64>,
}

/// The numbers of `sources`, read in `tx`: each one's length, as `Tx::index_len` of the
/// first index the handle can open, since every row of a table is in each of its indexes;
/// [`UNCOUNTED_ROWS`] for a table with none; the rows its module makes for a system table;
/// a subquery in `FROM`'s the rows its estimate gives, rounded up
/// (`docs/sql-estimate-plan.md`, section 6). No row is read. A loop over the sources, not
/// inlined: it sits under every level of subqueries.
#[inline(never)]
pub(in crate::sql) fn gather<C: Connector>(
    tx: &Tx<C>,
    sources: &[Source],
) -> Result<Numbers, Error> {
    let collations = tx.db().collations();
    let mut lengths = Vec::with_capacity(sources.len());
    for source in sources {
        lengths.push(match source {
            Source::Table(table, _) => {
                let first =
                    (table.indexes()).find(|ix| index::can_open(ix, table.columns(), collations));
                match first {
                    Some(ix) => {
                        note::length();
                        tx.index_len(table, ix.name())?
                    }
                    None => UNCOUNTED_ROWS,
                }
            }
            Source::System(system, _) => {
                let schemas = names::schemas(tx, system.reads_schemas())?;
                system.rows(&schemas).len() as u64
            }
            Source::Derived(derived) => match estimate::of(&derived.node) {
                e if e.is_none() => derived_length(&derived.node),
                e => e.rows.ceil() as u64,
            },
        });
    }
    Ok(Numbers { lengths })
}

/// The length of a subquery in `FROM` whose plan holds no estimate, the reference's
/// (`docs/sql-subqueries-plan.md`, section 10 and assumption 17): 1 for an aggregate query
/// with no `GROUP BY`, else
/// [`UNCOUNTED_ROWS`] or its `LIMIT`'s count if that is less; for a compound
/// (`docs/sql-union-plan.md`, assumption 9), the sum of its arms' lengths, saturating,
/// or its `LIMIT`'s count if that is less. Nothing is read.
fn derived_length(node: &Node) -> u64 {
    let (window, group) = match node {
        Node::Query { window, group, .. } | Node::Join { window, group, .. } => (window, group),
        Node::Union(union) => {
            let arms = (union.arms.iter())
                .fold(0, |sum: u64, arm| sum.saturating_add(derived_length(arm)));
            return union.window.map_or(arms, |w| w.count.min(arms));
        }
        _ => unreachable!("a subquery plans as a query"),
    };
    if group.as_ref().is_some_and(|g| g.keys.is_empty()) {
        return 1;
    }
    window.map_or(UNCOUNTED_ROWS, |w| w.count.min(UNCOUNTED_ROWS))
}

/// A table's read over its own conjuncts as the gather picked it
/// (`docs/sql-counts-plan.md`, sections 5 and 6), which the estimate and the plan both
/// take: the index; the places, among the conjuncts the gather was given, of those its
/// ranges answer, and for each the points it holds its column to (`None` for a bound);
/// how many ranges it reads; whether each holds one row at most (a unique index with a
/// point on every column); and the rows its ranges hold where they were counted.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct OwnRead {
    pub(in crate::sql) index: String,
    pub(in crate::sql) answered: Vec<usize>,
    pub(in crate::sql) points: Vec<Option<usize>>,
    pub(in crate::sql) ranges: usize,
    pub(in crate::sql) unique: bool,
    pub(in crate::sql) count: Option<f64>,
}

/// What the gather picks a block's reads over: its conjuncts, each one's family (the
/// place of the written condition of constants it is or copies), and each source's own
/// conjuncts, places among them (`docs/sql-counts-plan.md`, section 6).
pub(in crate::sql) struct Own<'a> {
    pub(in crate::sql) conjuncts: &'a [&'a Bound],
    pub(in crate::sql) families: &'a [Option<usize>],
    pub(in crate::sql) own: &'a [Vec<usize>],
}

/// Each source's read over its own conjuncts, picked (`docs/sql-counts-plan.md`, sections
/// 4 to 6), in `tx`: for a table of the partition whose own conjuncts some index takes
/// with constants alone, its candidates (`index::candidates`), each range of those that
/// may pay counted (`Tx::index_count`, where `choices` count the table: section 4's
/// rules), and the pick: of least cost where the table is counted and the choices pick by
/// cost, the first of equal costs; else the rule's, or the one the choices give. `None`
/// for any other source, and for a made read, whose index the rule picks. A loop over the
/// sources, not inlined: it sits under every level of subqueries.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(in crate::sql) fn picks<C: Connector>(
    tx: &Tx<C>,
    choices: &Choices,
    sources: &[Source],
    starts: &[usize],
    own: Own<'_>,
    lengths: &[u64],
    collations: &Collations,
) -> Result<Vec<Option<OwnRead>>, Error> {
    let guess = Guess::new(sources, starts, lengths, collations);
    let mut picks = Vec::with_capacity(sources.len());
    for (s, source) in sources.iter().enumerate() {
        let Source::Table(table, _) = source else {
            picks.push(None);
            continue;
        };
        let list: Vec<&Bound> = own.own[s].iter().map(|&i| own.conjuncts[i]).collect();
        let candidates = index::candidates(table, starts[s], collations, &list);
        if candidates.is_empty() {
            picks.push(None);
            continue;
        }
        let families: Vec<Option<usize>> = own.own[s].iter().map(|&i| own.families[i]).collect();
        let at = Among {
            table,
            start: starts[s],
            list: &list,
            families: &families,
            candidates: &candidates,
        };
        let (mut read, _) = pick(tx, choices, at, lengths[s], &guess, s, collations)?;
        read.answered = read.answered.iter().map(|&a| own.own[s][a]).collect();
        picks.push(Some(read));
    }
    Ok(picks)
}

/// What one table's read is picked among: the table, where its columns start in the row
/// the conjuncts read, its own conjuncts and each one's family, and its candidates over
/// them, best first by the rule.
pub(in crate::sql) struct Among<'a> {
    pub(in crate::sql) table: &'a Table,
    pub(in crate::sql) start: usize,
    pub(in crate::sql) list: &'a [&'a Bound],
    pub(in crate::sql) families: &'a [Option<usize>],
    pub(in crate::sql) candidates: &'a [index::Candidate],
}

/// The read of one table picked among its candidates (`docs/sql-counts-plan.md`, sections 4
/// and 6), it the source at `s` of `guess` and `length` rows long, in `tx`: each range of
/// the candidates a choice needs counted where `choices` count the table and rules 3 and 4
/// let them; of least cost where the table is counted, the choices pick by cost and there
/// are two candidates or more (the read's cost and its filter's conjuncts' runs for the
/// rows it gathers, a count's or the guess's), the first of equal costs; else the rule's,
/// or the one the choices give. The places it answers are among `among.list`; beside it,
/// each candidate's count, where it was counted.
pub(in crate::sql) fn pick<C: Connector>(
    tx: &Tx<C>,
    choices: &Choices,
    among: Among<'_>,
    length: u64,
    guess: &Guess<'_>,
    s: usize,
    collations: &Collations,
) -> Result<(OwnRead, Vec<Option<f64>>), Error> {
    let Among {
        table,
        start,
        list,
        families,
        candidates,
    } = among;
    let counted = match choices.counted() {
        Counts::Never => false,
        Counts::Always => true,
        Counts::Chosen => length >= COUNTED_ROWS,
    };
    let by_cost = counted && choices.picking() == Pick::Chosen && candidates.len() > 1;
    let wanted: Vec<usize> = match choices.picking() {
        Pick::Chosen if by_cost => (0..candidates.len()).collect(),
        Pick::Nth(k) => vec![k.min(candidates.len() - 1)],
        _ => vec![0],
    };
    let length = guess.length(s);
    let shares: Vec<f64> = list.iter().map(|b| guess.share(b)).collect();
    let costs: Vec<f64> = list.iter().map(|b| estimate::conjunct_cost(b)).collect();
    // Of the candidates wanted, each one's count where it may pay (rules 3 and 4), and what
    // it costs: its read and its filter's conjuncts for the rows it gathers.
    let mut best: Option<(f64, usize, Option<f64>)> = None;
    let mut counts = vec![None; candidates.len()];
    for &k in &wanted {
        let candidate = &candidates[k];
        let count = match counted && !candidate.unique && candidate.ranges.len() <= COUNTED_RANGES {
            true => Some(count_of(tx, table, &candidate.index, &candidate.ranges)? as f64),
            false => None,
        };
        counts[k] = count;
        if !by_cost {
            best = Some((0.0, k, count));
            break;
        }
        let answered = &candidate.walk.answered;
        let rows = match count {
            Some(count) => count.min(length),
            None => {
                let weight = estimate::weighed(&shares, families, answered);
                let ranges = candidate.ranges.len() as f64;
                choose::gathered(length, weight, ranges, candidate.unique)
            }
        };
        let filter: Vec<usize> = (0..list.len()).filter(|i| !answered.contains(i)).collect();
        let filtering = estimate::evaluated(&filter, &costs, rows, |before| {
            estimate::weighed(&shares, families, before)
        });
        let ranges = Some(candidate.ranges.len() as f64);
        let cost = choose::read_cost(length, ranges, rows) + filtering;
        if best.is_none_or(|(b, ..)| cost < b) {
            best = Some((cost, k, count));
        }
    }
    let (_, k, count) = best.expect("a candidate is wanted");
    let candidate = &candidates[k];
    let read = OwnRead {
        index: candidate.index.clone(),
        answered: candidate.walk.answered.clone(),
        points: index::answered_points(table, start, collations, list, candidate),
        ranges: candidate.ranges.len(),
        unique: candidate.unique,
        count,
    };
    Ok((read, counts))
}

/// How many rows of `index` of `table` the ranges `ranges` hold, in `tx`: the sum of each
/// one's count, since the ranges of one walk never overlap (section 4, rule 6).
fn count_of<C: Connector>(
    tx: &Tx<C>,
    table: &Table,
    index: &str,
    ranges: &[Range],
) -> Result<u64, Error> {
    let mut count = 0u64;
    for range in ranges {
        note::counted();
        let from = range.from.as_ref().map(Vec::as_slice);
        let to = range.to.as_ref().map(Vec::as_slice);
        count = count.saturating_add(tx.index_count(table, index, from, to)?);
    }
    Ok(count)
}
