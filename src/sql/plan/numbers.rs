//! The numbers a plan is made with (`docs/sql-estimate-plan.md`, section 3): the one place
//! the planner reads a number of the data. The gather reads a block's numbers into a
//! [`Numbers`]; the estimate is a function of the sources, the conjuncts, the numbers and
//! the constants, and reads nothing itself, so that a test can call it with any numbers.
//!
//! The numbers are the sources' lengths, read by [`gather`], and the counts of ranges of
//! constants of a table's candidates, read by [`picks`], which picks each table's read over
//! its own conjuncts with them (`docs/sql-counts-plan.md`, sections 4 to 6). The plan after
//! these puts statistics here (`docs/sql-statistics-plan.md`, section 8): each table's,
//! read beside its length where the choices say, and kept in the [`Numbers`].

use std::collections::BTreeSet;

use super::choose::{self, COUNTED_RANGES, COUNTED_ROWS, Guess, UNCOUNTED_ROWS};
use super::estimate::{Gathered, Read, Word};
use super::{
    Access, Analysed, Choices, Counts, Cx, NewReads, Node, Pick, Range, Source, Tuning, estimate,
    index,
};
use crate::engine::Connector;
use crate::model::tables::{Collations, Statistics, Table, Tx};
use crate::sql::exec::note;
use crate::sql::expr::Bound;
use crate::sql::{Error, names};

/// What a block's plan is made with: each source's length, and each one's statistics
/// (`None` for a source not analysed, or none read), in the order written; and which of
/// the heuristics plan's sections price its reads (`docs/sql-heuristics-plan.md`, section
/// 13), as the choices say.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Numbers {
    pub(in crate::sql) lengths: Vec<u64>,
    pub(in crate::sql) statistics: Vec<Option<Statistics>>,
    pub(in crate::sql) tuning: Tuning,
    /// Which of the new-reads plan's reads and heuristics the estimate weighs
    /// (`docs/sql-new-reads-plan.md`, section 17), as the choices say.
    pub(in crate::sql) new_reads: NewReads,
    /// The bytes a held row of each source is priced at: `ROW_BYTES`, but where a join
    /// names some of a table's columns alone (`docs/sql-new-reads-plan.md`, section 13).
    pub(in crate::sql) row_bytes: Vec<f64>,
}

impl Numbers {
    /// Lengths with no statistics: what a join that reads no length is planned with.
    pub(in crate::sql) fn unread(sources: usize, tuning: Tuning, new_reads: NewReads) -> Self {
        Self {
            lengths: vec![0; sources],
            statistics: vec![None; sources],
            tuning,
            new_reads,
            row_bytes: vec![choose::ROW_BYTES as f64; sources],
        }
    }
}

/// The numbers of `sources` in `cx`: their statistics as [`Cx::analysed`] says (each
/// table's `Tx::statistics`, `note::statistic()` a read, where they are read), then their
/// lengths, a test's where it gives them, else each one's as `Tx::index_len` of the first
/// index the handle can open, since every row of a table is in each of its indexes; for a
/// table with none, the rows its statistics hold, else [`UNCOUNTED_ROWS`]; the rows its
/// module makes for a system table; a subquery in `FROM`'s the rows its estimate gives,
/// rounded up (`docs/sql-estimate-plan.md`, section 6). No row is read. A loop over the
/// sources, not inlined: it sits under every level of subqueries.
pub(in crate::sql) fn gather<C: Connector>(
    cx: &Cx<'_, C>,
    sources: &[Source],
) -> Result<Numbers, Error> {
    gather_with(
        cx.tx,
        sources,
        cx.analysed(),
        cx.lengths(),
        cx.choices.tuned(),
        cx.choices.new_reads(),
    )
}

/// [`gather`] in `tx` with the choices of a statement no test planned: each table's
/// statistics read, each length read. For the tests.
#[cfg(test)]
pub(in crate::sql) fn gather_tx<C: Connector>(
    tx: &Tx<C>,
    sources: &[Source],
) -> Result<Numbers, Error> {
    gather_with(
        tx,
        sources,
        Analysed::Read,
        None,
        Tuning::ALL,
        NewReads::ALL,
    )
}

