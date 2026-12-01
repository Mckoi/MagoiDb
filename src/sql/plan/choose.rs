//! Choosing a join's order and reads (`docs/sql-joins-plan.md`, section 10): the order of
//! each run's tables, and for each later table whether it is held or looked up, by an
//! estimate of what each choice reads, in rows walked. The estimate is a function of the
//! tables' lengths, of the counts of their ranges and of the statistics of a table
//! analysed (`docs/sql-statistics-plan.md`, section 8), each read when the plan is made by
//! `numbers.rs` (`docs/sql-estimate-plan.md`, section 3), and of the numbers below, each
//! an assumption of the plan; it reads nothing itself.
//!
//! - **The share of rows a conjunct keeps** ([`Guess`]), by its form, from how many values a column
//!   is taken to have: the table's length for the one column of a unique index, else a
//!   [`ROWS_A_VALUE`]th of it, and at least 1. A condition and its copies count once, and
//!   of the equalities of one class that join a table to those before it one counts
//!   (`docs/sql-conditions-plan.md`, section 9): the others weigh 1.
//! - **What a read costs** ([`read_cost`], which a block of one source shares): a scan
//!   its length; an index's ranges [`SEARCH`] for each range and, for the rows, [`BY_ID`]
//!   each or the table's length if that is less; a held table its read once and [`TRY`]
//!   for each held row and outer row; a table
//!   predicted past the budget its read for each outer row; a lookup its ranges for
//!   each outer row.
//! - **The order of a run**: of up to [`EXACT_TABLES`] tables the least cost over every
//!   subset of it, the least of each subset kept; of more, at each place the table that
//!   adds the least; a tie to the order written. Each run is ordered for its own cost, in
//!   the order of the loops, given the rows estimated to reach it.

use super::estimate::{self, MOST, Word};
use super::index::{self, Looked, Pointed};
use super::join::{Conjunct, Layout, Place, Segment, places};
use super::numbers::{Numbers, OwnRead};
use super::{Source, Tuning};
use crate::model::tables::{Collations, SearchReads, Statistics};
use crate::sql::exec::{HOLD_BYTES, WALK_FACTOR};
use crate::sql::expr::like::{Pattern, stem};
use crate::sql::expr::{Bound, CompareOp, RowForm};

/// What a search of an index costs, in rows walked: measured at about 110 on the laptop
/// server and 74 on the development PC, on a table of 100,000 rows (the plan's step 8),
/// and set at 100 by the user's decision at its gate, 26 November 2026. The rule of an
/// `IN`'s set takes it too (`docs/sql-subqueries-plan.md`, section 8), whose step 7 found
/// the crossing at the rule's edge on the server; kept at its gate for now, to revisit with
/// the query optimization work (`docs/remaining_work.md`, section 8).
pub(in crate::sql) const SEARCH: f64 = 100.0;

/// What a held row tried against an outer row costs, in rows walked: measured at about
/// 0.3 on both machines (the plan's step 8), and set at 0.3 by the user's decision at its
/// gate, 26 November 2026.
pub(in crate::sql) const TRY: f64 = 0.3;

/// What holding a row costs, in rows walked, paid once for each row a held table holds
/// (`docs/sql-heuristics-plan.md`, section 7): measured at 0.18 to 0.31 on the laptop
/// server (its part five, a row of `orders`' width held against one outer row), and set at
/// 0.25 by the user's decision at its gate 1, 30 November 2026.
pub(in crate::sql) const HOLD: f64 = 0.25;

/// What a row read by its id costs, in rows walked: the executor's [`WALK_FACTOR`], and
/// [`BY_LENGTH`]'s price of a table up to 300,000 rows.
pub(in crate::sql) const BY_ID: f64 = WALK_FACTOR as f64;

