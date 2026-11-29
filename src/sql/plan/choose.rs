//! Choosing a join's order and reads (`docs/sql-joins-plan.md`, section 10): the order of
//! each run's tables, and for each later table whether it is held or looked up, by an
//! estimate of what each choice reads, in rows walked. No statistics are kept: the
//! estimate is a function of the tables' lengths, read when the plan is made by the
//! gather (`numbers.rs`, `docs/sql-estimate-plan.md`, section 3), and of the numbers
//! below, each an assumption of the plan, and it reads nothing itself.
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

use super::Source;
use super::estimate::{self, MOST};
use super::index::{self, Looked};
use super::join::{Conjunct, Layout, Place, Segment, places};
use crate::model::tables::Collations;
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

/// What a row read by its id costs, in rows walked: the executor's [`WALK_FACTOR`].
pub(in crate::sql) const BY_ID: f64 = WALK_FACTOR as f64;

/// How many rows a value of a column is taken to have, but for the one column of a
/// unique index (assumption 22).
pub(in crate::sql) const ROWS_A_VALUE: u64 = 10;

/// The bytes a held row is predicted to take (assumption 24).
pub(in crate::sql) const ROW_BYTES: u64 = 128;

/// The length a table with no index is taken to have (assumption 21).
pub(in crate::sql) const UNCOUNTED_ROWS: u64 = 1_000;

/// The longest run ordered exactly (assumption 25).
pub(in crate::sql) const EXACT_TABLES: usize = 8;

/// What a read costs, in rows walked (`docs/sql-estimate-plan.md`, section 4), the one
/// function a join's estimate and a block's share: a scan (`ranges` of `None`) the table's
/// `length`; an index's ranges, read once, [`SEARCH`] for each range and, for the `rows`
/// they gather, [`BY_ID`] each or the table's length if that is less. A made read's set
/// is taken as that many ranges by the caller.
pub(in crate::sql) fn read_cost(length: f64, ranges: Option<f64>, rows: f64) -> f64 {
    match ranges {
        None => length,
        Some(ranges) => SEARCH * ranges + (BY_ID * rows).min(length),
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
    Guess::new(sources, starts, lengths, collations).share(conjunct)
}

/// What the estimate takes of a block's sources (section 10's table of shares): their
/// lengths, where each one's columns start in the block's row, and the handle's
/// collations; a join's [`Problem`] holds one, and a block of one source makes its own.
pub(in crate::sql) struct Guess<'a> {
    sources: &'a [Source],
    starts: &'a [usize],
    lengths: Vec<f64>,
    collations: &'a Collations,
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
}

/// What one table's read costs at its place, the rows it gives for each outer row, and
/// whether it is looked up; the rows its read gathers (once, or for each outer row where
/// it is read for each), where that number came from, and whether it is read for each
/// outer row.
#[derive(Debug, Clone, Copy)]
pub(in crate::sql) struct Costed {
    pub(in crate::sql) cost: f64,
    pub(in crate::sql) rows: f64,
    pub(in crate::sql) lookup: bool,
    pub(in crate::sql) gathered: f64,
    pub(in crate::sql) unique: bool,
    pub(in crate::sql) each: bool,
}

/// The loops of one order as the estimate costs them ([`Problem::costed_as`]): what they
/// cost, the rows after the last table, and each table's read in the order of the loops,
/// with the outer rows that reach it.
pub(in crate::sql) struct Costing {
    pub(in crate::sql) cost: f64,
    pub(in crate::sql) rows: f64,
    pub(in crate::sql) steps: Vec<(f64, Costed)>,
}