/// [`gather`], the statistics as `analysed` says, the lengths `given` where a test gives
/// them, and the reads priced by `tuning` and weighed by `new_reads`.
#[inline(never)]
fn gather_with<C: Connector>(
    tx: &Tx<C>,
    sources: &[Source],
    analysed: Analysed,
    given: Option<&[u64]>,
    tuning: Tuning,
    new_reads: NewReads,
) -> Result<Numbers, Error> {
    let statistics = match analysed {
        Analysed::Ignored => vec![None; sources.len()],
        Analysed::Given(given) => (0..sources.len())
            .map(|s| given.get(s).cloned().flatten())
            .collect(),
        Analysed::Read => {
            let mut read = Vec::with_capacity(sources.len());
            for source in sources {
                read.push(match source {
                    Source::Table(table, _) => {
                        note::statistic();
                        tx.statistics(table)?
                    }
                    Source::System(..) | Source::Derived(_) => None,
                });
            }
            read
        }
    };
    if let Some(given) = given
        && given.len() >= sources.len()
    {
        return Ok(Numbers {
            lengths: given.to_vec(),
            statistics,
            tuning,
            new_reads,
            row_bytes: vec![choose::ROW_BYTES as f64; sources.len()],
        });
    }
    let collations = tx.db().collations();
    let mut lengths = Vec::with_capacity(sources.len());
    for (s, (source, analysed)) in sources.iter().zip(&statistics).enumerate() {
        // A set made of a subquery is a source no test names
        // (`docs/sql-subquery-joins-plan.md`, assumption 18): its length is its own.
        if let Some(&length) = given.and_then(|given| given.get(s)) {
            lengths.push(length);
            continue;
        }
        lengths.push(match source {
            Source::Table(table, _) => {
                let first =
                    (table.indexes()).find(|ix| index::can_open(ix, table.columns(), collations));
                match (first, analysed) {
                    (Some(ix), _) => {
                        note::length();
                        tx.index_len(table, ix.name())?
                    }
                    (None, Some(analysed)) => analysed.rows(),
                    (None, None) => UNCOUNTED_ROWS,
                }
            }
            Source::System(system, _) => {
                let schemas = names::schemas(tx, *system)?;
                system.rows(&schemas).len() as u64
            }
            Source::Derived(derived) => match estimate::of(&derived.node) {
                e if e.is_none() => derived_length(&derived.node),
                e => e.rows.ceil() as u64,
            },
        });
    }
    Ok(Numbers {
        row_bytes: vec![choose::ROW_BYTES as f64; lengths.len()],
        lengths,
        statistics,
        tuning,
        new_reads,
    })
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
/// point on every column); and the rows its ranges hold where they were counted. Where a read
/// of several indexes or one past an index's first column is taken in its place
/// (`docs/sql-new-reads-plan.md`, sections 11 and 12), `instead` holds it, and the rest is the
/// read of one index it was weighed against, or, where no one index takes anything, the index
/// of its first part or the one it skips along.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct OwnRead {
    pub(in crate::sql) index: String,
    pub(in crate::sql) answered: Vec<usize>,
    pub(in crate::sql) points: Vec<Option<usize>>,
    pub(in crate::sql) ranges: usize,
    /// The columns of the key its searches compare (`docs/sql-heuristics-plan.md`,
    /// section 5).
    pub(in crate::sql) columns: usize,
    pub(in crate::sql) unique: bool,
    pub(in crate::sql) count: Option<f64>,
    /// What its ranges hold to points, its places among the conjuncts given, where
    /// statistics can give its rows (`docs/sql-statistics-plan.md`, section 8).
    pub(in crate::sql) pointed: Option<index::Pointed>,
    pub(in crate::sql) instead: Option<Box<Instead>>,
}