/// A price that is a function of a table's length (`docs/sql-heuristics-plan.md`, section
/// 4): measured on the laptop server at some lengths, a price at each, interpolated
/// between them on the logarithm of the length, so that one row more never moves it by a
/// step, and flat below the least and past the greatest.
pub(in crate::sql) struct ByLength(pub(in crate::sql) &'static [(f64, f64)]);

impl ByLength {
    /// The price at `length` rows.
    pub(in crate::sql) fn at(&self, length: f64) -> f64 {
        let points = self.0;
        let (first, last) = (points[0], points[points.len() - 1]);
        // A NaN, or a length at or below the least.
        if length.is_nan() || length <= first.0 {
            return first.1;
        }
        if length >= last.0 {
            return last.1;
        }
        let i = (points.iter())
            .position(|&(l, _)| l > length)
            .expect("a length below the greatest");
        let ((l0, p0), (l1, p1)) = (points[i - 1], points[i]);
        let t = (length.ln() - l0.ln()) / (l1.ln() - l0.ln());
        p0 + t * (p1 - p0)
    }
}

/// What a row read by its id costs among ids read in id order, in rows walked, by the
/// table's length (`docs/sql-heuristics-plan.md`, section 4): where reading ids spread
/// evenly one by one crossed one walk of the table on the laptop server, fresh, 1 in 58 at
/// 100,000 rows, 66 at 300,000, about 90 at 1,000,000 and 107 at 3,000,000 (its step 2);
/// 64 up to 300,000 rows, so that no short table's number moved, by the user's decision at
/// its gate 1, 30 November 2026. The executor's factor ([`factor`]) and the estimate's
/// ([`by_id`]) both.
pub(in crate::sql) const BY_LENGTH: ByLength =
    ByLength(&[(300_000.0, 64.0), (1_000_000.0, 90.0), (3_000_000.0, 107.0)]);

/// What a row read by its id costs among ids read in id order, in a table of `length`
/// rows, with `tuning`: [`BY_LENGTH`]'s price, rounded as the executor's [`factor`] is, so
/// that the estimate never takes a read the executor gives up on; or [`BY_ID`] where the
/// section is off.
pub(in crate::sql) fn by_id(tuning: Tuning, length: f64) -> f64 {
    match tuning.lengths {
        true => BY_LENGTH.at(length).round(),
        false => BY_ID,
    }
}

/// What a search its prefixes settle costs, in rows walked, by the table's length
/// (`docs/sql-heuristics-plan.md`, section 5): measured on the laptop server, fresh, a
/// search of an INTEGER index (`index_range` opened and its first id read): 11 at 1,000
/// rows, 17 at 3,000, 24 at 10,000, 38 at 30,000, 75 at 100,000, 130 at 300,000 and
/// 1,000,000, and 750 at 3,000,000 (a search of distinct keys there, past the block cache);
/// set at these by the user's decision at its gate 1, 30 November 2026.
pub(in crate::sql) const SEARCH_BY_LENGTH: ByLength = ByLength(&[
    (1_000.0, 11.0),
    (3_000.0, 17.0),
    (10_000.0, 24.0),
    (30_000.0, 38.0),
    (100_000.0, 75.0),
    (300_000.0, 130.0),
    (1_000_000.0, 130.0),
    (3_000_000.0, 750.0),
]);

/// What a probe costs, in rows walked, by the table's length: a comparison of a search
/// that reads the slot's row (section 5), measured as a search's time past its prefix's
/// over its probes, for a TEXT index without prefixes and an index whose first column
/// repeats: 28 at 1,000 rows, 40 at 3,000, 50 at 10,000, 70 at 30,000, 115 at 100,000, 140
/// at 300,000, 800 at 1,000,000 and 1,700 at 3,000,000; set at gate 1.
pub(in crate::sql) const PROBE: ByLength = ByLength(&[
    (1_000.0, 28.0),
    (3_000.0, 40.0),
    (10_000.0, 50.0),
    (30_000.0, 70.0),
    (100_000.0, 115.0),
    (300_000.0, 140.0),
    (1_000_000.0, 800.0),
    (3_000_000.0, 1_700.0),
]);

/// What a count of a range costs against a search of it, past its probes (section 5): a
/// count of an INTEGER index measured 0.45 to 0.85 of its search; set at 0.8 at gate 1.
pub(in crate::sql) const COUNT_SHARE: f64 = 0.8;

/// What a search of an index reads, as the estimate takes it: its rows by the prefix rules
/// (`tables::Table::search_reads`), and the rows a value of the index's first column, as
/// analysed or else the guess, [`ROWS_A_VALUE`].
pub(in crate::sql) type Searched = (SearchReads, f64);

/// The probes of a search that reads `reads` in a table of `length` rows, `rows_a_value`
/// the rows of one value of the index's first column (section 5's table): none; the steps
/// among one value's rows, `ceil(log2(rows a value))`, one value's rows no more than the
/// table's (a guess of `ROWS_A_VALUE` on a shorter table, or statistics of a table that
/// shrank, would price more steps than the whole index has); or every step, `ceil(log2 n)`.
pub(in crate::sql) fn probes((reads, rows_a_value): Searched, length: f64) -> f64 {
    match reads {
        SearchReads::None => 0.0,
        SearchReads::AmongOneValue => rows_a_value.min(length).max(1.0).log2().ceil(),
        SearchReads::Every => length.max(1.0).log2().ceil(),
    }
}

/// What one search of an index costs, in rows walked, in a table of `length` rows, with
/// `tuning`: [`SEARCH_BY_LENGTH`]'s price and each probe [`PROBE`]'s, where `searched` says
/// what it reads (`None`: a search of no index of the partition's, priced as one its
/// prefixes settle); or [`SEARCH`] where the section is off.
pub(in crate::sql) fn search(tuning: Tuning, searched: Option<Searched>, length: f64) -> f64 {
    match (tuning.searches, searched) {
        (false, _) => SEARCH,
        (true, Some(searched)) => self::searched(searched, length),
        (true, None) => SEARCH_BY_LENGTH.at(length),
    }
}

/// What a search that reads `searched` costs in a table of `length` rows, the section on:
/// [`SEARCH_BY_LENGTH`]'s price and each probe [`PROBE`]'s.
pub(in crate::sql) fn searched(searched: Searched, length: f64) -> f64 {
    SEARCH_BY_LENGTH.at(length) + probes(searched, length) * PROBE.at(length)
}

/// What a count of `ranges` costs, in rows walked, in a table of `length` rows
/// (`docs/sql-heuristics-plan.md`, section 5): for each range, [`COUNT_SHARE`] of a search,
/// and a search's probes for each end it bounds, a point's two ends one (`ends`, summed
/// over the ranges by the caller). A count of ranges with two different bounded ends, or
/// one, was not measured: its price is this rule's.
pub(in crate::sql) fn count(
    searched: Option<Searched>,
    length: f64,
    ranges: f64,
    ends: f64,
) -> f64 {
    let probes = searched.map_or(0.0, |searched| probes(searched, length));
    ranges * COUNT_SHARE * SEARCH_BY_LENGTH.at(length) + ends * probes * PROBE.at(length)
}

/// The rows a value of the first `k` columns of the index `index`, by `statistics`: its
/// rows over those columns' values, `R / V(i, k)` (`docs/sql-statistics-plan.md`, section
/// 8). `None` where there are none, the analysis did not see the index, or found no row.
pub(in crate::sql) fn rows_a_value(
    statistics: Option<&Statistics>,
    index: &str,
    k: usize,
) -> Option<f64> {
    let statistics = statistics?;
    let values = *statistics.values(index)?.get(k.checked_sub(1)?)?;
    (values > 0).then(|| statistics.rows() as f64 / values as f64)
}

/// The executor's factor of a table of `rows` rows (`docs/sql-heuristics-plan.md`, section
/// 4): [`BY_LENGTH`]'s price, rounded, the same number the estimate takes ([`by_id`]).
pub(in crate::sql) fn factor(rows: u64) -> u64 {
    BY_LENGTH.at(rows as f64).round() as u64
}

/// How many rows a value of a column is taken to have, but for the one column of a
/// unique index (assumption 22).
pub(in crate::sql) const ROWS_A_VALUE: u64 = 10;

/// The bytes a held row is predicted to take (assumption 24).
pub(in crate::sql) const ROW_BYTES: u64 = 128;

/// The length a table with no index is taken to have (assumption 21).
pub(in crate::sql) const UNCOUNTED_ROWS: u64 = 1_000;

/// The longest run ordered exactly (assumption 25).
pub(in crate::sql) const EXACT_TABLES: usize = 8;

/// The fewest rows a table has whose ranges of constants are counted
/// (`docs/sql-counts-plan.md`, section 4, rule 2): built at 1,000 and kept at its step 2
/// gate, the user's decision of 28 November 2026; a count costs about a search, which on a
/// shorter table is most of what a statement reads.
pub(in crate::sql) const COUNTED_ROWS: u64 = 1_000;

/// The most ranges of one candidate that are counted (section 4, rule 3): built at 8 and
/// kept at the step 2 gate.
pub(in crate::sql) const COUNTED_RANGES: usize = 8;

/// What a read costs, in rows walked (`docs/sql-estimate-plan.md`, section 4), the one
/// function a join's estimate and a block's share: a scan (`ranges` of `None`) the table's
/// `length`; an index's ranges, read once, `search` for each range (one search's price,
/// [`search`]) and, for the `rows` they gather, a row by id each ([`by_id`] of the length,
/// with `tuning`) or the table's length if that is less. A made read's set is taken as that
/// many ranges by the caller.
pub(in crate::sql) fn read_cost(
    tuning: Tuning,
    length: f64,
    ranges: Option<f64>,
    rows: f64,
    search: f64,
) -> f64 {
    match ranges {
        None => length,
        Some(ranges) => search * ranges + (by_id(tuning, length) * rows).min(length),
    }
}

/// The rows an index's ranges gather (`docs/sql-estimate-plan.md`, section 4): for a unique
/// index with a point on every column one a range, and no more than `length` times
/// `answered`, the weight of the conjuncts the ranges answer; else that product.
pub(in crate::sql) fn gathered(length: f64, answered: f64, ranges: f64, unique: bool) -> f64 {
    let given = length * answered;
    if unique { given.min(ranges) } else { given }
}

/// The share of rows `conjunct` keeps, over `sources` of these `lengths` whose columns
/// start at `starts`: for the tests.
#[cfg(test)]
pub(in crate::sql) fn share_of(
    sources: &[Source],
    starts: &[usize],
    lengths: &[u64],
    collations: &Collations,
    conjunct: &Bound,
) -> f64 {
    Guess::new(sources, starts, lengths, &[], collations, Tuning::NONE).share(conjunct)
}

/// What the estimate takes of a block's sources (section 10's table of shares): their
/// lengths, their statistics where they were read (`docs/sql-statistics-plan.md`, section
/// 8; empty, or `None` for a source, where none were), where each one's columns start in
/// the block's row, and the handle's collations; a join's [`Problem`] holds one, and a
/// block of one source makes its own.
pub(in crate::sql) struct Guess<'a> {
    sources: &'a [Source],
    starts: &'a [usize],
    lengths: Vec<f64>,
    statistics: &'a [Option<Statistics>],
    collations: &'a Collations,
    /// Which of the heuristics plan's sections price the reads.
    tuning: Tuning,
}

/// A join as the estimate sees it: its sources, where each one's columns start in the
/// joined row, its layout, its conjuncts, the lengths, and the handle's collations.
pub(in crate::sql) struct Problem<'a> {
    guess: Guess<'a>,
    layout: &'a Layout,
    conjuncts: &'a [Conjunct],
    /// Whether each conjunct is evaluated at a table, and not before or after a group:
    /// the same for every order the layout allows.
    at: Vec<bool>,
    /// The share of rows each conjunct keeps.
    shares: Vec<f64>,
    /// What evaluating each conjunct costs for one row (`docs/sql-estimate-plan.md`,
    /// section 7): a run of each correlated subquery it holds.
    costs: Vec<f64>,
    /// Whether any conjunct costs anything.
    costly: bool,
    /// Each source's read over its own conjuncts, in the order written, as the gather
    /// picked it (`docs/sql-counts-plan.md`, section 6): `None` for a source that is no
    /// table of the partition, a made read, or a table no index of which takes anything.
    picks: Vec<Option<OwnRead>>,
    /// The classes of the equalities that name each position of the joined row: how a
    /// counted point meets the equality its copy came through (section 8).
    classes: Vec<Vec<usize>>,
    /// Each source's lookup as a chain of loops read in their keys' order names it
    /// (`docs/sql-ordered-reads-plan.md`, section 7), in the order written: `None` but for a
    /// table looked up through the index of this name, read in its order, priced by the
    /// table's length (`OUT_OF_ORDER`) where the flag says.
    chains: Vec<Option<(String, bool)>>,
}