impl<'a> Guess<'a> {
    pub(in crate::sql) fn new(
        sources: &'a [Source],
        starts: &'a [usize],
        lengths: &[u64],
        collations: &'a Collations,
    ) -> Self {
        Self {
            sources,
            starts,
            lengths: lengths.iter().map(|&n| n as f64).collect(),
            collations,
        }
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
    /// its table's length for the one column of a unique index, else a tenth of it, and
    /// at least 1.
    pub(in crate::sql) fn values(&self, p: usize) -> f64 {
        let s = self.source_of(p);
        let length = self.lengths[s];
        let unique = match &self.sources[s] {
            Source::Table(table, _) => {
                let name = table.columns()[p - self.starts[s]].name();
                table.indexes().any(|ix| {
                    ix.is_unique()
                        && ix.columns().len() == 1
                        && ix.columns()[0] == name
                        && index::can_open(ix, table.columns(), self.collations)
                })
            }
            Source::System(..) | Source::Derived(_) => false,
        };
        let values = if unique {
            length
        } else {
            length / ROWS_A_VALUE as f64
        };
        values.max(1.0)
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

impl<'a> Problem<'a> {
    pub(in crate::sql) fn new(
        sources: &'a [Source],
        starts: &'a [usize],
        layout: &'a Layout,
        conjuncts: &'a [Conjunct],
        lengths: &[u64],
        collations: &'a Collations,
    ) -> Self {
        let written = layout.written();
        let at = places(layout, &written, conjuncts)
            .into_iter()
            .map(|p| matches!(p, Place::At(_)))
            .collect();
        let guess = Guess::new(sources, starts, lengths, collations);
        let shares = conjuncts.iter().map(|c| guess.share(&c.bound)).collect();
        let costs: Vec<f64> = (conjuncts.iter())
            .map(|c| estimate::conjunct_cost(&c.bound))
            .collect();
        let costly = costs.iter().any(|&c| c > 0.0);
        Self {
            guess,
            layout,
            conjuncts,
            at,
            shares,
            costs,
            costly,
        }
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
        index::look_up(table, self.guess.starts[t], self.guess.collations, &bounds)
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
            let at_one_before = |j: usize, d: &Conjunct| {
                j != i
                    && d.family == Some(f)
                    && self.at[j]
                    && !d.reads.is_empty()
                    && d.reads.iter().all(|&r| before[r])
            };
            let counted = (self.conjuncts.iter().enumerate()).any(|(j, d)| at_one_before(j, d))
                || list
                    .iter()
                    .any(|&j| j < i && self.conjuncts[j].family == Some(f));
            if counted {
                return 1.0;
            }
        }
        if let Some(k) = c.class {
            let joins = |j: usize| {
                let reads = &self.conjuncts[j].reads;
                reads.contains(&t) && reads.len() > 1 && reads.iter().all(|&r| r == t || before[r])
            };
            if joins(i) {
                let counts = (list.iter().copied())
                    .filter(|&j| self.conjuncts[j].class == Some(k) && joins(j))
                    .min_by(|&a, &b| self.shares[a].total_cmp(&self.shares[b]).then(a.cmp(&b)));
                if counts != Some(i) {
                    return 1.0;
                }
            }
        }
        self.shares[i]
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
    /// the filter.
    fn ranges_cost(
        &self,
        t: usize,
        list: &[usize],
        looked: &Looked,
        before: &[bool],
    ) -> (f64, f64) {
        let length = self.guess.lengths[t];
        let answered: Vec<usize> = looked.answered.iter().map(|&i| list[i]).collect();
        let mut answered = self.weighed(&answered, t, before);
        let mut ranges = looked.ranges as f64;
        if looked.set {
            let (column, size) = estimate::set_of(&looked.templates).expect("a set's template");
            ranges *= size;
            let values = self.guess.values(self.guess.starts[t] + column);
            answered *= (size / values).min(1.0);
        }
        let given = gathered(length, answered, ranges, looked.unique);
        (read_cost(length, Some(ranges), given), given)
    }

    /// What the table at `t` costs read in its place, after the tables `before`, `outer`
    /// rows reaching it: by the cheaper of its reads, or, where `force` says, looked up
    /// wherever an index answers a conjunct with an outer column (`Some(true)`) or held
    /// (`Some(false)`), as a test's reads give them.
    fn step(&self, t: usize, before: &[bool], outer: f64, force: Option<bool>) -> Costed {
        let first = !before.iter().any(|&b| b);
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
        let rows = length * share(&at);
        let (read_once, once_gathered, once_unique, once_answered) = match self.looked(t, &own) {
            Some(looked) => {
                let (cost, given) = self.ranges_cost(t, &own, &looked, before);
                let answered: Vec<usize> = looked.answered.iter().map(|&i| own[i]).collect();
                (cost, given, looked.unique, answered)
            }
            None => (read_cost(length, None, length), length, false, Vec::new()),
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
        if first {
            // A first table's filter is every conjunct at it the read leaves.
            let filter = left(&at, &once_answered);
            let filtering = self.evaluated(&filter, t, before, once_gathered);
            return Costed {
                cost: read_once + filtering,
                rows,
                lookup: false,
                gathered: once_gathered,
                unique: once_unique,
                each: false,
            };
        }
        let held_rows = length * share(&own);
        let again = held_rows * ROW_BYTES as f64 > HOLD_BYTES as f64;
        let filtering = self.evaluated(&own_filter, t, before, once_gathered);
        let joined = self.evaluated(&joining, t, before, held_rows * outer);
        let held = if again {
            outer * (read_once + filtering) + joined
        } else {
            read_once + filtering + TRY * held_rows * outer + joined
        };
        if force != Some(false)
            && let Some(looked) = self.looked(t, &at).filter(|l| l.outer)
        {
            let (per, given) = self.ranges_cost(t, &at, &looked, before);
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
                return Costed {
                    cost,
                    rows,
                    lookup: true,
                    gathered: given,
                    unique: looked.unique,
                    each: true,
                };
            }
        }
        Costed {
            cost: held,
            rows,
            lookup: false,
            gathered: once_gathered,
            unique: once_unique,
            each: again,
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
        let spans = self.group_spans(order);
        let mut before = vec![false; self.guess.sources.len()];
        let (mut rows, mut cost) = (1.0, 0.0);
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
            let step = self.step(t, &before, rows, reads.map(|r| r[t]));
            steps.push((rows, step));
            // Held to the most an estimate holds, so that a join of many tables gives
            // no infinity (`estimate::MOST`).
            cost = (cost + step.cost).min(MOST);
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
        Costing { cost, rows, steps }
    }

    /// Whether each source, in the order written, is looked up in the loops `order`.
    pub(in crate::sql) fn reads(&self, order: &[usize]) -> Vec<bool> {
        self.costed(order).1
    }

    /// The order of the loops the estimate chooses: each run ordered for its own cost,
    /// the runs in the order of the loops.
    pub(in crate::sql) fn order(&self) -> Vec<usize> {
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
            match segment {
                Segment::Outer(t) => {
                    rows = (rows * self.step(*t, &before, rows, None).rows).min(MOST);
                    before[*t] = true;
                    order.push(*t);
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