/// A read of several indexes, or of one past its first column, taken for a table's own
/// conjuncts (`docs/sql-new-reads-plan.md`, sections 11 and 12): its access, the places among the conjuncts the gather was given of those its
/// parts answer, the rows it reads, what reading them costs, its filter aside, and where its
/// rows come from.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::sql) struct Instead {
    pub(in crate::sql) access: Access,
    pub(in crate::sql) answered: Vec<usize>,
    pub(in crate::sql) rows: f64,
    pub(in crate::sql) cost: f64,
    pub(in crate::sql) word: Word,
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
    numbers: &Numbers,
    collations: &Collations,
) -> Result<Vec<Option<OwnRead>>, Error> {
    let lengths = &numbers.lengths;
    let guess = Guess::new(
        sources,
        starts,
        lengths,
        &numbers.statistics,
        collations,
        numbers.tuning,
    );
    let mut picks = Vec::with_capacity(sources.len());
    for (s, source) in sources.iter().enumerate() {
        let Source::Table(table, _) = source else {
            picks.push(None);
            continue;
        };
        let list: Vec<&Bound> = own.own[s].iter().map(|&i| own.conjuncts[i]).collect();
        let candidates = index::candidates(table, starts[s], collations, &list);
        let families: Vec<Option<usize>> = own.own[s].iter().map(|&i| own.families[i]).collect();
        // Several indexes, or one past its first column (`docs/sql-new-reads-plan.md`,
        // sections 11 and 12), weighed against the read of one index picked, its cost as the
        // pick has it, or, where none takes anything, the scan.
        let merged = |single: Option<&OwnRead>, counts: &[Option<f64>]| {
            let weigh = |guess: &Guess<'_>, c: Option<&index::Candidate>| match c {
                Some(c) => {
                    let count = single.and_then(|r| r.count.filter(|_| r.index == c.index));
                    let (rows, cost) = own_cost(guess, s, (&list, &families), c, count);
                    Read::sound(
                        Gathered {
                            rows,
                            word: Word::Guessed,
                        },
                        rows,
                        cost,
                    )
                }
                // The scan and its filter, every own conjunct for its rows, as `own_cost` prices
                // a candidate with the filter it leaves and `conditions::picked` the scan.
                None => {
                    let length = guess.length(s);
                    let shares: Vec<f64> = list.iter().map(|b| guess.share(b)).collect();
                    let costs: Vec<f64> = list.iter().map(|b| estimate::conjunct_cost(b)).collect();
                    let all: Vec<usize> = (0..list.len()).collect();
                    let filtering = estimate::evaluated(&all, &costs, length, |before| {
                        estimate::weighed(&shares, &families, before)
                    });
                    let scan = choose::read_cost(guess.tuning(), length, None, length, 0.0);
                    let word = Word::Guessed;
                    Read::sound(Gathered { rows: length, word }, length, scan + filtering)
                }
            };
            let of = (&list[..], list.len(), &families[..]);
            let index = single.map(|r| r.index.as_str());
            let at = (table, s, starts[s]);
            let chosen = super::merged::read(
                (tx, choices),
                at,
                None,
                of,
                index,
                false,
                (Some(&guess), counts),
                weigh,
            )?;
            Ok::<_, Error>(chosen.map(|chosen| {
                Box::new(Instead {
                    access: chosen.access,
                    answered: chosen.answered.iter().map(|&a| own.own[s][a]).collect(),
                    rows: chosen.read.gathered.rows,
                    cost: chosen.reading,
                    word: chosen.read.gathered.word,
                })
            }))
        };
        if candidates.is_empty() {
            let read = merged(None, &[])?.map(|merged| {
                let (index, ranges) = match &merged.access {
                    Access::Merged(m) => (
                        m.parts[0].index.clone(),
                        m.parts.iter().map(|p| p.ranges.len()).sum(),
                    ),
                    Access::Skipped(k) => (k.index.clone(), k.ranges.len()),
                    _ => unreachable!("a read in place of one index"),
                };
                OwnRead {
                    index,
                    answered: Vec::new(),
                    points: Vec::new(),
                    ranges,
                    columns: 0,
                    unique: false,
                    count: None,
                    pointed: None,
                    instead: Some(merged),
                }
            });
            picks.push(read);
            continue;
        }
        let at = Among {
            table,
            start: starts[s],
            list: &list,
            families: &families,
            candidates: &candidates,
            keep: true,
            outside: None,
        };
        let (mut read, counts, _) = pick(tx, choices, at, lengths[s], &guess, s, collations)?;
        read.instead = merged(Some(&read), &counts)?;
        read.answered = read.answered.iter().map(|&a| own.own[s][a]).collect();
        if let Some(pointed) = &mut read.pointed {
            pointed.answered = pointed.answered.iter().map(|&a| own.own[s][a]).collect();
        }
        picks.push(Some(read));
    }
    Ok(picks)
}