/// What a row read by its id costs out of id order, times a row by id in id order, by the
/// table's length (`docs/sql-ordered-reads-plan.md`, section 7, a heuristic): 1 up to
/// 300,000 rows and 2 from 1,000,000. Part seven B of `tests/costs.rs` (the laptop server, 1
/// December 2026): at 100,000 rows a chain's lookups in their index's order cost the same as
/// sorted; at 1,000,000, best against best, 0.7 to 1.9 times (median about 1.1), and priced
/// at 1 the chain was once 4.5 times the way chosen. The user's decision at gate 2: 2, so
/// that a chain stopping inside its first outer row is taken and one of several outer rows,
/// against the first key held and its lookups sorted, is not (it was 4, a starting value).
pub(in crate::sql) const OUT_OF_ORDER: ByLength = ByLength(&[(300_000.0, 1.0), (1_000_000.0, 2.0)]);

/// What one table's read costs at its place, the rows it gives for each outer row, and
/// whether it is looked up; the rows its read gathers (once, or for each outer row where
/// it is read for each), where that number came from, and whether it is read for each
/// outer row; and of `cost`, what does not depend on the outer rows that reach it
/// (`docs/sql-ordered-reads-plan.md`, section 5): a held table's one read, its filter's runs
/// and its hold, paid before the first joined row; nothing for a table looked up, read
/// again for each outer row, or first. Everything else is linear in the outer rows. For the
/// first table, `filter` is what its filter's runs cost on every row its read gathers, which
/// a read of it in an index's order pays for the share of them it reads (section 5).
#[derive(Debug, Clone, Copy)]
pub(in crate::sql) struct Costed {
    pub(in crate::sql) cost: f64,
    pub(in crate::sql) rows: f64,
    pub(in crate::sql) lookup: bool,
    pub(in crate::sql) gathered: f64,
    pub(in crate::sql) word: Word,
    pub(in crate::sql) each: bool,
    pub(in crate::sql) whole: f64,
    pub(in crate::sql) filter: f64,
}

/// Loops read in their first table's order, as the estimate costs them
/// (`docs/sql-ordered-reads-plan.md`, section 5): the first table's read in place of its
/// cheapest, `first` what it costs reading `read` of its rows by id, and every row after it
/// scaled by `scale`, the share of its rows read.
#[derive(Debug, Clone, Copy)]
pub(in crate::sql) struct Cut {
    pub(in crate::sql) first: f64,
    pub(in crate::sql) read: f64,
    pub(in crate::sql) scale: f64,
}

/// The loops of one order as the estimate costs them ([`Problem::costed_as`]): what they
/// cost, of which `whole` is paid whatever they read of their rows (each step's
/// [`Costed::whole`]), the rows after the last table, and each table's read in the order of
/// the loops, with the outer rows that reach it.
#[derive(Clone)]
pub(in crate::sql) struct Costing {
    pub(in crate::sql) cost: f64,
    pub(in crate::sql) whole: f64,
    pub(in crate::sql) rows: f64,
    pub(in crate::sql) steps: Vec<(f64, Costed)>,
}

impl<'a> Guess<'a> {
    pub(in crate::sql) fn new(
        sources: &'a [Source],
        starts: &'a [usize],
        lengths: &[u64],
        statistics: &'a [Option<Statistics>],
        collations: &'a Collations,
        tuning: Tuning,
    ) -> Self {
        Self {
            sources,
            starts,
            lengths: lengths.iter().map(|&n| n as f64).collect(),
            statistics,
            collations,
            tuning,
        }
    }

    /// Which of the heuristics plan's sections price the reads.
    pub(in crate::sql) fn tuning(&self) -> Tuning {
        self.tuning
    }

    /// The length of the source at `s`.
    pub(in crate::sql) fn length(&self, s: usize) -> f64 {
        self.lengths[s]
    }

    /// The source whose columns hold the position `p` of the joined row.
    fn source_of(&self, p: usize) -> usize {
        (self.starts.iter())
            .rposition(|&s| s <= p)
            .expect("a column's source")
    }

    /// How many values the column at position `p` of the joined row is taken to have:
    /// its table's length for the one column of a unique index; else, where its table is
    /// analysed and an index starts with it, the length over that index's rows a value as
    /// analysed (`docs/sql-statistics-plan.md`, section 8), the first such index in the
    /// schema's order; else a tenth of the length; and at least 1.
    pub(in crate::sql) fn values(&self, p: usize) -> f64 {
        let s = self.source_of(p);
        let length = self.lengths[s];
        let (unique, analysed) = match &self.sources[s] {
            Source::Table(table, _) => {
                let name = table.columns()[p - self.starts[s]].name();
                let unique = table.indexes().any(|ix| {
                    ix.is_unique()
                        && ix.columns().len() == 1
                        && ix.columns()[0] == name
                        && index::can_open(ix, table.columns(), self.collations)
                });
                let analysed = match unique || !self.analysed(s) {
                    true => None,
                    false => (table.indexes())
                        .filter(|ix| ix.columns()[0] == name)
                        .filter(|ix| index::can_open(ix, table.columns(), self.collations))
                        .find_map(|ix| self.rows_a_value(s, ix.name(), 1)),
                };
                (unique, analysed)
            }
            Source::System(..) | Source::Derived(_) => (false, None),
        };
        let values = match (unique, analysed) {
            (true, _) => length,
            (false, Some(per)) => length / per,
            (false, None) => length / ROWS_A_VALUE as f64,
        };
        values.max(1.0)
    }

    /// The statistics of the source at `s`, where they were read.
    pub(in crate::sql) fn statistic(&self, s: usize) -> Option<&Statistics> {
        self.statistics.get(s)?.as_ref()
    }

    /// Whether the source at `s` is analysed: its statistics were read, or given.
    pub(in crate::sql) fn analysed(&self, s: usize) -> bool {
        matches!(self.statistics.get(s), Some(Some(_)))
    }

    /// The rows a value of the first `k` columns of the index `index` of the source at
    /// `s`, as analysed: its rows over those columns' values, `R / V(i, k)`
    /// (`docs/sql-statistics-plan.md`, section 8). `None` where it is not analysed, the
    /// analysis did not see the index, or found no row.
    pub(in crate::sql) fn rows_a_value(&self, s: usize, index: &str, k: usize) -> Option<f64> {
        rows_a_value(self.statistics.get(s)?.as_ref(), index, k)
    }

    /// What a search of `index` of the source at `s` reads, for a key of `columns`
    /// columns (`docs/sql-heuristics-plan.md`, section 5): `None` for a source that is no
    /// table of the partition.
    pub(in crate::sql) fn searched(
        &self,
        s: usize,
        index: &str,
        columns: usize,
    ) -> Option<Searched> {
        let Source::Table(table, _) = &self.sources[s] else {
            return None;
        };
        let reads = table.search_reads(index, columns)?;
        let rows_a_value = (self.rows_a_value(s, index, 1)).unwrap_or(ROWS_A_VALUE as f64);
        Some((reads, rows_a_value))
    }

    /// What one search of `index` of the source at `s` costs, for a key of `columns`
    /// columns: [`search`].
    pub(in crate::sql) fn search(&self, s: usize, index: &str, columns: usize) -> f64 {
        search(
            self.tuning,
            self.searched(s, index, columns),
            self.lengths[s],
        )
    }

    /// The rows `ranges` ranges of the source at `s` give, each holding the first
    /// `pointed.columns` columns of `pointed.index` to points, by its statistics: each the
    /// rows a value of those columns, times `rest`, what the read's other answered
    /// conjuncts weigh (a bound on the next column), and no more than the length
    /// (`docs/sql-statistics-plan.md`, section 8). `None` where [`Guess::rows_a_value`]
    /// gives none.
    pub(in crate::sql) fn analysed_rows(
        &self,
        s: usize,
        pointed: &Pointed,
        ranges: f64,
        rest: f64,
    ) -> Option<f64> {
        let per = self.rows_a_value(s, &pointed.index, pointed.columns)?;
        Some((ranges * per * rest).min(self.lengths[s]))
    }

    /// The share of rows `conjunct` keeps, by its form (section 10's table, and
    /// `docs/sql-subqueries-plan.md`, section 9: a captured value and an uncorrelated
    /// scalar subquery's weighed as a constant, an `IN` of a subquery as an `IN` of as
    /// many values as its set is estimated to hold (`docs/sql-estimate-plan.md`, section
    /// 6), anything else that holds a subquery a half; and
    /// `docs/sql-quantified-plan.md`, section 8: a column's `<`, `<=`, `>` or `>=` of `ANY`
    /// or `ALL` of an uncorrelated subquery a quarter, as a comparison with a value; and
    /// `docs/sql-row-values-plan.md`, section 8, for the forms over rows).
    pub(in crate::sql) fn share(&self, conjunct: &Bound) -> f64 {
        let column = |b: &Bound| match b {
            Bound::Column(p) => Some(*p),
            _ => None,
        };
        let value = |b: &Bound| match b {
            Bound::Const(_) | Bound::Outer(_) => true,
            Bound::Scalar(subquery) => !subquery.is_correlated(),
            _ => false,
        };
        match conjunct {
            Bound::Compare {
                op, left, right, ..
            } => {
                let one = match (column(left), column(right), &**left, &**right) {
                    (Some(p), Some(q), ..) if self.source_of(p) != self.source_of(q) => {
                        Some(self.values(p).max(self.values(q)))
                    }
                    (Some(p), None, _, v) | (None, Some(p), v, _) if value(v) => {
                        Some(self.values(p))
                    }
                    _ => None,
                };
                match (one, op) {
                    (Some(values), CompareOp::Eq) => 1.0 / values,
                    (
                        Some(_),
                        CompareOp::Lt | CompareOp::LtEq | CompareOp::Gt | CompareOp::GtEq,
                    ) => 0.25,
                    _ => 0.5,
                }
            }
            Bound::In {
                operand,
                list,
                negated: false,
                ..
            } => match column(operand) {
                Some(p) => (list.len() as f64 / self.values(p)).min(1.0),
                None => 0.5,
            },
            Bound::InSubquery {
                operand,
                subquery,
                negated: false,
                ..
            } => match column(operand) {
                Some(p) => (estimate::set_size(subquery) / self.values(p)).min(1.0),
                None => 0.5,
            },
            // A quantified comparison that gives a bound, as a comparison with a value
            // (`docs/sql-quantified-plan.md`, section 8).
            Bound::Quantified { operand, rest: q }
                if column(operand).is_some()
                    && !q.subquery.is_correlated()
                    && matches!(
                        q.op,
                        CompareOp::Lt | CompareOp::LtEq | CompareOp::Gt | CompareOp::GtEq
                    ) =>
            {
                0.25
            }
            // A row compared with a row by `<`, `<=`, `>` or `>=` whose first pair is a
            // column and a value (`docs/sql-row-values-plan.md`, section 8): as a
            // comparison with a value; a row `BETWEEN` whose first pairs are, as a
            // `BETWEEN` of one value.
            Bound::Row(form)
                if matches!(&**form, RowForm::Compare { left, right, .. }
                    if column(&left[0]).is_some() && value(&right[0])
                        || value(&left[0]) && column(&right[0]).is_some()) =>
            {
                0.25
            }
            Bound::Row(form)
                if matches!(&**form, RowForm::Between { operand, low, high, negated: false, .. }
                    if column(&operand[0]).is_some() && value(&low[0].0) && value(&high[0].0)) =>
            {
                1.0 / 16.0
            }
            // A row `IN` of a list whose first element is a column, as an `IN` of as many
            // values on it; of a subquery, as `c IN (subquery)`.
            Bound::Row(form)
                if matches!(&**form, RowForm::In { operand, negated: false, .. }
                    if column(&operand[0]).is_some()) =>
            {
                let RowForm::In { operand, list, .. } = &**form else {
                    unreachable!("a row IN of a list");
                };
                let p = column(&operand[0]).expect("a column");
                (list.len() as f64 / self.values(p)).min(1.0)
            }
            Bound::Row(form)
                if matches!(&**form, RowForm::InSubquery { operand, negated: false, .. }
                    if column(&operand[0]).is_some()) =>
            {
                let RowForm::InSubquery {
                    operand, subquery, ..
                } = &**form
                else {
                    unreachable!("a row IN of a subquery");
                };
                let p = column(&operand[0]).expect("a column");
                (estimate::row_set_size(subquery) / self.values(p)).min(1.0)
            }
            Bound::IsNull { operand, negated } => match (column(operand), negated) {
                (Some(_), true) => 1.0,
                (Some(p), false) => 1.0 / self.values(p),
                (None, _) => 0.5,
            },
            Bound::Between {
                operand,
                negated: false,
                ..
            } if column(operand).is_some() => 1.0 / 16.0,
            Bound::Like {
                value,
                pattern,
                negated: false,
                ..
            } if column(value).is_some()
                && matches!(&**pattern, Pattern::Read(parts) if !stem(parts).is_empty()) =>
            {
                1.0 / 16.0
            }
            _ => 0.5,
        }
    }
}

/// Whether each of `conjuncts` is evaluated at a table of `layout`, and not before or
/// after a group: the same for every order the layout allows.
fn at_tables(layout: &Layout, conjuncts: &[Conjunct]) -> Vec<bool> {
    let written = layout.written();
    (places(layout, &written, conjuncts).into_iter())
        .map(|p| matches!(p, Place::At(_)))
        .collect()
}

/// The own conjuncts of each of `sources` sources of a join of `layout`
/// (`docs/sql-counts-plan.md`, section 6), places among `conjuncts`, in their order: each
/// placed at a table, waiting for nothing, reading that source and no other. They are the
/// same wherever the table is in the loops, so that one pick of its read serves every
/// order weighed.
pub(in crate::sql) fn own_conjuncts(
    layout: &Layout,
    conjuncts: &[Conjunct],
    sources: usize,
) -> Vec<Vec<usize>> {
    let at = at_tables(layout, conjuncts);
    (0..sources)
        .map(|t| {
            (0..conjuncts.len())
                .filter(|&i| {
                    let c = &conjuncts[i];
                    at[i]
                        && c.waits.is_empty()
                        && !c.reads.is_empty()
                        && c.reads.iter().all(|&r| r == t)
                })
                .collect()
        })
        .collect()
}

impl<'a> Problem<'a> {
    /// The join of `sources` as the estimate sees it, each table's read over its own
    /// conjuncts as the gather picked it in `picks` (`docs/sql-counts-plan.md`, section 6).
    #[allow(clippy::too_many_arguments)]
    pub(in crate::sql) fn new(
        sources: &'a [Source],
        starts: &'a [usize],
        layout: &'a Layout,
        conjuncts: &'a [Conjunct],
        numbers: &'a Numbers,
        collations: &'a Collations,
        picks: Vec<Option<OwnRead>>,
    ) -> Self {
        let at = at_tables(layout, conjuncts);
        let guess = Guess::new(
            sources,
            starts,
            &numbers.lengths,
            &numbers.statistics,
            collations,
            numbers.tuning,
        );
        let shares = conjuncts.iter().map(|c| guess.share(&c.bound)).collect();
        let costs: Vec<f64> = (conjuncts.iter())
            .map(|c| estimate::conjunct_cost(&c.bound))
            .collect();
        let costly = costs.iter().any(|&c| c > 0.0);
        let width = sources.iter().map(Source::width).sum();
        let mut classes: Vec<Vec<usize>> = vec![Vec::new(); width];
        for c in conjuncts {
            if let (Some(k), Bound::Compare { left, right, .. }) = (c.class, &c.bound) {
                for side in [left, right] {
                    if let Bound::Column(p) = **side
                        && p < width
                        && !classes[p].contains(&k)
                    {
                        classes[p].push(k);
                    }
                }
            }
        }
        Self {
            guess,
            layout,
            conjuncts,
            at,
            shares,
            costs,
            costly,
            picks,
            classes,
            chains: vec![None; sources.len()],
        }
    }