/// The rows the ranges of `candidate`, a read of the source at `s` of `guess` over `list`,
/// whose conjuncts' families are given, gather, and what reading them costs with the filter
/// it leaves, as [`pick`] costs a candidate: its `count` where it was counted, else its
/// statistics', else the guess's (`docs/sql-new-reads-plan.md`, section 11).
fn own_cost(
    guess: &Guess<'_>,
    s: usize,
    (list, families): (&[&Bound], &[Option<usize>]),
    candidate: &index::Candidate,
    count: Option<f64>,
) -> (f64, f64) {
    let length = guess.length(s);
    let shares: Vec<f64> = list.iter().map(|b| guess.share(b)).collect();
    let costs: Vec<f64> = list.iter().map(|b| estimate::conjunct_cost(b)).collect();
    let answered = &candidate.walk.answered;
    let ranges = candidate.ranges.len() as f64;
    let analysed = match (&candidate.pointed, count) {
        (Some(pointed), None) if guess.analysed(s) && !candidate.unique => {
            let rest: Vec<usize> = (answered.iter().copied())
                .filter(|a| !pointed.answered.contains(a))
                .collect();
            let rest = estimate::weighed(&shares, families, &rest);
            guess.analysed_rows(s, pointed, ranges, rest)
        }
        _ => None,
    };
    let rows = match (count, analysed) {
        (Some(count), _) => count.min(length),
        (None, Some(rows)) => rows,
        (None, None) => {
            let weight = estimate::weighed(&shares, families, answered);
            choose::gathered(length, weight, ranges, candidate.unique)
        }
    };
    let filter: Vec<usize> = (0..list.len()).filter(|i| !answered.contains(i)).collect();
    let filtering = estimate::evaluated(&filter, &costs, rows, |before| {
        estimate::weighed(&shares, families, before)
    });
    let columns = index::key_columns(&candidate.ranges);
    let search = guess.search(s, &candidate.index, columns);
    let cost = choose::read_cost(guess.tuning(), length, Some(ranges), rows, search) + filtering;
    (rows, cost)
}

/// The read of the source at `s` through `index` over its own conjuncts, a second pick of
/// it (`docs/sql-ordered-reads-plan.md`, section 4), in `tx`: the index's candidate among
/// `index::candidates` over them, its ranges counted where the table is counted and its rows
/// from statistics where it is analysed, as [`pick`] gives any candidate's; or, where the
/// index takes none of them, the index read whole, one range of no columns, no count. `None`
/// for a source that is no table of the partition, and for a made read, whose index the
/// rule picks. Not inlined: it sits under every level of subqueries.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(in crate::sql) fn ordering<C: Connector>(
    tx: &Tx<C>,
    choices: &Choices,
    sources: &[Source],
    starts: &[usize],
    own: Own<'_>,
    numbers: &Numbers,
    collations: &Collations,
    (s, index): (usize, &str),
) -> Result<Option<OwnRead>, Error> {
    let Source::Table(table, _) = &sources[s] else {
        return Ok(None);
    };
    let list: Vec<&Bound> = own.own[s].iter().map(|&i| own.conjuncts[i]).collect();
    if index::made_looked(table, starts[s], collations, &list).is_some() {
        return Ok(None);
    }
    let candidates = index::candidates(table, starts[s], collations, &list);
    let Some(candidate) = candidates.into_iter().find(|c| c.index == index) else {
        return Ok(Some(OwnRead {
            index: index.to_string(),
            answered: Vec::new(),
            points: Vec::new(),
            ranges: 1,
            columns: 0,
            unique: false,
            count: None,
            pointed: None,
            instead: None,
        }));
    };
    let guess = Guess::new(
        sources,
        starts,
        &numbers.lengths,
        &numbers.statistics,
        collations,
        numbers.tuning,
    );
    let families: Vec<Option<usize>> = own.own[s].iter().map(|&i| own.families[i]).collect();
    let at = Among {
        table,
        start: starts[s],
        list: &list,
        families: &families,
        candidates: std::slice::from_ref(&candidate),
        keep: true,
        outside: None,
    };
    let length = numbers.lengths[s];
    let (mut read, _, _) = pick(tx, choices, at, length, &guess, s, collations)?;
    read.answered = read.answered.iter().map(|&a| own.own[s][a]).collect();
    if let Some(pointed) = &mut read.pointed {
        pointed.answered = pointed.answered.iter().map(|&a| own.own[s][a]).collect();
    }
    Ok(Some(read))
}

/// What one table's read is picked among: the table, where its columns start in the row
/// the conjuncts read, its own conjuncts and each one's family, and its candidates over
/// them, best first by the rule; and whether the caller keeps a count the pick does not
/// weigh (a join's, whose loops are costed by it, or an estimated block's).
pub(in crate::sql) struct Among<'a> {
    pub(in crate::sql) table: &'a Table,
    pub(in crate::sql) start: usize,
    pub(in crate::sql) list: &'a [&'a Bound],
    pub(in crate::sql) families: &'a [Option<usize>],
    pub(in crate::sql) candidates: &'a [index::Candidate],
    pub(in crate::sql) keep: bool,
    /// The places of the table's columns named outside `list`, where a read of an index
    /// alone is weighed (`docs/sql-new-reads-plan.md`, section 14): `None` where it is not.
    pub(in crate::sql) outside: Option<&'a [usize]>,
}

/// How many times its price a candidate's count must fit in its table's length to be
/// counted (`docs/sql-heuristics-plan.md`, section 5): set at 4 by the user's decision at
/// its gate 1, 30 November 2026 (it counts `ta` of the counts plan's part two from 100
/// rows, where a count costs some 9 to 17 rows walked, and leaves `tb` at 1,000, whose
/// count of `s` costs some 285; any number from 3.5 to 11 did).
pub(in crate::sql) const COUNT_TIMES: f64 = 4.0;

/// What counting `candidate`'s ranges costs, in rows walked, a read of the source at `s`
/// of `guess` (`docs/sql-heuristics-plan.md`, section 5): `choose::count` of its ranges,
/// a point's two ends searched once, an end left open not at all.
fn count_price(guess: &Guess<'_>, s: usize, candidate: &index::Candidate) -> f64 {
    let columns = index::key_columns(&candidate.ranges);
    let searched = guess.searched(s, &candidate.index, columns);
    let bounded = |end: &std::ops::Bound<Vec<crate::model::tables::Value>>| match end {
        std::ops::Bound::Unbounded => 0.0,
        _ => 1.0,
    };
    let ends: f64 = (candidate.ranges.iter())
        .map(|r| match (&r.from, &r.to) {
            (std::ops::Bound::Included(a), std::ops::Bound::Included(b)) if a == b => 1.0,
            (from, to) => bounded(from) + bounded(to),
        })
        .sum();
    let ranges = candidate.ranges.len() as f64;
    choose::count(searched, guess.length(s), ranges, ends)
}