    /// The table at `s` looked up through the index `index`, read in that index's order,
    /// a link of a chain (`docs/sql-ordered-reads-plan.md`, section 7), priced by the
    /// table's length where `priced`.
    pub(in crate::sql) fn chain(&mut self, s: usize, index: &str, priced: bool) {
        self.chains[s] = Some((index.to_string(), priced));
    }

    /// The read of the table at `t` over its own conjuncts as the gather picked it, which
    /// [`Problem::step`] costs: `None` where the rule's [`Problem::looked`] stands, a made
    /// read or no index.
    pub(in crate::sql) fn own_read(&self, t: usize) -> Option<&OwnRead> {
        self.picks[t].as_ref()
    }

    /// What evaluating the conjuncts `list` of the table at `t`, in turn, costs on `rows`
    /// rows, the tables `before` read before it (`docs/sql-estimate-plan.md`, section 7):
    /// each one's runs of correlated subqueries for each row that the conjuncts before it
    /// keep.
    fn evaluated(&self, list: &[usize], t: usize, before: &[bool], rows: f64) -> f64 {
        if !self.costly {
            return 0.0;
        }
        estimate::evaluated(list, &self.costs, rows, |prefix| {
            self.weighed(prefix, t, before)
        })
    }

    /// What the estimate takes of the join's sources.
    pub(in crate::sql) fn guess(&self) -> &Guess<'a> {
        &self.guess
    }

    /// The index a read of the table at `t` takes over the conjuncts `list`, if it is a
    /// table of the partition and one takes anything.
    fn looked(&self, t: usize, list: &[usize]) -> Option<Looked> {
        let Source::Table(table, _) = &self.guess.sources[t] else {
            return None;
        };
        let bounds: Vec<&Bound> = list.iter().map(|&i| &self.conjuncts[i].bound).collect();
        let take = self.chains[t].as_ref().map(|(index, _)| index.as_str());
        index::look_up(
            table,
            self.guess.starts[t],
            self.guess.collations,
            &bounds,
            take,
        )
    }

    /// What the conjunct at `i` weighs among `list`, the conjuncts of one place or one read
    /// of the table at `t`, the tables `before` read before it
    /// (`docs/sql-conditions-plan.md`, section 9): its share, or 1 where another counts for
    /// it. A condition of a family weighs 1 where another of its family is at a table read
    /// before, or earlier in `list`; of the equalities of one class in `list` that join `t`
    /// to tables read before it, the one of least share counts, the first of equal ones,
    /// and the others weigh 1.
    fn weight(&self, i: usize, list: &[usize], t: usize, before: &[bool]) -> f64 {
        let c = &self.conjuncts[i];
        if let Some(f) = c.family {
            let counted = self.family_before(i, before)
                || list
                    .iter()
                    .any(|&j| j < i && self.conjuncts[j].family == Some(f));
            if counted {
                return 1.0;
            }
        }
        if self.counts_for_class(i, list, t, before) == Some(false) {
            return 1.0;
        }
        self.shares[i]
    }

    /// Whether another of the family of the conjunct at `i` is at a table read `before`
    /// (`docs/sql-conditions-plan.md`, section 9).
    fn family_before(&self, i: usize, before: &[bool]) -> bool {
        let Some(f) = self.conjuncts[i].family else {
            return false;
        };
        (self.conjuncts.iter().enumerate()).any(|(j, d)| {
            j != i
                && d.family == Some(f)
                && self.at[j]
                && !d.reads.is_empty()
                && d.reads.iter().all(|&r| before[r])
        })
    }

    /// Whether the conjunct at `i`, an equality of a class in `list` that joins `t` to
    /// tables read `before`, is the one of them that counts: of least share, the first of
    /// equal ones (`docs/sql-conditions-plan.md`, section 9). `None` where it is no such
    /// equality.
    fn counts_for_class(
        &self,
        i: usize,
        list: &[usize],
        t: usize,
        before: &[bool],
    ) -> Option<bool> {
        let k = self.conjuncts[i].class?;
        let joins = |j: usize| {
            let reads = &self.conjuncts[j].reads;
            reads.contains(&t) && reads.len() > 1 && reads.iter().all(|&r| r == t || before[r])
        };
        if !joins(i) {
            return None;
        }
        let counts = (list.iter().copied())
            .filter(|&j| self.conjuncts[j].class == Some(k) && joins(j))
            .min_by(|&a, &b| self.shares[a].total_cmp(&self.shares[b]).then(a.cmp(&b)));
        Some(counts == Some(i))
    }

    /// What the conjuncts of `list` but those of `answered`, a counted read's, weigh among
    /// `list` (`docs/sql-counts-plan.md`, section 8): a condition of a family the count holds
    /// 1, since the count stands for it; the equality of a class that counts at `t`, where
    /// `classes` gives the class a weight in place of its share, that weight; the rest as
    /// [`Problem::weight`] has them.
    fn weighed_past(
        &self,
        list: &[usize],
        answered: &[usize],
        classes: &[(usize, f64)],
        t: usize,
        before: &[bool],
    ) -> f64 {
        let held = |f: usize| (answered.iter()).any(|&a| self.conjuncts[a].family == Some(f));
        let mut product = 1.0;
        for &i in list {
            let c = &self.conjuncts[i];
            if answered.contains(&i) || c.family.is_some_and(held) {
                continue;
            }
            let class = (c.class)
                .filter(|_| self.counts_for_class(i, list, t, before) == Some(true))
                .and_then(|k| classes.iter().find(|(class, _)| *class == k));
            product *= match class {
                Some(&(_, weight)) => weight,
                None => self.weight(i, list, t, before),
            };
        }
        product
    }

    /// The rows the table at `t` gives for one outer row, its conjuncts `at` at its place,
    /// where its read over its own conjuncts, `pick`, holds `count` rows
    /// (`docs/sql-counts-plan.md`, section 8): the count, standing for every conjunct the
    /// read answers, times what the others weigh; and where a point the count holds has
    /// another of its family at a table read before, the equality of its class that counts
    /// here weighs a point's share of the count, `1 / n` of its `n` points, in place of its
    /// share, so that the rows are not divided twice. `None` where a bound the count holds
    /// has another of its family at a table read before: the count is then not used for
    /// the rows passed on.
    fn counted_rows(
        &self,
        t: usize,
        at: &[usize],
        pick: &OwnRead,
        count: f64,
        before: &[bool],
    ) -> Option<f64> {
        let mut classes: Vec<(usize, f64)> = Vec::new();
        for (k, &a) in pick.answered.iter().enumerate() {
            if !self.family_before(a, before) {
                continue;
            }
            let n = pick.points[k]?;
            if let Some(column) = condition_column(&self.conjuncts[a].bound) {
                for &class in &self.classes[column] {
                    classes.push((class, 1.0 / n.max(1) as f64));
                }
            }
        }
        Some(count * self.weighed_past(at, &pick.answered, &classes, t, before))
    }

    /// The product of what each conjunct of `list` weighs among them.
    fn weighed(&self, list: &[usize], t: usize, before: &[bool]) -> f64 {
        (list.iter())
            .map(|&i| self.weight(i, list, t, before))
            .product()
    }

    /// What one read of an index's ranges costs, and the rows it gives, for the table at
    /// `t` and the conjuncts `list` it was looked at over, the tables `before` read before
    /// it: a set taken as as many ranges as it is estimated to hold, its share as an
    /// `IN`'s, though it stays in
    /// the filter. Where the table is analysed and the ranges hold the index's first
    /// columns to points (`docs/sql-statistics-plan.md`, section 8), the rows a value of
    /// those columns stand for them: in place of the weights where every value is known
    /// when the read opens, and as a bound on them where one is an outer column; and,
    /// third, whether they did. A lookup's for one outer row is priced as any read's, its
    /// rows by id at [`by_id`] (`docs/sql-heuristics-plan.md`, gate 2: gate 1's decision 8,
    /// rows at random, reversed).
    fn ranges_cost(
        &self,
        t: usize,
        list: &[usize],
        looked: &Looked,
        before: &[bool],
    ) -> (f64, f64, bool) {
        let answered: Vec<usize> = looked.answered.iter().map(|&i| list[i]).collect();
        let set = match looked.set {
            true => Some(estimate::set_of(&looked.templates).expect("a set's template")),
            false => None,
        };
        let reach = (&answered[..], looked.ranges, looked.unique, set);
        let key = (&looked.index[..], looked.columns);
        let (cost, given) = self.reach_cost(t, reach, key, before);
        let analysed = (looked.pointed.as_ref())
            .filter(|_| !looked.unique)
            .and_then(|pointed| {
                let points: Vec<usize> = pointed.answered.iter().map(|&i| list[i]).collect();
                let rest: Vec<usize> = (answered.iter().copied())
                    .filter(|a| !points.contains(a))
                    .collect();
                let rest = self.weighed(&rest, t, before);
                (self.guess).analysed_rows(t, pointed, looked.ranges as f64, rest)
            });
        match analysed {
            Some(rows) if !looked.outer || rows < given => {
                crate::sql::exec::note::analysed();
                let length = self.guess.lengths[t];
                let ranges = looked.ranges as f64;
                let search = self.guess.search(t, &looked.index, looked.columns);
                let cost = read_cost(self.guess.tuning, length, Some(ranges), rows, search);
                (cost, rows, true)
            }
            _ => (cost, given, false),
        }
    }

    /// The rows the read of the table at `t` over its own conjuncts, `pick`, not counted,
    /// gives by the table's statistics (`docs/sql-statistics-plan.md`, section 8), the
    /// tables `before` read before it: the rows a value of the columns its ranges hold to
    /// points, times what its other answered conjuncts weigh. `None` where they give none,
    /// or its index is unique with a point on every column.
    fn analysed_own(&self, t: usize, pick: &OwnRead, before: &[bool]) -> Option<f64> {
        let pointed = pick.pointed.as_ref().filter(|_| !pick.unique)?;
        let rest: Vec<usize> = (pick.answered.iter().copied())
            .filter(|a| !pointed.answered.contains(a))
            .collect();
        let rest = self.weighed(&rest, t, before);
        let rows = (self.guess).analysed_rows(t, pointed, pick.ranges as f64, rest)?;
        crate::sql::exec::note::analysed();
        Some(rows)
    }

    /// What one read of ranges of the table at `t` costs, and the rows it gives: `answered`,
    /// the places among the block's conjuncts of those the ranges answer, `ranges` of them,
    /// each one row at most where `unique`, and a set's column and size, the tables `before`
    /// read before it; each range a search of `index` for a key of `columns` columns.
    fn reach_cost(
        &self,
        t: usize,
        (answered, ranges, unique, set): (&[usize], usize, bool, Option<(usize, f64)>),
        (index, columns): (&str, usize),
        before: &[bool],
    ) -> (f64, f64) {
        let length = self.guess.lengths[t];
        let mut answered = self.weighed(answered, t, before);
        let mut ranges = ranges as f64;
        if let Some((column, size)) = set {
            ranges *= size;
            let values = self.guess.values(self.guess.starts[t] + column);
            answered *= (size / values).min(1.0);
        }
        let given = gathered(length, answered, ranges, unique);
        let search = self.guess.search(t, index, columns);
        let cost = read_cost(self.guess.tuning, length, Some(ranges), given, search);
        (cost, given)
    }

    /// What the table at `t` costs read in its place, after the tables `before`, `outer`
    /// rows reaching it: by the cheaper of its reads, or, where `force` says, looked up
    /// wherever an index answers a conjunct with an outer column (`Some(true)`) or held
    /// (`Some(false)`), as a test's reads give them.
    fn step(&self, t: usize, before: &[bool], outer: f64, force: Option<bool>) -> Costed {
        let first = !before.iter().any(|&b| b);
        // A chain's link is looked up, whatever else would be cheaper.
        let chained = self.chains[t].as_ref().filter(|_| !first);
        let force = if chained.is_some() { Some(true) } else { force };
        // A conjunct is weighed where it is placed, by what it reads and what it waits for
        // (`docs/sql-proofs-plan.md`, section 13); one that waits is no table's own.
        let at: Vec<usize> = (0..self.conjuncts.len())
            .filter(|&i| {
                let c = &self.conjuncts[i];
                self.at[i]
                    && if c.needs().next().is_none() {
                        first
                    } else {
                        c.needs().any(|r| r == t) && c.needs().all(|r| r == t || before[r])
                    }
            })
            .collect();
        let own: Vec<usize> = (at.iter().copied())
            .filter(|&i| {
                let c = &self.conjuncts[i];
                c.waits.is_empty() && c.reads.iter().all(|&r| r == t)
            })
            .collect();
        let share = |list: &[usize]| self.weighed(list, t, before);
        let length = self.guess.lengths[t];
        // The read over its own conjuncts the gather picked, and its count where it counted
        // its ranges (`docs/sql-counts-plan.md`, sections 6 and 8), or else the rows its
        // statistics give (`docs/sql-statistics-plan.md`, section 8), which stand for the
        // conjuncts it answers as a count does.
        let pick = self.own_read(t);
        let counted = pick.and_then(|p| match p.count {
            Some(n) => Some((p, n.min(length), Word::Counted)),
            None => (self.analysed_own(t, p, before)).map(|n| (p, n, Word::Statistics)),
        });
        let mut rows = (counted.and_then(|(p, n, _)| self.counted_rows(t, &at, p, n, before)))
            .unwrap_or_else(|| length * share(&at));
        let word = |unique: bool| if unique { Word::Unique } else { Word::Guessed };
        let (read_once, once_gathered, once_word, once_answered) = match (pick, counted) {
            (Some(pick), Some((_, count, word))) => {
                let ranges = Some(pick.ranges as f64);
                let search = self.guess.search(t, &pick.index, pick.columns);
                let cost = read_cost(self.guess.tuning, length, ranges, count, search);
                (cost, count, word, pick.answered.clone())
            }
            (Some(pick), None) => {
                let reach = (&pick.answered[..], pick.ranges, pick.unique, None);
                let key = (&pick.index[..], pick.columns);
                let (cost, given) = self.reach_cost(t, reach, key, before);
                (cost, given, word(pick.unique), pick.answered.clone())
            }
            (None, _) => match self.looked(t, &own) {
                // A made read, whose index the rule picks.
                Some(looked) => {
                    let (cost, given, analysed) = self.ranges_cost(t, &own, &looked, before);
                    let answered: Vec<usize> = looked.answered.iter().map(|&i| own[i]).collect();
                    let word = match analysed {
                        true => Word::Statistics,
                        false => word(looked.unique),
                    };
                    (cost, given, word, answered)
                }
                None => (
                    read_cost(self.guess.tuning, length, None, length, 0.0),
                    length,
                    Word::Guessed,
                    Vec::new(),
                ),
            },
        };
        // What the conjuncts a read leaves cost (`docs/sql-estimate-plan.md`, section 7):
        // the table's own, its filter, on the rows the read gathers; the rest, joining it to
        // the tables before, on the rows the filter keeps for each outer row.
        let left = |list: &[usize], answered: &[usize]| -> Vec<usize> {
            (list.iter().copied())
                .filter(|i| !answered.contains(i))
                .collect()
        };
        let joining: Vec<usize> = (at.iter().copied()).filter(|i| !own.contains(i)).collect();
        let own_filter = left(&own, &once_answered);
        // A made read's rows from statistics stand for the conjuncts it answers, as a
        // count's would.
        let made_analysed = pick.is_none() && once_word == Word::Statistics;
        if made_analysed {
            rows = once_gathered * self.weighed_past(&at, &once_answered, &[], t, before);
        }
        if first {
            // A first table's filter is every conjunct at it the read leaves.
            let filter = left(&at, &once_answered);
            let filtering = self.evaluated(&filter, t, before, once_gathered);
            return Costed {
                cost: read_once + filtering,
                rows,
                lookup: false,
                gathered: once_gathered,
                word: once_word,
                each: false,
                whole: 0.0,
                filter: filtering,
            };
        }
        // A counted read holds its count, times what its own conjuncts it does not answer
        // weigh (section 8).
        let held_rows = match counted {
            Some((pick, count, _)) => {
                count * self.weighed_past(&own, &pick.answered, &[], t, before)
            }
            None if made_analysed => {
                once_gathered * self.weighed_past(&own, &once_answered, &[], t, before)
            }
            None => length * share(&own),
        };
        let again = held_rows * ROW_BYTES as f64 > HOLD_BYTES as f64;
        let filtering = self.evaluated(&own_filter, t, before, once_gathered);
        let joined = self.evaluated(&joining, t, before, held_rows * outer);
        // Its rows tried against each outer row; with the heuristics plan's section 7,
        // holding them, once, and a table read again trying its rows as a held one does.
        let tries = TRY * held_rows * outer;
        let (hold, tried_again) = match self.guess.tuning.holds {
            true => (HOLD * held_rows, tries),
            false => (0.0, 0.0),
        };
        let (held, whole) = if again {
            (outer * (read_once + filtering) + tried_again + joined, 0.0)
        } else {
            let whole = read_once + filtering + hold;
            (whole + tries + joined, whole)
        };
        if force != Some(false)
            && let Some(looked) = self.looked(t, &at).filter(|l| l.outer)
        {
            let (mut per, given, analysed) = self.ranges_cost(t, &at, &looked, before);
            // A chain's link read in its index's order, out of id order: its rows by id
            // priced by the table's length, no cap at it (section 7).
            if let Some((_, true)) = chained {
                let n = self.guess.lengths[t];
                let mut ranges = looked.ranges as f64;
                if let Some((_, size)) = looked
                    .set
                    .then(|| estimate::set_of(&looked.templates))
                    .flatten()
                {
                    ranges *= size;
                }
                let search = self.guess.search(t, &looked.index, looked.columns);
                per = search * ranges + by_id(self.guess.tuning, n) * OUT_OF_ORDER.at(n) * given;
            }
            let answered: Vec<usize> = looked.answered.iter().map(|&i| at[i]).collect();
            let filter = left(&own, &answered);
            let filtered = given * self.weighed(&filter, t, before);
            let evaluated = self.evaluated(&filter, t, before, given)
                + self.evaluated(&left(&joining, &answered), t, before, filtered);
            let cost = outer * (per + evaluated);
            if cost <= held || force == Some(true) {
                let rows = if looked.unique {
                    rows.min(looked.ranges as f64)
                } else {
                    rows
                };
                // Where statistics bound what a lookup gathers, they bound what it gives.
                let (rows, word) = match analysed {
                    true => (rows.min(given), Word::Statistics),
                    false => (rows, word(looked.unique)),
                };
                return Costed {
                    cost,
                    rows,
                    lookup: true,
                    gathered: given,
                    word,
                    each: true,
                    whole: 0.0,
                    filter: 0.0,
                };
            }
        }
        Costed {
            cost: held,
            rows,
            lookup: false,
            gathered: once_gathered,
            word: once_word,
            each: again,
            whole,
            filter: 0.0,
        }
    }

    /// The positions of each group's first and last tables in `order`.
    fn group_spans(&self, order: &[usize]) -> Vec<(usize, usize)> {
        let mut position = vec![0; order.len()];
        for (p, &w) in order.iter().enumerate() {
            position[w] = p;
        }
        (self.layout.groups.iter())
            .map(|g| {
                let at = g.members.iter().map(|&m| position[m]);
                (at.clone().min().unwrap_or(0), at.max().unwrap_or(0))
            })
            .collect()
    }

    /// The cost of the loops in `order`, each table's read as the estimate chooses it,
    /// and whether each source, in the order written, is looked up.
    pub(in crate::sql) fn costed(&self, order: &[usize]) -> (f64, Vec<bool>) {
        let costing = self.costed_as(order, None);
        let mut looked_up = vec![false; self.guess.sources.len()];
        for (&t, (_, step)) in order.iter().zip(&costing.steps) {
            looked_up[t] = step.lookup;
        }
        (costing.cost, looked_up)
    }

    /// The loops in `order` as the estimate costs them (`docs/sql-estimate-plan.md`,
    /// section 5): each table's read as the estimate chooses it, or, where `reads` says, as
    /// a test gives them (each source, in the order written, looked up wherever it can be,
    /// or held); what they cost, the rows after the last table, and each step.
    pub(in crate::sql) fn costed_as(&self, order: &[usize], reads: Option<&[bool]>) -> Costing {
        self.costed_cut(order, reads, None)
    }

    /// What the first table of the loops costs read in its place, before any other: its
    /// read over its own conjuncts and the rows it gives (`docs/sql-ordered-reads-plan.md`,
    /// section 5).
    pub(in crate::sql) fn first(&self, t: usize) -> Costed {
        self.step(t, &vec![false; self.guess.sources.len()], 1.0, None)
    }

    /// [`Problem::costed_as`], the loops read in their first table's order where `cut`
    /// says (`docs/sql-ordered-reads-plan.md`, section 5): the first step's cost `cut.first`,
    /// the rows it reads `cut.read`, and the rows it gives scaled by `cut.scale`, so that
    /// each later step is costed for the outer rows a read that stops early sends it,
    /// everything but what it pays whole being linear in them.
    pub(in crate::sql) fn costed_cut(
        &self,
        order: &[usize],
        reads: Option<&[bool]>,
        cut: Option<Cut>,
    ) -> Costing {
        let spans = self.group_spans(order);
        let mut before = vec![false; self.guess.sources.len()];
        let (mut rows, mut cost, mut whole) = (1.0, 0.0, 0.0);
        let mut steps = Vec::with_capacity(order.len());
        let mut entering = vec![0.0; spans.len()];
        // A fill's conjuncts that cost anything (`docs/sql-estimate-plan.md`, section 7):
        // its `before` for the rows that reach the group, its `after` for those that leave
        // it.
        let fills: Vec<(Vec<usize>, Vec<usize>)> = match self.costly {
            false => Vec::new(),
            true => {
                let places = places(self.layout, order, self.conjuncts);
                (0..spans.len())
                    .map(|g| {
                        let at = |want: Place| -> Vec<usize> {
                            (0..places.len()).filter(|&i| places[i] == want).collect()
                        };
                        (at(Place::Before(g)), at(Place::Waits(g)))
                    })
                    .collect()
            }
        };
        for (p, &t) in order.iter().enumerate() {
            for (g, span) in spans.iter().enumerate() {
                if span.0 == p {
                    entering[g] = rows;
                    if let Some((before_list, _)) = fills.get(g) {
                        let fill = self.evaluated(before_list, usize::MAX, &before, rows);
                        cost = (cost + fill).min(MOST);
                    }
                }
            }
            let mut step = self.step(t, &before, rows, reads.map(|r| r[t]));
            if let Some(cut) = cut.filter(|_| p == 0) {
                step.cost = cut.first;
                step.gathered = cut.read;
                step.rows *= cut.scale;
            }
            steps.push((rows, step));
            // Held to the most an estimate holds, so that a join of many tables gives
            // no infinity (`estimate::MOST`).
            cost = (cost + step.cost).min(MOST);
            whole = (whole + step.whole).min(MOST);
            rows = (rows * step.rows).min(MOST);
            before[t] = true;
            for (g, span) in spans.iter().enumerate() {
                if span.1 == p {
                    // After a group, never fewer rows than reached it.
                    rows = f64::max(rows, entering[g]);
                    if let Some((_, after)) = fills.get(g) {
                        let fill = self.evaluated(after, usize::MAX, &before, rows);
                        cost = (cost + fill).min(MOST);
                    }
                }
            }
        }
        Costing {
            cost,
            whole,
            rows,
            steps,
        }
    }

    /// Whether each source, in the order written, is looked up in the loops `order`.
    pub(in crate::sql) fn reads(&self, order: &[usize]) -> Vec<bool> {
        self.costed(order).1
    }

    /// The order of the loops the estimate chooses: each run ordered for its own cost,
    /// the runs in the order of the loops.
    pub(in crate::sql) fn order(&self) -> Vec<usize> {
        self.ordered(None)
    }

    /// The order of the loops the estimate chooses with `prefix` first, its first table read
    /// in an index's order and the rest a chain's links (`docs/sql-ordered-reads-plan.md`,
    /// sections 5 and 7): the rest of their run ordered after them, by the search there is,
    /// given as the rows that reach it the prefix's rows, the first table's kept rows times
    /// `scale`, the share of them read; then the runs after it as [`Problem::order`] orders
    /// them. The prefix's tables are of the first segment, the first one it allows first.
    pub(in crate::sql) fn order_from(&self, prefix: &[usize], scale: f64) -> Vec<usize> {
        self.ordered(Some((prefix, scale)))
    }

    /// [`Problem::order`], or with `first` its first tables and the share of its first
    /// table's rows read.
    fn ordered(&self, first: Option<(&[usize], f64)>) -> Vec<usize> {
        let n = self.guess.sources.len();
        let segment_of = |w: usize| {
            (self.layout.segments.iter())
                .position(|s| match s {
                    Segment::Run(run) => run.contains(&w),
                    Segment::Outer(t) => *t == w,
                })
                .expect("every source is in a segment")
        };
        let ends: Vec<(usize, usize)> = (self.layout.groups.iter())
            .map(|g| {
                let at = g.members.iter().map(|&m| segment_of(m));
                (at.clone().min().unwrap_or(0), at.max().unwrap_or(0))
            })
            .collect();
        let mut before = vec![false; n];
        let mut order = Vec::with_capacity(n);
        let mut rows = 1.0;
        let mut entering = vec![0.0; ends.len()];
        for (k, segment) in self.layout.segments.iter().enumerate() {
            for (g, end) in ends.iter().enumerate() {
                if end.0 == k {
                    entering[g] = rows;
                }
            }
            let first = first.filter(|_| k == 0);
            match segment {
                Segment::Outer(t) => {
                    let scale = first.map_or(1.0, |(_, scale)| scale);
                    rows = (rows * self.step(*t, &before, rows, None).rows * scale).min(MOST);
                    before[*t] = true;
                    order.push(*t);
                }
                Segment::Run(run) if first.is_some() => {
                    let (prefix, scale) = first.expect("a first table");
                    let t = prefix[0];
                    rows = (self.step(t, &before, rows, None).rows * scale).min(MOST);
                    before[t] = true;
                    order.push(t);
                    // A chain's links, each at its place in turn.
                    for &w in &prefix[1..] {
                        rows = (rows * self.step(w, &before, rows, None).rows).min(MOST);
                        before[w] = true;
                        order.push(w);
                    }
                    let rest: Vec<usize> = (run.iter().copied())
                        .filter(|w| !prefix.contains(w))
                        .collect();
                    let (run_order, after) = if rest.len() <= EXACT_TABLES {
                        self.exact(&rest, &before, rows)
                    } else {
                        self.greedy(&rest, &before, rows)
                    };
                    for &w in &run_order {
                        before[w] = true;
                    }
                    order.extend(run_order);
                    rows = after;
                }
                Segment::Run(run) => {
                    let (run_order, after) = if run.len() <= EXACT_TABLES {
                        self.exact(run, &before, rows)
                    } else {
                        self.greedy(run, &before, rows)
                    };
                    for &t in &run_order {
                        before[t] = true;
                    }
                    order.extend(run_order);
                    rows = after;
                }
            }
            for (g, end) in ends.iter().enumerate() {
                if end.1 == k {
                    rows = f64::max(rows, entering[g]);
                }
            }
        }
        order
    }

    /// Whether the table at `run[i]` may be placed once those of `run` in `placed` are:
    /// a `CROSS JOIN`'s table only after every table of its run written before it.
    fn may_place(&self, run: &[usize], i: usize, placed: impl Fn(usize) -> bool) -> bool {
        self.layout.joined[run[i]] != super::join::Joined::Cross || (0..i).all(placed)
    }

    /// The tables the layout allows first (`docs/sql-ordered-reads-plan.md`, section 4): of
    /// the first segment's run each that may be placed with none before it, in the order
    /// written; or the first segment's one table.
    pub(in crate::sql) fn firsts(&self) -> Vec<usize> {
        match self.layout.segments.first() {
            Some(Segment::Run(run)) => (0..run.len())
                .filter(|&i| self.may_place(run, i, |_| false))
                .map(|i| run[i])
                .collect(),
            Some(Segment::Outer(t)) => vec![*t],
            None => Vec::new(),
        }
    }

    /// The order of `run`, in the order written, of the least cost after the tables
    /// `before`, `rows` reaching it, over every subset; and the rows after it.
    fn exact(&self, run: &[usize], before: &[bool], rows: f64) -> (Vec<usize>, f64) {
        let m = run.len();
        let full = (1usize << m) - 1;
        // For each subset placed first: its least cost, the rows after it, its order.
        let mut best: Vec<Option<(f64, f64, Vec<usize>)>> = vec![None; full + 1];
        best[0] = Some((0.0, rows, Vec::new()));
        for mask in 0..full {
            let Some((cost, after, order)) = best[mask].clone() else {
                continue;
            };
            let mut placed = before.to_vec();
            for (i, &t) in run.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    placed[t] = true;
                }
            }
            for (i, &t) in run.iter().enumerate() {
                if mask & (1 << i) != 0 || !self.may_place(run, i, |j| mask & (1 << j) != 0) {
                    continue;
                }
                let step = self.step(t, &placed, after, None);
                let mut next = order.clone();
                next.push(t);
                let candidate = (
                    (cost + step.cost).min(MOST),
                    (after * step.rows).min(MOST),
                    next,
                );
                let slot = &mut best[mask | (1 << i)];
                let better = match slot {
                    None => true,
                    Some((c, _, o)) => candidate.0 < *c || (candidate.0 == *c && candidate.2 < *o),
                };
                if better {
                    *slot = Some(candidate);
                }
            }
        }
        let (_, after, order) = best[full].clone().expect("every run has an order");
        (order, after)
    }

    /// The order of `run` taken a place at a time, each the table that adds the least
    /// cost, the first written of equal ones; and the rows after it.
    fn greedy(&self, run: &[usize], before: &[bool], rows: f64) -> (Vec<usize>, f64) {
        let mut placed = before.to_vec();
        let mut done = vec![false; run.len()];
        let mut order = Vec::with_capacity(run.len());
        let mut after = rows;
        for _ in 0..run.len() {
            let mut best: Option<(usize, Costed)> = None;
            for (i, &t) in run.iter().enumerate() {
                if done[i] || !self.may_place(run, i, |j| done[j]) {
                    continue;
                }
                let step = self.step(t, &placed, after, None);
                if best.is_none_or(|(_, b)| step.cost < b.cost) {
                    best = Some((i, step));
                }
            }
            let (i, step) = best.expect("a table may be placed");
            done[i] = true;
            placed[run[i]] = true;
            order.push(run[i]);
            after = (after * step.rows).min(MOST);
        }
        (order, after)
    }
}

/// The column a condition of constants holds (`docs/sql-conditions-plan.md`, section 8):
/// the bare column of a comparison with a value, of a `BETWEEN` or of an `IN`.
fn condition_column(bound: &Bound) -> Option<usize> {
    match bound {
        Bound::Compare { left, right, .. } => match (&**left, &**right) {
            (Bound::Column(p), other) | (other, Bound::Column(p))
                if !matches!(other, Bound::Column(_)) =>
            {
                Some(*p)
            }
            _ => None,
        },
        Bound::Between { operand, .. } | Bound::In { operand, .. } => match **operand {
            Bound::Column(p) => Some(p),
            _ => None,
        },
        _ => None,
    }
}