/// Which of the candidates of the source at `s` of `guess`, `length` rows long, are
/// counted, and whether the table is picked by cost, by `choices`, the one place this is
/// decided (`docs/sql-heuristics-plan.md`, section 5): a candidate is counted where the
/// counts plan's section 4 lets it (no unique whole key, at most `COUNTED_RANGES` ranges)
/// and `COUNT_TIMES` times its count's price is within the table's length, where the
/// section is on and the choices count by it; and the table is picked by cost where every
/// candidate has a number of its own: its count, a unique whole key, statistics with an
/// entry for its index that hold rows, or the guess `COUNTED_RANGES` forces where one of
/// its ranges' counts would have been within the length. With the section off, or
/// `Counts::Always`, as the counts plan had it: the table counted where it has
/// `COUNTED_ROWS` rows, or always, and picked by cost where counted or analysed. Under
/// `Counts::Never` nothing is counted, and a table not analysed is picked by the rule, as
/// `conditions::by_cost` picks it when it reads no length.
pub(in crate::sql) fn counting(
    choices: &Choices,
    guess: &Guess<'_>,
    s: usize,
    length: u64,
    candidates: &[index::Candidate],
) -> (Vec<bool>, bool) {
    let countable = |c: &index::Candidate| !c.unique && c.ranges.len() <= COUNTED_RANGES;
    let within = |price: f64| COUNT_TIMES * price <= guess.length(s);
    let priced = guess.tuning().searches;
    let (counted, numbered) = match choices.counted() {
        // With nothing counted and no statistics the table is picked by the rule, as
        // `conditions::by_cost` returns to it reading no length: a unique whole key alone
        // makes no number of its own here, so that a plan and its `EXPLAIN ESTIMATE` agree.
        Counts::Never if !priced || !guess.analysed(s) => {
            (vec![false; candidates.len()], guess.analysed(s))
        }
        Counts::Always => ((candidates.iter()).map(countable).collect(), true),
        Counts::Chosen if !priced => {
            let table = length >= COUNTED_ROWS;
            let counted = candidates.iter().map(|c| table && countable(c)).collect();
            (counted, table || guess.analysed(s))
        }
        how => {
            let counted: Vec<bool> = (candidates.iter())
                .map(|c| how == Counts::Chosen && countable(c) && within(count_price(guess, s, c)))
                .collect();
            let numbered = !candidates.is_empty()
                && (candidates.iter().zip(&counted)).all(|(c, &counted)| {
                    let analysed = (guess.statistic(s))
                        .is_some_and(|st| st.rows() > 0 && st.values(&c.index).is_some());
                    // A candidate of too many ranges to count, whose one range's count would
                    // have been within the length: the guess `COUNTED_RANGES` forces stands.
                    let forced = how == Counts::Chosen
                        && !c.unique
                        && c.ranges.len() > COUNTED_RANGES
                        && within(count_price(guess, s, c) / c.ranges.len() as f64);
                    counted || c.unique || analysed || forced
                });
            (counted, numbered)
        }
    };
    (counted, numbered)
}

/// Whether the `parts` of a merged read of the source at `s` of `guess`, `length` rows long
/// (`docs/sql-new-reads-plan.md`, section 11), are counted, and whether they are numbered,
/// by `choices`, as [`counting`] decides it of one candidate: counted where their ranges
/// together are within `COUNTED_RANGES` and `COUNT_TIMES` times their counts' prices together
/// within the table's length, where the choices count by it (from `COUNTED_ROWS` rows with the
/// heuristics plan's section 5 off, and every time under `Counts::Always`); numbered where
/// counted, or where each part is a unique whole key or has statistics of its index.
pub(in crate::sql) fn merged_counting(
    choices: &Choices,
    guess: &Guess<'_>,
    s: usize,
    length: u64,
    parts: &[&index::Candidate],
) -> (bool, bool) {
    let ranges: usize = parts.iter().map(|c| c.ranges.len()).sum();
    let countable = !parts.is_empty() && ranges <= COUNTED_RANGES;
    let priced = guess.tuning().searches;
    let counted = match choices.counted() {
        Counts::Never => false,
        Counts::Always => countable,
        Counts::Chosen if !priced => countable && length >= COUNTED_ROWS,
        Counts::Chosen => {
            let price: f64 = parts.iter().map(|c| count_price(guess, s, c)).sum();
            countable && COUNT_TIMES * price <= guess.length(s)
        }
    };
    let analysed = |c: &index::Candidate| {
        (guess.statistic(s)).is_some_and(|st| st.rows() > 0 && st.values(&c.index).is_some())
    };
    let numbered = counted || parts.iter().all(|c| c.unique || analysed(c));
    (counted, numbered)
}

/// The rows each of `parts`' ranges hold, counted (`docs/sql-new-reads-plan.md`, section 11).
pub(in crate::sql) fn count_parts<C: Connector>(
    tx: &Tx<C>,
    table: &Table,
    parts: &[&index::Candidate],
) -> Result<Vec<f64>, Error> {
    (parts.iter())
        .map(|c| Ok(count_of(tx, table, &c.index, &c.ranges)? as f64))
        .collect()
}

/// The read of one table picked among its candidates (`docs/sql-counts-plan.md`, sections 4
/// and 6), it the source at `s` of `guess` and `length` rows long, in `tx`: each range of
/// the candidates a choice needs counted where [`counting`] counts them; of least cost
/// where it picks the table by cost, the choices pick by cost and there are two
/// candidates or more (the read's cost and its filter's conjuncts' runs for the rows it
/// gathers, a count's, else its statistics' where they give them, else the guess's), the
/// first of equal costs; else the rule's, or the one the choices give. The places it
/// answers are among `among.list`; beside it, each candidate's count, where it was counted,
/// and whether [`counting`] picks the table by cost.
pub(in crate::sql) fn pick<C: Connector>(
    tx: &Tx<C>,
    choices: &Choices,
    among: Among<'_>,
    length: u64,
    guess: &Guess<'_>,
    s: usize,
    collations: &Collations,
) -> Result<(OwnRead, Vec<Option<f64>>, bool), Error> {
    let Among {
        table,
        start,
        list,
        families,
        candidates,
        keep,
        outside,
    } = among;
    let (countable, numbered) = counting(choices, guess, s, length, candidates);
    let analysed = guess.analysed(s);
    let by_cost = numbered && choices.picking() == Pick::Chosen && candidates.len() > 1;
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
        // A count is read where it is used: to weigh the table's reads by cost, or by the
        // caller; a table [`counting`] leaves to the rule is not counted for nothing.
        let count = match countable[k] && (numbered || keep) {
            true => Some(count_of(tx, table, &candidate.index, &candidate.ranges)? as f64),
            false => None,
        };
        counts[k] = count;
        if !by_cost {
            best = Some((0.0, k, count));
            break;
        }
        let answered = &candidate.walk.answered;
        let ranges = candidate.ranges.len() as f64;
        // The rows a value of the columns its ranges hold to points, where the table is
        // analysed (`docs/sql-statistics-plan.md`, section 8), after a count and a unique
        // whole key's one row a range.
        let analysed = match (&candidate.pointed, count) {
            (Some(pointed), None) if analysed && !candidate.unique => {
                let rest: Vec<usize> = (answered.iter().copied())
                    .filter(|a| !pointed.answered.contains(a))
                    .collect();
                let rest = estimate::weighed(&shares, families, &rest);
                guess.analysed_rows(s, pointed, ranges, rest)
            }
            _ => None,
        };
        if analysed.is_some() {
            note::analysed();
        }
        let rows = match (count, analysed) {
            (Some(count), _) => count.min(length),
            (None, Some(rows)) => rows,
            (None, None) => {
                let weight = estimate::weighed(&shares, families, answered);
                choose::gathered(length, weight, ranges, candidate.unique)
            }
        };
        let filter: Vec<usize> = (0..list.len()).filter(|i| !answered.contains(i)).collect();
        let filtering = estimate::evaluated(&filter, &costs, rows, |before| {
            estimate::weighed(&shares, families, before)
        });
        let ranges = Some(candidate.ranges.len() as f64);
        let columns = index::key_columns(&candidate.ranges);
        let search = guess.search(s, &candidate.index, columns);
        let mut cost = choose::read_cost(guess.tuning(), length, ranges, rows, search) + filtering;
        // Read alone where the index gives every column named, its filter's among them.
        if let Some(outside) = outside {
            let width = table.columns().len();
            let mut named: BTreeSet<usize> = outside.iter().copied().collect();
            for &i in &filter {
                named.extend(
                    (list[i].columns().into_iter())
                        .filter(|p| (start..start + width).contains(p))
                        .map(|p| p - start),
                );
            }
            let named: Vec<usize> = named.into_iter().collect();
            if let Some(alone) =
                index::alone(table, &candidate.index, Some(&candidate.ranges), &named)
            {
                let read =
                    index::read_alone_rows(table, &alone, guess.values(start + alone.places[0]));
                cost -= choose::alone_saving(guess.tuning(), length, rows, read);
            }
        }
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
        columns: index::key_columns(&candidate.ranges),
        unique: candidate.unique,
        count,
        pointed: candidate.pointed.clone(),
        instead: None,
    };
    Ok((read, counts, numbered))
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
